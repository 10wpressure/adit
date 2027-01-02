//! SQLite, over sqlx.
//!
//! A read-only profile opens the main database with `SQLITE_OPEN_READONLY`
//! and sets `PRAGMA query_only = 1` on each pooled connection. Startup
//! reads back the pragma. The file-backed `--sqlite-check` fixture tests
//! the open flag independently by clearing the pragma and checking that
//! a write to the main database still fails on that connection.
//!
//! ## No credentials
//!
//! A file has no user and no password, so the three credential spellings
//! simply do not apply. A profile that sets them is not wrong enough to
//! refuse, but they are ignored and the example config says so.
//!
//! ## Two levels, like `ClickHouse` and `MySQL`
//!
//! `main`, plus anything `ATTACH`ed, then tables. Not three: SQLite's
//! "schema" is what the other engines call a database.

use super::access::Access;
use super::{QueryResult, Relation, SHUTDOWN_GRACE};
use anyhow::{Context, Result};
use sqlx::{
    AssertSqlSafe, Executor, Row, SqlSafeStr, Sqlite, SqliteConnection, Statement,
    pool::PoolConnection, sqlite::SqliteConnectOptions, sqlite::SqlitePoolOptions,
    sqlite::SqliteRow,
};
use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

pub struct SqliteDb {
    pool: sqlx::SqlitePool,
    #[cfg(feature = "gui")]
    pub(super) target: String,
    access: Access,
    pub(super) session: tokio::sync::Mutex<Option<super::SessionState>>,
}

impl SqliteDb {
    pub async fn connect(url: &str, deadline: Duration, access: Access) -> Result<Self> {
        let read_only = access.is_read_only();
        let opts = options(url)?
            // `SQLITE_OPEN_READONLY`: the handle itself refuses, which is
            // the layer that is not ours to get wrong
            .read_only(read_only)
            // Never create. Without this a typo in a path opens an empty
            // database that looks like a working connection to a table-less
            // server, and silently leaves a file behind.
            .create_if_missing(false)
            // the second layer, behind the first
            .pragma("query_only", if read_only { "1" } else { "0" });

        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .acquire_timeout(deadline)
            .connect_with(opts)
            .await
            .with_context(|| format!("opening {}", display_path(url)))?;
        // A non-file database has no stable target across restarts.
        #[cfg(feature = "gui")]
        let target = std::fs::canonicalize(pool.connect_options().get_filename()).map_or_else(
            |_| uuid::Uuid::new_v4().to_string(),
            |path| super::target_id(&[b"sqlite", path.as_os_str().as_encoded_bytes()]),
        );
        Ok(Self {
            #[cfg(feature = "gui")]
            target,
            pool,
            access,
            session: tokio::sync::Mutex::new(None),
        })
    }

    pub fn access(&self) -> Access {
        self.access
    }

    pub async fn close(&self) {
        let mut session = self.session.lock().await;
        drop(session.take());
        self.pool.close().await;
    }

    /// Confirm the statement policy at startup. `SQLx` 0.9 has no safe
    /// accessor for the main handle's `sqlite3_db_readonly` result.
    pub async fn verify_read_only(&self) -> Result<()> {
        let r = self
            .query_cancellable(
                "PRAGMA query_only",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await
            .context("checking that statements run read-only")?;
        let got = r
            .rows
            .first()
            .and_then(|c| c.first())
            .map_or("", String::as_str);
        anyhow::ensure!(
            got == "1",
            "query_only is {got:?}; refusing to open a read-only connection"
        );

        Ok(())
    }

    pub async fn query_cancellable(
        &self,
        sql: &str,
        _query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        let end = Instant::now() + deadline;
        // one connection for the statement and for describing it after: a
        // pooled one each would put the description on a connection that
        // never saw the session's temp tables or ATTACHes
        let mut conn = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(cancelled()),
            r = timeout_at(end, self.acquire()) => r.context("timed out opening the SQLite file")??,
        };
        Self::query_until(&mut conn, sql, cancel, end).await
    }

    /// A connection of the pool's own, for statements that must all run on
    /// one; see `Db::session`.
    pub async fn acquire(&self) -> Result<PoolConnection<Sqlite>> {
        self.pool.acquire().await.context("opening the file")
    }

    /// `sql` on `conn`.
    pub async fn query_on(
        &self,
        conn: &mut SqliteConnection,
        sql: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        Self::query_until(conn, sql, cancel, Instant::now() + deadline).await
    }

    async fn query_until(
        conn: &mut SqliteConnection,
        sql: &str,
        cancel: &CancellationToken,
        end: Instant,
    ) -> Result<QueryResult> {
        let stop = cancel.child_token();
        let _stop_on_drop = stop.clone().drop_guard();
        {
            let mut handle = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(cancelled()),
                () = sleep_until(end) => anyhow::bail!("timed out waiting for the SQLite worker"),
                r = conn.lock_handle() => r.context("locking the SQLite handle")?,
            };
            let stop = stop.clone();
            handle
                .set_progress_handler(1_000, move || !stop.is_cancelled() && Instant::now() < end);
        }

        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(cancelled()),
            () = sleep_until(end) => Err(anyhow::anyhow!("SQLite statement timed out")),
            r = Self::read_statement(conn, sql) => {
                // The worker can observe cancellation or expiry before the select does.
                if cancel.is_cancelled() {
                    Ok(cancelled())
                } else if Instant::now() >= end {
                    Err(anyhow::anyhow!("SQLite statement timed out"))
                } else {
                    r
                }
            },
        };
        // A dropped row stream can leave sqlite3_step running. Let the
        // callback stop it and use the worker's handle handoff to confirm it.
        stop.cancel();
        let cleanup = timeout(SHUTDOWN_GRACE, conn.lock_handle()).await;
        let cleanup = match cleanup {
            Ok(Ok(mut handle)) => {
                handle.remove_progress_handler();
                Ok(())
            }
            Ok(Err(err)) => Err(err.into()),
            Err(_) => Err(anyhow::anyhow!("the SQLite worker did not become idle")),
        };
        match (result, cleanup) {
            (result, Ok(())) => result,
            (Ok(mut out), Err(err)) if out.cancelled => {
                out.cancel_error = Some(err.to_string());
                Ok(out)
            }
            (Err(err), Err(cleanup)) => Err(anyhow::anyhow!(
                "{err}; could not confirm the SQLite worker stopped: {cleanup}"
            )),
            (Ok(_), Err(err)) => {
                Err(err.context("waiting for the SQLite worker after the statement"))
            }
        }
    }

    async fn read_statement(conn: &mut SqliteConnection, sql: &str) -> Result<QueryResult> {
        let mut rows = sqlx::query(AssertSqlSafe(sql.to_owned())).fetch(&mut *conn);
        // Rows nothing will keep are simply not stepped for, whatever the
        // access: SQLite makes every change of a statement with RETURNING
        // on its first step, so there is no write left to finish.
        let taken = super::take_rows(&mut rows, |r, i, _| cell(r, i), is_null).await?;
        drop(rows);

        let mut out = taken.out;
        if !taken.saw_row {
            // no row to read them from, but the statement knows: sqlx
            // cached it on this connection when it ran, so preparing it
            // again is a lookup. Should that fail, an empty column list is
            // the old answer, not a reason to fail a query that succeeded.
            out.columns = (&mut *conn)
                .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
                .await
                .map_or_default(|s| super::columns_of(s.columns()));
        }
        Ok(out)
    }

    /// Cancellation is driven by the query token on the SQLite worker.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn kill(&self, _query_id: &str) -> Result<()> {
        Ok(())
    }

    /// `main`, and anything attached.
    pub async fn databases(&self) -> Result<Vec<String>> {
        let r = self
            .query_cancellable(
                "PRAGMA database_list",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await?;
        // (seq, name, file)
        r.database_names(1)
    }

    pub async fn tables(&self, database: &str) -> Result<(Vec<Relation>, bool)> {
        let sql = format!(
            "SELECT name, type FROM {}.sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
            quote(database)
        );
        let r = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        // `type` is already `table` or `view`, the spelling Kind reads
        Ok(super::relations(r))
    }

    pub async fn all_tables(&self) -> Result<(Vec<(String, Relation)>, bool)> {
        let mut out = Vec::new();
        let mut truncated = false;
        for db in self.databases().await? {
            let (tables, cut) = self.tables(&db).await?;
            truncated |= cut;
            out.extend(tables.into_iter().map(|t| (db.clone(), t)));
        }
        Ok((out, truncated))
    }

    pub(super) async fn foreign_key_columns(
        &self,
        database: &str,
        table: &str,
    ) -> Result<QueryResult> {
        // An omitted target list refers to the entire parent primary key in PK order.
        // Leave unresolved pairs NULL so the caller rejects the whole result.
        let sql = format!(
            r#"WITH fk AS (
                 SELECT *, count(*) OVER (PARTITION BY id) AS width
                 FROM pragma_foreign_key_list({table}, {db})
               )
               SELECT {db}, {table}, 'sqlite:' || id, "from", {db}, "table",
                      coalesce("to", (
                        SELECT max(CASE WHEN pk = fk.seq + 1 THEN name END)
                        FROM pragma_table_info(fk."table", {db}) WHERE pk > 0
                        HAVING count(*) = fk.width
                      ))
               FROM fk ORDER BY id, seq"#,
            table = literal(table),
            db = literal(database)
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }

    /// Indexes on one table.
    ///
    /// `origin` says where an index came from: `pk` for the implicit one
    /// behind a primary key, `u` for a UNIQUE constraint, `c` for a
    /// `CREATE INDEX`. Reporting that rather than flattening it is the
    /// same discipline as the structure view — what SQLite says, not what
    /// the other engines would have said.
    ///
    /// An expression part has no name in `pragma_index_xinfo`, and a
    /// partial index's `WHERE` is not in any pragma, so for those two the
    /// parts are read from the `CREATE INDEX` text SQLite kept — the one
    /// place either is recorded. Every other index is described by the
    /// pragmas alone.
    pub async fn indexes(&self, database: &str, table: &str) -> Result<QueryResult> {
        let sql = format!(
            "SELECT l.name AS \"name\", \
             (SELECT group_concat(COALESCE(x.name, '(expression)'), ', ') \
              FROM (SELECT name FROM pragma_index_xinfo(l.name, {db}) \
                    WHERE key = 1 ORDER BY seqno) AS x) AS \"columns\", \
             CASE l.\"unique\" WHEN 1 THEN 'yes' ELSE '' END AS \"unique\", \
             CASE l.origin WHEN 'pk' THEN 'primary key' \
                           WHEN 'u' THEN 'unique constraint' \
                           ELSE 'index' END AS \"kind\", \
             '' AS \"where\", \
             CASE WHEN l.partial = 1 OR EXISTS ( \
                    SELECT 1 FROM pragma_index_xinfo(l.name, {db}) \
                    WHERE key = 1 AND name IS NULL) \
               THEN (SELECT m.sql FROM {schema}.sqlite_master AS m \
                     WHERE m.type = 'index' AND m.name = l.name) \
             END AS \"definition\" \
             FROM pragma_index_list({t}, {db}) AS l \
             ORDER BY l.origin = 'pk' DESC, l.name",
            t = literal(table),
            db = literal(database),
            schema = quote(database),
        );
        let mut r = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        r.check_metadata("index")?;
        // the definition is only fetched for an index that needs it, so
        // a NULL one is every ordinary index
        for (n, row) in r.rows.iter_mut().enumerate() {
            if !r.nulls[n].contains(&5) {
                let (columns, predicate) =
                    index_parts(&row[5]).context("index metadata is incomplete")?;
                row[1] = columns;
                row[4] = predicate;
            }
            row.truncate(5);
        }
        r.columns.truncate(5);
        for nulls in &mut r.nulls {
            nulls.retain(|&i| i < 5);
        }
        Ok(r)
    }

    /// Visible columns in declaration order, including generated columns.
    pub async fn structure(&self, database: &str, table: &str) -> Result<QueryResult> {
        // table_xinfo reports hidden = 1 for virtual-table implementation columns.
        let sql = format!(
            "SELECT name AS \"name\", type AS \"type\", \
             CASE \"notnull\" WHEN 1 THEN 'NO' ELSE 'YES' END AS \"nullable\", \
             CASE pk WHEN 0 THEN '' ELSE 'PK' END AS \"key\", \
             COALESCE(dflt_value, '') AS \"default\" \
             FROM pragma_table_xinfo({}, {}) WHERE hidden <> 1 ORDER BY cid",
            literal(table),
            literal(database)
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }
}

fn cancelled() -> QueryResult {
    QueryResult {
        cancelled: true,
        ..Default::default()
    }
}

/// A path, or a `sqlite:`/`file:` URI. A bare path is the common case and
/// the one people type, so it is understood rather than rejected.
fn options(url: &str) -> Result<SqliteConnectOptions> {
    let trimmed = url.trim();
    if trimmed.starts_with("sqlite:") || trimmed.starts_with("file:") {
        return trimmed
            .parse::<SqliteConnectOptions>()
            .with_context(|| format!("parsing {}", display_path(url)));
    }
    Ok(SqliteConnectOptions::new().filename(trimmed))
}

/// Paths carry no credentials, so there is nothing to redact — but a home
/// directory is a username, and an error is something people paste.
fn display_path(url: &str) -> String {
    match dirs::home_dir().and_then(|h| url.strip_prefix(h.to_str()?).map(str::to_owned)) {
        Some(rest) => format!("~{rest}"),
        None => url.to_owned(),
    }
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// The key list and the `WHERE` of a `CREATE INDEX … ON t (…) [WHERE …]`.
///
/// The list is the first bracket after `ON`, matched to its close with
/// strings and quoted names skipped, so `lower(name)` or `')'` inside it
/// does not end it early.
fn index_parts(def: &str) -> Option<(String, String)> {
    let mut quote: Option<char> = None;
    let (mut after_on, mut depth, mut open) = (false, 0usize, None);
    let mut word = String::new();
    for (i, ch) in def.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            word.push(ch);
            continue;
        }
        after_on |= word.eq_ignore_ascii_case("on");
        word.clear();
        match ch {
            '\'' | '"' | '`' => quote = Some(ch),
            '[' => quote = Some(']'),
            '(' if after_on => {
                if depth == 0 {
                    open = Some(i);
                }
                depth += 1;
            }
            ')' if open.is_some() => {
                depth -= 1;
                if depth == 0 {
                    let start = open? + 1;
                    let rest = def[i + 1..].trim();
                    let predicate = match rest.get(..5) {
                        Some(w) if w.eq_ignore_ascii_case("where") => rest[5..].trim(),
                        _ => "",
                    };
                    return Some((def[start..i].trim().to_string(), predicate.to_string()));
                }
            }
            _ => {}
        }
    }
    None
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn is_null(row: &SqliteRow, i: usize) -> bool {
    use sqlx::ValueRef;
    row.try_get_raw(i).is_ok_and(|v| v.is_null())
}

/// The cell's text. SQLite has five storage classes and all are read
/// here, so `None` — a type adit cannot read — should not happen; it is
/// reported rather than shown as an empty value if it does.
fn cell(row: &SqliteRow, i: usize) -> Option<String> {
    if is_null(row, i) {
        return Some("NULL".into());
    }
    if let Ok(v) = row.try_get::<String, _>(i) {
        return Some(v);
    }
    if let Ok(v) = row.try_get::<i64, _>(i) {
        return Some(v.to_string());
    }
    // SQLite's REAL is an f64 and nothing is lost by saying so; it is the
    // one engine where a float really is the stored type rather than a
    // conversion adit chose.
    if let Ok(v) = row.try_get::<f64, _>(i) {
        return Some(v.to_string());
    }
    // the bytes, as MySQL and Postgres show theirs: `<4 bytes>` was a
    // size posing as a value
    if let Ok(v) = row.try_get::<Vec<u8>, _>(i) {
        return Some(super::hex(&v));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ROW_CAP;
    use sqlx::Connection;

    #[tokio::test]
    async fn cancellation_timeout_and_drop_stop_the_same_sqlite_worker() -> Result<()> {
        let db = SqliteDb::connect(
            "sqlite::memory:",
            super::super::QUERY_TIMEOUT,
            Access::ReadOnly,
        )
        .await?;
        let mut conn = db.acquire().await?;
        let slow = format!("SELECT sum(i) FROM ({})", series(50_000_000));
        let cancel = CancellationToken::new();
        let prompt = Duration::from_secs(1);
        {
            let pending = db.query_on(&mut conn, &slow, &cancel, super::super::QUERY_TIMEOUT);
            tokio::pin!(pending);
            tokio::select! {
                r = &mut pending => panic!("finished before cancellation: {r:?}"),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            cancel.cancel();
            let out = timeout(prompt, pending).await??;
            assert!(out.cancelled && out.cancel_error.is_none());
        }

        let never_cancel = CancellationToken::new();
        let err = timeout(
            prompt,
            db.query_on(&mut conn, &slow, &never_cancel, Duration::from_millis(50)),
        )
        .await?
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(
            timeout(
                Duration::from_millis(50),
                db.query_on(&mut conn, &slow, &never_cancel, super::super::QUERY_TIMEOUT),
            )
            .await
            .is_err(),
            "the query finished before its future was dropped"
        );

        // SQLx queues ping behind sqlite3_step on this exact connection.
        timeout(prompt, conn.ping()).await??;
        assert!(!never_cancel.is_cancelled());
        assert_eq!(
            timeout(
                prompt,
                db.query_on(&mut conn, "SELECT 42", &never_cancel, prompt)
            )
            .await??
            .rows[0][0],
            "42"
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_verification_rejects_query_only_off() -> Result<()> {
        let db = SqliteDb::connect(
            "sqlite::memory:",
            crate::db::QUERY_TIMEOUT,
            Access::ReadWrite,
        )
        .await?;
        let error = db.verify_read_only().await.unwrap_err();
        assert!(error.to_string().contains("query_only is \"0\""), "{error}");
        db.close().await;
        Ok(())
    }

    #[test]
    fn a_bare_path_is_understood_as_well_as_a_uri() {
        assert!(options("/tmp/x.db").is_ok());
        assert!(options("sqlite:///tmp/x.db").is_ok());
        assert!(options("file:/tmp/x.db").is_ok());
    }

    #[test]
    fn an_index_definition_gives_its_parts_and_its_where() {
        assert_eq!(
            index_parts("CREATE INDEX i ON t (a, lower(b), ')x(') WHERE c > 0 AND d = ')'"),
            Some(("a, lower(b), ')x('".into(), "c > 0 AND d = ')'".into()))
        );
        assert_eq!(
            index_parts("create unique index \"on (\" on \"t (\" (a)"),
            Some(("a".into(), String::new())),
            "a quoted name with ON and a bracket in it"
        );
        assert_eq!(index_parts("CREATE INDEX i ON t"), None);
    }

    #[test]
    fn identifiers_and_literals_survive_a_quote() {
        assert_eq!(quote("we\"ird"), "\"we\"\"ird\"");
        assert_eq!(literal("it's"), "'it''s'");
    }

    /// Rows as SQLite counts them, `n` of them, a hundred characters each.
    fn series(n: usize) -> String {
        format!(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < {n}) \
             SELECT i, substr(hex(zeroblob(50)), 1, 100) FROM s"
        )
    }

    /// Read as rows arrive and stopped at the cap: a result of exactly the
    /// cap is whole, the one after it is not, and either way the
    /// connection is ready for the next statement.
    #[tokio::test]
    async fn the_row_cap_is_exact_on_a_streamed_result() -> Result<()> {
        let db =
            SqliteDb::connect("sqlite::memory:", Duration::from_secs(30), Access::ReadOnly).await?;
        let run = |sql: String| {
            let db = &db;
            async move {
                db.query_cancellable(&sql, "", &CancellationToken::new(), Duration::from_secs(30))
                    .await
            }
        };
        let whole = run(series(ROW_CAP)).await?;
        assert_eq!((whole.rows.len(), whole.truncated), (ROW_CAP, false));
        assert_eq!(whole.columns.len(), 2);

        let cut = run(series(ROW_CAP + 1)).await?;
        assert_eq!((cut.rows.len(), cut.truncated), (ROW_CAP, true));

        let none = run("SELECT 1 AS a WHERE 0".into()).await?;
        assert!(none.rows.is_empty() && !none.truncated);
        assert_eq!(none.columns.len(), 1, "the columns come from the statement");
        Ok(())
    }

    /// A home directory is a username, and an error message is something
    /// people paste into bug reports.
    #[test]
    fn a_home_directory_is_shortened() {
        let Some(home) = dirs::home_dir() else { return };
        let path = format!("{}/db/x.sqlite", home.display());
        let said = display_path(&path);
        assert_eq!(said, "~/db/x.sqlite");
        assert!(!said.contains(home.to_str().unwrap_or("?")));
    }
}

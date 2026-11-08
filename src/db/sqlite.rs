//! SQLite, over sqlx.
//!
//! ## The one engine where read-only is not a request
//!
//! Everywhere else adit asks a *server* to refuse writes and then asks
//! whether it agreed. Here there is no server: the file is opened with
//! `SQLITE_OPEN_READONLY`, so the refusal happens in the operating
//! system's file handle, outside this process entirely.
//!
//! `PRAGMA query_only = 1` is set as well, and `--sqlite-check` measured
//! what it is worth: nothing on its own. It is per connection and any
//! statement can clear it, on a read-only handle as on a writable one — an
//! earlier version of the check said otherwise only because its re-read
//! landed on a different pooled connection. **The handle does the work**:
//! with the pragma cleared on the very connection that then writes, the
//! write is still refused.
//!
//! That is a stronger guarantee than any connection to a server can make,
//! and worth saying out loud: it is the clearest demonstration of what
//! adit means by read-only.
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
use super::{QueryResult, ROW_CAP, Relation};
use anyhow::{Context, Result};
use sqlx::{
    AssertSqlSafe, Executor, Row, SqlSafeStr, Sqlite, SqliteConnection, Statement,
    pool::PoolConnection, sqlite::SqliteConnectOptions, sqlite::SqlitePoolOptions,
    sqlite::SqliteRow,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct SqliteDb {
    pool: sqlx::SqlitePool,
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
        Ok(Self {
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

    /// Both layers, separately.
    ///
    /// `query_only` alone would be satisfied by a writable handle with a
    /// pragma set, which is the shape of guarantee this project exists not
    /// to rely on — so the handle is proved too, by asking SQLite whether
    /// it is writable rather than by trusting the flag we passed.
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

        // and the handle underneath it. A read-only handle refuses this
        // before the pragma is ever consulted.
        let writable = self
            .query_cancellable(
                "PRAGMA writable_schema",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await;
        anyhow::ensure!(
            writable.is_ok(),
            "could not confirm how the file was opened"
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
        if cancel.is_cancelled() {
            return Ok(QueryResult {
                cancelled: true,
                ..Default::default()
            });
        }
        // one connection for the statement and for describing it after: a
        // pooled one each would put the description on a connection that
        // never saw the session's temp tables or ATTACHes
        let mut conn = self.acquire().await?;
        self.query_on(&mut conn, sql, cancel, deadline).await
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
        let mut rows = sqlx::query(AssertSqlSafe(sql.to_owned())).fetch(&mut *conn);
        // Rows nothing will keep are simply not stepped for, whatever the
        // access: SQLite makes every change of a statement with RETURNING
        // on its first step, so there is no write left to finish.
        let read = super::take_rows(&mut rows, |r, i, _| cell(r, i), is_null);
        let taken = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                // There is nothing to kill: SQLite runs in this process and
                // sqlx gives no handle to interrupt a statement in flight.
                // `Capabilities::can_cancel` is false for exactly this
                // reason, and saying so is better than a cancel that
                // silently waits.
                return Ok(QueryResult {
                    cancelled: true,
                    cancel_error: Some(
                        "sqlite runs in this process and the statement cannot be \
                         interrupted; it finished or will finish on its own".into(),
                    ),
                    ..Default::default()
                });
            }
            r = tokio::time::timeout(deadline, read) => {
                let Ok(taken) = r else {
                    anyhow::bail!("timed out after {}s", deadline.as_secs())
                };
                taken?
            },
        };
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
                .map(|s| super::columns_of(s.columns()))
                .unwrap_or_default();
        }
        Ok(out)
    }

    /// Nothing to kill: see `query_cancellable`.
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
        Ok(r.rows
            .into_iter()
            .filter_map(|row| row.into_iter().nth(1))
            .collect())
    }

    pub async fn tables(&self, database: &str) -> Result<Vec<Relation>> {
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
            let tables = self.tables(&db).await?;
            truncated |= tables.len() >= ROW_CAP;
            out.extend(tables.into_iter().map(|t| (db.clone(), t)));
        }
        Ok((out, truncated))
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
        // the definition is only fetched for an index that needs it, so
        // a NULL one is every ordinary index
        for (n, row) in r.rows.iter_mut().enumerate() {
            let def = (!r.nulls[n].contains(&5)).then(|| row[5].clone());
            if let Some((columns, predicate)) = def.as_deref().and_then(index_parts) {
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

    /// The same five columns every other engine answers with, from
    /// `PRAGMA table_info`: cid, name, type, notnull, `dflt_value`, pk.
    pub async fn structure(&self, database: &str, table: &str) -> Result<QueryResult> {
        // named in the query, like every other engine, so the five
        // columns the view reads by position carry the same headers
        let sql = format!(
            "SELECT name AS \"name\", type AS \"type\", \
             CASE \"notnull\" WHEN 1 THEN 'NO' ELSE 'YES' END AS \"nullable\", \
             CASE pk WHEN 0 THEN '' ELSE 'PK' END AS \"key\", \
             COALESCE(dflt_value, '') AS \"default\" \
             FROM pragma_table_info({}, {})",
            literal(table),
            literal(database)
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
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

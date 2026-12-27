//! `MySQL` over sqlx.
//!
//! Shares the typed-row shape with Postgres but differs in catalog depth,
//! identifier quoting and TLS handling.

use super::access::{Access, MYSQL_SESSION_READ_ONLY};
use super::{QueryResult, Relation, StatementDeadline, cancelled};
use anyhow::{Context, Result};
use sqlx::{
    AssertSqlSafe, Connection, Executor, MySql, MySqlConnection, Row, SqlSafeStr, Statement,
    mysql::MySqlConnectOptions, mysql::MySqlPoolOptions, mysql::MySqlRow, pool::PoolConnection,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct MySqlDb {
    pool: sqlx::MySqlPool,
    access: Access,
    mariadb: bool,
    /// the connection serving each running query, for `kill`
    in_flight: super::InFlight<u64>,
    pub(super) session: tokio::sync::Mutex<Option<super::SessionState>>,
}

async fn set_timeout(
    conn: &mut MySqlConnection,
    mariadb: bool,
    deadline: Duration,
) -> Result<(), sqlx::Error> {
    let (variable, limit) = if mariadb {
        ("max_statement_time", deadline.as_secs())
    } else {
        ("max_execution_time", deadline.as_secs() * 1000)
    };
    sqlx::query(AssertSqlSafe(format!("SET SESSION {variable} = {limit}")))
        .execute(conn)
        .await?;
    Ok(())
}

async fn server_deadline(conn: &mut MySqlConnection) -> Result<bool, sqlx::Error> {
    match set_timeout(conn, false, super::QUERY_TIMEOUT).await {
        Ok(()) => Ok(false),
        Err(sqlx::Error::Database(e))
            if e.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                .is_some_and(|e| e.number() == 1193) =>
        {
            set_timeout(conn, true, super::QUERY_TIMEOUT).await?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

impl MySqlDb {
    /// These servers commonly require TLS while presenting a self-signed
    /// certificate that Rust's TLS stack rejects, so callers usually want
    /// `?ssl-mode=REQUIRED`: encrypt, do not verify.
    pub async fn connect(
        url: &str,
        creds: super::Creds<'_>,
        deadline: Duration,
        access: Access,
    ) -> Result<Self> {
        // built from options rather than handed the url, so a password
        // resolved from gopass never has to be written into the config
        let mut opts = if let Some(d) = super::dsn::parse_go_mysql(url) {
            // sqlx accepts this form and parses it as a database name
            // against localhost, so understanding it here is the difference
            // between the right server and a silent wrong one
            let mut o = MySqlConnectOptions::new().host(&d.host).port(d.port);
            if !d.user.is_empty() {
                o = o.username(&d.user);
            }
            if !d.password.is_empty() {
                o = o.password(&d.password);
            }
            if !d.database.is_empty() {
                o = o.database(&d.database);
            }
            if let Some(mode) = d.ssl_mode {
                o = o.ssl_mode(mode.parse().map_err(|_| {
                    anyhow::anyhow!("unsupported tls mode in the connection string")
                })?);
            }
            o
        } else {
            super::dsn::strip_jdbc(url)
                .parse::<MySqlConnectOptions>()
                .with_context(|| format!("parsing {}", super::redact_url(url)))?
        };
        if !creds.user.is_empty() {
            opts = opts.username(creds.user);
        }
        if !creds.password.is_empty() {
            opts = opts.password(creds.password);
        }
        if !creds.database.is_empty() {
            opts = opts.database(creds.database);
        }
        // the first connection proves the server is there; the pool opens
        // its own on first use
        let mut first: MySqlConnection =
            super::first_connection(&opts, deadline, url, creds.database).await?;
        let mariadb = tokio::time::timeout(deadline, server_deadline(&mut first))
            .await
            .context("timed out setting MySQL server deadline")?
            .context("setting MySQL server deadline")?;
        let _ = first.close().await;
        let pool = MySqlPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(deadline)
            .after_connect(move |conn, _| {
                Box::pin(set_timeout(conn, mariadb, super::QUERY_TIMEOUT))
            })
            .connect_lazy_with(opts);
        Ok(Self {
            pool,
            access,
            mariadb,
            in_flight: super::InFlight::new(),
            session: tokio::sync::Mutex::new(None),
        })
    }

    pub fn access(&self) -> Access {
        self.access
    }

    pub fn database(&self) -> Option<String> {
        self.pool
            .connect_options()
            .get_database()
            .map(str::to_owned)
    }

    pub(super) async fn set_statement_timeout(
        &self,
        conn: &mut MySqlConnection,
        deadline: Duration,
    ) -> Result<()> {
        set_timeout(conn, self.mariadb, deadline).await?;
        Ok(())
    }

    pub async fn close(&self) {
        let mut session = self.session.lock().await;
        drop(session.take());
        self.pool.close().await;
    }

    /// `@@transaction_read_only` reports the session value, which is the one
    /// that refuses DDL; the transaction's own access mode is not readable
    /// this way, so do not be tempted to check it inside the transaction.
    pub async fn verify_read_only(&self) -> Result<()> {
        let r = self
            .query_cancellable(
                if self.mariadb {
                    "SELECT @@tx_read_only"
                } else {
                    "SELECT @@transaction_read_only"
                },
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
            "statements run with read-only={got:?}; refusing to open a read-only connection"
        );
        Ok(())
    }

    pub async fn query_cancellable(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        let budget = StatementDeadline::new(deadline);
        let Some(mut conn) = budget.setup(cancel, self.acquire(deadline)).await? else {
            return Ok(cancelled());
        };
        let result = self.execute(&mut conn, sql, query_id, cancel, budget).await;
        if super::discard_connection(&result) {
            conn.close_on_drop();
        }
        result
    }

    /// A connection of the pool's own, for statements that must all run on
    /// one; see `Db::session`.
    pub async fn acquire(&self, deadline: Duration) -> Result<PoolConnection<MySql>> {
        tokio::time::timeout(deadline, self.pool.acquire())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out after {}s acquiring a connection",
                    deadline.as_secs()
                )
            })?
            .context("acquiring a connection")
    }

    /// `sql` on `conn`, under this connection's access.
    pub async fn query_on(
        &self,
        conn: &mut MySqlConnection,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        self.execute(
            conn,
            sql,
            query_id,
            cancel,
            StatementDeadline::new(deadline),
        )
        .await
    }

    async fn execute(
        &self,
        conn: &mut MySqlConnection,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: StatementDeadline,
    ) -> Result<QueryResult> {
        if cancel.is_cancelled() {
            return Ok(cancelled());
        }

        if !self.access.is_read_only() {
            return self.run(conn, sql, query_id, cancel, deadline, None).await;
        }

        let Some(mut tx) = deadline
            .setup(cancel, async {
                // re-sent for every statement rather than once per connection: the
                // user's own SQL may run SET SESSION TRANSACTION READ WRITE, and
                // that would otherwise stay on this pooled connection
                sqlx::raw_sql(MYSQL_SESSION_READ_ONLY)
                    .execute(&mut *conn)
                    .await
                    .context("entering read-only mode")?;
                // the plain BEGIN inherits the session's access mode; it adds the
                // refusal of SET TRANSACTION READ WRITE while a statement is in
                // flight, which the session setting alone does not give
                conn.begin().await.context("starting a transaction")
            })
            .await?
        else {
            return Ok(cancelled());
        };
        let out = self
            .run(&mut tx, sql, query_id, cancel, deadline, None)
            .await;
        // nothing was written, so a failed rollback is not worth replacing
        // the query's own error with; dropping tx queues one too
        let _ = tx.rollback().await;
        out
    }

    pub(super) async fn run(
        &self,
        conn: &mut MySqlConnection,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: StatementDeadline,
        conn_id: Option<u64>,
    ) -> Result<QueryResult> {
        // MySQL kills by connection id, so read it from the connection we
        // are about to run on
        let conn_id = if let Some(id) = conn_id {
            id
        } else {
            let Some(id) = deadline
                .setup(cancel, async {
                    sqlx::query_scalar("SELECT CONNECTION_ID()")
                        .fetch_one(&mut *conn)
                        .await
                        .context("reading connection id")
                })
                .await?
            else {
                return Ok(cancelled());
            };
            id
        };
        deadline.check()?;
        // until this returns, `kill` can stop it from outside
        let _held = self.in_flight.hold(query_id, conn_id);

        let read = async {
            if self.mariadb && self.access.is_read_only() {
                // MariaDB prepares compound commands that can COMMIT and lift the guard.
                conn.prepare(AssertSqlSafe(format!("EXPLAIN {sql}")).into_sql_str())
                    .await
                    .context(super::error::MariaDbReadOnlyPreflight)?;
                deadline.check()?;
                if cancel.is_cancelled() {
                    return Ok(None);
                }
            }
            let prepared = {
                let mut rows = sqlx::query(AssertSqlSafe(sql.to_owned())).fetch(&mut *conn);
                self.take(conn_id, &mut rows).await
            };
            match prepared {
                // see `unpreparable`; never on a read-only connection, where
                // the refusal is part of what keeps it read-only
                Err(e) if !self.access.is_read_only() && unpreparable(&e) => {
                    let mut rows = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).fetch(&mut *conn);
                    Ok((self.take(conn_id, &mut rows).await?, true))
                }
                r => r.map(|t| (t, false)),
            }
            .map(Some)
        };
        let taken = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let cancel_error = self.kill_conn(conn_id).await;
                return Ok(QueryResult { cancelled: true, cancel_error, ..Default::default() });
            }
            r = tokio::time::timeout_at(deadline.end, read) => {
                let Ok(taken) = r else {
                    // a timeout leaves the statement running server-side
                    let why = self.kill_conn(conn_id).await;
                    anyhow::bail!(
                        "timed out after {}s{}",
                        deadline.limit.as_secs(),
                        why.map_or_else(String::new, |w| format!("; {w}"))
                    )
                };
                taken?
            },
        };

        let Some((taken, as_text)) = taken else {
            return Ok(cancelled());
        };
        let mut out = taken.out;
        // a statement the server would not prepare has no columns to find
        // by preparing it again
        if !taken.saw_row && !as_text {
            // no row to read them from, but the statement knows: sqlx
            // cached it when it ran, so preparing it again is a lookup, not
            // a round trip. Should that fail, an empty column list is the
            // old answer, not a reason to fail a query that succeeded.
            out.columns = (&mut *conn)
                .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
                .await
                .map_or_default(|s| super::columns_of(s.columns()));
        }
        Ok(out)
    }

    /// The rows `rows` yields, and any it will not keep dealt with.
    async fn take<S>(&self, conn_id: u64, rows: &mut S) -> Result<super::Taken>
    where
        S: futures::Stream<Item = Result<MySqlRow, sqlx::Error>> + Unpin,
    {
        let taken = super::take_rows(rows, cell_to_string, is_null).await?;
        if taken.more {
            self.finish_unread(conn_id, rows).await?;
        }
        Ok(taken)
    }

    /// Rows the result will not keep are still coming. On a read-only
    /// connection nothing the statement does can be lost, so it is stopped
    /// and what was already sent is read away. On a writable one it is not:
    /// `KILL QUERY` part-way through a write to a table without
    /// transactions leaves half of it done. Read to the end, keeping none
    /// of it, as `fetch_all` used to and still keep.
    async fn finish_unread<S>(&self, conn_id: u64, rows: &mut S) -> Result<()>
    where
        S: futures::Stream<Item = Result<MySqlRow, sqlx::Error>> + Unpin,
    {
        if self.access.is_read_only() {
            let _ = self.kill_conn(conn_id).await;
            // the end, or the kill's own error: both mean it stopped
            let _ = super::drain(rows).await;
            return Ok(());
        }
        super::drain(rows).await.context("running query")
    }

    /// Stop the query running under `query_id`, by its connection. One that
    /// has finished, or never started, has nothing left to stop.
    pub async fn kill(&self, query_id: &str) -> Result<()> {
        match self.in_flight.get(query_id) {
            Some(conn_id) => self
                .kill_conn(conn_id)
                .await
                .map_or(Ok(()), |why| Err(anyhow::anyhow!(why))),
            None => Ok(()),
        }
    }

    /// `KILL QUERY` stops the statement but leaves the session, which is
    /// what we want: the pooled connection stays usable. Returns the reason
    /// on failure rather than printing it, because stderr goes nowhere while
    /// the TUI owns the screen.
    async fn kill_conn(&self, conn_id: u64) -> Option<String> {
        let sql = format!("KILL QUERY {conn_id}");
        sqlx::query(AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .err()
            .map(|e| format!("could not kill the query on connection {conn_id}: {e}"))
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        let r = self
            .query_cancellable(
                "SELECT schema_name FROM information_schema.schemata \
                 WHERE schema_name NOT IN ('information_schema','performance_schema','sys','mysql') \
                 ORDER BY schema_name",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await?;
        Ok(r.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }

    /// Columns, types, nullability and key membership.
    ///
    /// `COLUMN_TYPE` rather than `DATA_TYPE`, so `varchar(64)` and
    /// `tinyint(1)` keep the length that distinguishes them; `COLUMN_KEY`
    /// distinguishes PRI, UNI and MUL, which the other two engines cannot.
    pub async fn structure(&self, database: &str, table: &str) -> Result<QueryResult> {
        let sql = format!(
            "SELECT COLUMN_NAME AS `name`, COLUMN_TYPE AS `type`, \
             IS_NULLABLE AS `nullable`, COLUMN_KEY AS `key`, \
             COALESCE(COLUMN_DEFAULT, '') AS `default` \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' \
             ORDER BY ORDINAL_POSITION",
            database.replace('\'', "''"),
            table.replace('\'', "''")
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }

    pub async fn foreign_key_columns(&self, database: &str, table: &str) -> Result<QueryResult> {
        // Hex literals keep relation names as data under any MySQL SQL mode.
        let database = super::hex_capped(database.as_bytes(), database.len());
        let table = super::hex_capped(table.as_bytes(), table.len());
        let sql = format!(
            "SELECT table_schema, table_name, constraint_name, column_name, \
                    referenced_table_schema, referenced_table_name, referenced_column_name \
             FROM information_schema.key_column_usage \
             WHERE table_schema = CONVERT(X'{}' USING utf8mb4) \
               AND table_name = CONVERT(X'{}' USING utf8mb4) \
               AND referenced_table_name IS NOT NULL \
             ORDER BY table_schema, table_name, constraint_name, ordinal_position",
            &database[2..],
            &table[2..]
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }

    pub async fn tables(&self, database: &str) -> Result<(Vec<Relation>, bool)> {
        let sql = format!(
            "SELECT table_name, {KIND} FROM information_schema.tables \
             WHERE table_schema = '{}' ORDER BY table_name",
            database.replace('\'', "''")
        );
        let r = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        Ok(super::relations(r))
    }

    /// Indexes on one table.
    ///
    /// `information_schema.statistics` rather than `SHOW INDEX`, because
    /// it is one row per column and that needs grouping, which `SHOW` is
    /// not a subquery for.
    ///
    /// A functional index part (8.0.13 on) has no `column_name`, only an
    /// `expression`, and `GROUP_CONCAT` skips NULLs — so an index on
    /// `(CASE WHEN created_at >= … THEN tx END)` listed no columns at all.
    /// The expression is stored with its quotes backslash-escaped, which is
    /// undone here. A server older than that has no such column and no
    /// such indexes, and gets the plain query.
    pub async fn indexes(&self, database: &str, table: &str) -> Result<QueryResult> {
        let part = "COALESCE(column_name, \
                    REPLACE(expression, CONCAT(CHAR(92), CHAR(39)), CHAR(39)))";
        let r = self.index_query(database, table, part).await;
        match r {
            Err(e)
                if super::ServerError::from_error(&e).code.as_deref() == Some(UNKNOWN_COLUMN) =>
            {
                self.index_query(database, table, "column_name").await
            }
            r => r,
        }
    }

    async fn index_query(&self, database: &str, table: &str, part: &str) -> Result<QueryResult> {
        let sql = format!(
            "SELECT index_name AS `name`, \
             GROUP_CONCAT({part} ORDER BY seq_in_index SEPARATOR ', ') AS `columns`, \
             IF(MAX(non_unique) = 0, 'yes', '') AS `unique`, \
             IF(index_name = 'PRIMARY', 'primary key', LOWER(MAX(index_type))) AS `kind`, \
             '' AS `where` \
             FROM information_schema.statistics \
             WHERE table_schema = '{}' AND table_name = '{}' \
             GROUP BY index_name \
             ORDER BY index_name = 'PRIMARY' DESC, index_name",
            database.replace('\'', "''"),
            table.replace('\'', "''")
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }

    /// Every table on the server, for the picker.
    pub async fn all_tables(&self) -> Result<(Vec<(String, Relation)>, bool)> {
        let sql = format!(
            "SELECT table_schema, table_name, {KIND} FROM information_schema.tables \
             WHERE table_schema NOT IN \
               ('mysql', 'information_schema', 'performance_schema', 'sys') \
             ORDER BY table_schema, table_name"
        );
        let r = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        Ok(super::qualified(r))
    }
}

/// A relation's kind in the spelling `db::Kind::parse` reads. MySQL has
/// no materialized views; `SYSTEM VIEW` is a view as far as a reader is
/// concerned.
const KIND: &str = "IF(table_type IN ('VIEW', 'SYSTEM VIEW'), 'view', 'table')";

/// The code an unknown column fails with, as `ServerError` carries it: the
/// SQLSTATE, not MySQL's own 1054. `--query-check` asserts the server
/// really sends it, since the index fallback for old servers hangs on it.
pub const UNKNOWN_COLUMN: &str = "42S22";

/// `ER_UNSUPPORTED_PS`: "This command is not supported in the prepared
/// statement protocol yet". adit sends every statement prepared, and the
/// server will not prepare `CREATE` or `DROP` of a procedure, function,
/// trigger or event, `BEGIN`, `LOCK TABLES` and more; such a statement is
/// sent again as text, which the server runs.
const UNSUPPORTED_PS: u16 = 1295;

/// Whether the server refused to prepare `e`'s statement, and only that.
///
/// The text protocol runs several statements at once, so it must never be
/// handed two. It is not: a prepare parses the whole text first, and two
/// statements fail that with a syntax error (1064), not this. So a 1295
/// means the server read exactly one statement — a stored program's body,
/// `;`s and all, included. `--query-check` asserts that.
fn unpreparable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::Database(d))
                if d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                    .is_some_and(|m| m.number() == UNSUPPORTED_PS)
        )
    })
}

fn is_null(row: &MySqlRow, i: usize) -> bool {
    use sqlx::ValueRef;
    row.try_get_raw(i).is_ok_and(|v| v.is_null())
}

/// The cell's text. `None` for a type adit cannot read, which the caller
/// records and reports rather than showing a placeholder as the value.
fn cell_to_string(row: &MySqlRow, i: usize, declared: &str) -> Option<String> {
    if is_null(row, i) {
        return Some("NULL".into());
    }
    // MySQL sends BOOLEAN as TINYINT(1), so an integer probe would win and
    // render 1/0 where the other engines render true/false
    let is_bool = declared.eq_ignore_ascii_case("boolean") || declared.eq_ignore_ascii_case("bool");
    if is_bool && let Ok(v) = row.try_get::<bool, _>(i) {
        return Some(v.to_string());
    }
    // TIME is a duration, -838:59:59 to 838:59:59, so use MySqlTime,
    // which writes hours unpadded.
    if declared.eq_ignore_ascii_case("time") {
        return row
            .try_get::<sqlx::mysql::types::MySqlTime, _>(i)
            .ok()
            .map(|t| pad_hours(&t.to_string()));
    }
    // the server's internal form, a 4-byte SRID and then WKB: shown as
    // bytes, which is what it is, and what `ST_AsText` turns into words
    if declared.eq_ignore_ascii_case("geometry") {
        return row
            .try_get_unchecked::<Vec<u8>, _>(i)
            .ok()
            .map(|v| super::hex(&v));
    }
    // the server sends a decimal as its text in both protocols, and that
    // text is the value. Never through f64, and never through
    // `rust_decimal` either: it holds 28 digits, so DECIMAL(38,18) came
    // back rounded and DECIMAL(65,30) not at all
    if declared.to_ascii_uppercase().starts_with("DECIMAL") {
        return row.try_get_unchecked::<String, _>(i).ok();
    }
    if let Ok(v) = row.try_get::<String, _>(i) {
        return Some(v);
    }
    for f in [
        |r: &MySqlRow, i: usize| r.try_get::<i64, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<u64, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<i32, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<bool, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<f64, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| {
            r.try_get::<time::PlainDateTime, _>(i)
                .map(|v| super::datetime_text(v, false))
        },
        |r: &MySqlRow, i: usize| r.try_get::<time::Date, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<serde_json::Value, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<Vec<u8>, _>(i).map(|v| super::hex(&v)),
    ] {
        if let Ok(v) = f(row, i) {
            return Some(v);
        }
    }
    None
}

/// `1:02:03` as the server writes it, `01:02:03`.
fn pad_hours(t: &str) -> String {
    let (sign, rest) = match t.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", t),
    };
    match rest.split_once(':') {
        Some((h, tail)) if h.len() < 2 => format!("{sign}0{h}:{tail}"),
        _ => t.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARIA: &str = "mysql://adit:adit@127.0.0.1:13307/adit_dev?ssl-mode=DISABLED";

    #[tokio::test]
    #[ignore = "requires the optional MariaDB fixture; mise run mariadb-check"]
    async fn mariadb_deadlines_cover_initial_and_pooled_connections() {
        let mut first = MySqlConnection::connect(MARIA).await.unwrap();
        assert!(server_deadline(&mut first).await.unwrap());
        let initial: f64 = sqlx::query_scalar("SELECT @@max_statement_time")
            .fetch_one(&mut first)
            .await
            .unwrap();
        assert_eq!(initial, super::super::QUERY_TIMEOUT.as_secs_f64());
        first.close().await.unwrap();
        let db = MySqlDb::connect(
            MARIA,
            super::super::Creds::default(),
            super::super::QUERY_TIMEOUT,
            Access::ReadWrite,
        )
        .await
        .unwrap();
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(db.acquire(super::super::QUERY_TIMEOUT).await.unwrap());
        }
        for conn in &mut held {
            let seconds: f64 = sqlx::query_scalar("SELECT @@max_statement_time")
                .fetch_one(&mut **conn)
                .await
                .unwrap();
            assert_eq!(seconds, super::super::QUERY_TIMEOUT.as_secs_f64());
        }
        let conn = &mut held[0];
        sqlx::raw_sql("SET SESSION max_statement_time = 0.1")
            .execute(&mut **conn)
            .await
            .unwrap();
        let error = db
            .query_on(
                conn,
                "SELECT SLEEP(2)",
                "deadline",
                &CancellationToken::new(),
                Duration::from_secs(3),
            )
            .await
            .unwrap_err();
        assert!(super::super::error::server_answered(&error), "{error:#}");
        assert!(
            super::super::ServerError::from_error(&error)
                .message
                .contains("max_statement_time"),
            "{error:#}"
        );
        db.query_on(
            conn,
            "SELECT 1",
            "reuse",
            &CancellationToken::new(),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        drop(held);
        db.close().await;
    }
}

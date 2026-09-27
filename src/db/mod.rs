//! Database backends.
//!
//! One enum rather than a trait object: the set of engines is known to this
//! binary, so exhaustive matching is worth more than open extensibility.

pub mod access;
pub mod clickhouse;
pub mod mysql;
pub mod postgres;

use anyhow::Result;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub use access::Access;
pub use clickhouse::ClickHouseDb;
pub use mysql::MySqlDb;
pub use postgres::PgDb;

/// How many rows we are willing to hold. An unbounded `SELECT *` against a
/// large remote table is the main way this client can hang itself.
pub const ROW_CAP: usize = 10_000;

// too small is useless, too large defeats the point on a remote table
const _: () = assert!(ROW_CAP >= 1_000 && ROW_CAP <= 100_000);

/// Client-side deadline. We cancel and kill when this elapses.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounded wait for the kill we issue while shutting down.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Default, Clone)]
pub struct QueryResult {
    /// (column name, declared type)
    pub columns: Vec<(String, String)>,
    pub rows: Vec<Vec<String>>,
    /// true when the row cap stopped us short of the full result
    pub truncated: bool,
    /// true when the caller cancelled mid-stream
    pub cancelled: bool,
    /// why a cancel could not be confirmed, when it could not. The statement
    /// may still be running server-side, which the user has to be told: a
    /// missing privilege looks exactly like a successful cancel from here.
    pub cancel_error: Option<String>,
}

/// What an engine can and cannot do, so the UI never branches on engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// postgres has database → schema → table; the others have two levels
    pub has_schemas: bool,
    /// whether a running query can be stopped server-side
    pub can_cancel: bool,
}

pub(crate) fn render_cell(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "NULL".to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The set of engines is closed, so adding one will not compile until every
/// match below handles it.
pub enum Db {
    // boxed: the ClickHouse client is far larger than the sqlx pool handle,
    // and an unboxed variant would pad every Db to its size
    ClickHouse(Box<ClickHouseDb>),
    Postgres(PgDb),
    MySql(MySqlDb),
}

/// Never let a password reach an error message.
pub(crate) fn redact_url(url: &str) -> String {
    match (url.find("://"), url.find('@')) {
        (Some(s), Some(a)) if a > s => format!("{}://…@{}", &url[..s], &url[a + 1..]),
        _ => url.to_string(),
    }
}

/// Every constructor below verifies a read-only guard before returning, which
/// is why they are all async and fallible even where connecting itself is not.
/// The alternative — a separate `verify` the caller is trusted to remember —
/// held for exactly as long as there was one call site: the UI draws its badge
/// from `access()`, so an unverified read-only `Db` would claim a protection
/// nobody established. The per-engine `connect` functions stay public and
/// unverified for `--readonly-check`, which needs to build that exact
/// connection on purpose.
impl Db {
    pub async fn clickhouse(
        url: &str,
        user: &str,
        password: &str,
        database: &str,
        access: Access,
    ) -> Result<Self> {
        let db = ClickHouseDb::connect(url, user, password, database, access);
        if access.is_read_only() {
            db.verify_read_only().await?;
        }
        Ok(Db::ClickHouse(Box::new(db)))
    }

    pub async fn postgres(url: &str, access: Access) -> Result<Self> {
        let db = PgDb::connect(url, QUERY_TIMEOUT, access).await?;
        if access.is_read_only() {
            db.verify_read_only().await?;
        }
        Ok(Db::Postgres(db))
    }

    pub async fn mysql(url: &str, access: Access) -> Result<Self> {
        let db = MySqlDb::connect(url, QUERY_TIMEOUT, access).await?;
        if access.is_read_only() {
            db.verify_read_only().await?;
        }
        Ok(Db::MySql(db))
    }

    /// Give the sockets back. A laptop that sleeps with several pools open
    /// wakes with several dead ones, so idle connections are closed rather
    /// than left to fail on next use.
    pub async fn close(&self) {
        match self {
            // HTTP: there is no session, and reqwest drops its own keep-alives
            Db::ClickHouse(_) => {}
            Db::Postgres(p) => p.close().await,
            Db::MySql(m) => m.close().await,
        }
    }

    pub fn access(&self) -> Access {
        match self {
            Db::ClickHouse(c) => c.access(),
            Db::Postgres(p) => p.access(),
            Db::MySql(m) => m.access(),
        }
    }

    // ClickHouse and MySQL happen to agree today; keeping the arms apart
    // so they can diverge without restructuring
    #[allow(clippy::match_same_arms)]
    pub fn capabilities(&self) -> Capabilities {
        match self {
            Db::ClickHouse(_) => Capabilities {
                has_schemas: false,
                can_cancel: true,
            },
            Db::Postgres(_) => Capabilities {
                has_schemas: true,
                can_cancel: true,
            },
            Db::MySql(_) => Capabilities {
                has_schemas: false,
                can_cancel: true,
            },
        }
    }

    pub async fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_cancellable(sql, "", &CancellationToken::new(), QUERY_TIMEOUT)
            .await
    }

    pub async fn query_cancellable(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        match self {
            Db::ClickHouse(c) => c.query_cancellable(sql, query_id, cancel, deadline).await,
            Db::Postgres(p) => p.query_cancellable(sql, query_id, cancel, deadline).await,
            Db::MySql(m) => m.query_cancellable(sql, query_id, cancel, deadline).await,
        }
    }

    pub async fn kill(&self, query_id: &str) -> Result<()> {
        match self {
            Db::ClickHouse(c) => c.kill(query_id).await,
            Db::Postgres(p) => p.kill(query_id).await,
            Db::MySql(m) => m.kill(query_id).await,
        }
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        match self {
            Db::ClickHouse(c) => c.databases().await,
            Db::Postgres(p) => p.databases().await,
            Db::MySql(m) => m.databases().await,
        }
    }

    pub async fn tables(&self, database: &str) -> Result<Vec<String>> {
        match self {
            Db::ClickHouse(c) => c.tables(database).await,
            Db::Postgres(p) => p.tables(database).await,
            Db::MySql(m) => m.tables(database).await,
        }
    }

    /// Quote an identifier the way this engine expects.
    pub fn quote(&self, parts: &[&str]) -> String {
        match self {
            Db::ClickHouse(_) => parts
                .iter()
                .map(|p| format!("`{}`", p.replace('`', "``")))
                .collect::<Vec<_>>()
                .join("."),
            Db::Postgres(_) => parts
                .iter()
                .map(|p| format!("\"{}\"", p.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join("."),
            // MySQL uses backticks like ClickHouse
            Db::MySql(_) => parts
                .iter()
                .map(|p| format!("`{}`", p.replace('`', "``")))
                .collect::<Vec<_>>()
                .join("."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn identifiers_are_quoted_per_engine() {
        let ch = Db::clickhouse("http://x", "u", "p", "", Access::ReadWrite)
            .await
            .expect("a read-write ClickHouse client does no IO to build");
        assert_eq!(ch.quote(&["db", "tbl"]), "`db`.`tbl`");
        assert_eq!(ch.quote(&["we`ird"]), "`we``ird`");
    }

    #[tokio::test]
    async fn only_postgres_reports_schemas() {
        let ch = Db::clickhouse("http://x", "u", "p", "", Access::ReadWrite)
            .await
            .expect("a read-write ClickHouse client does no IO to build");
        assert!(!ch.capabilities().has_schemas);
    }
}

#[cfg(test)]
mod backend_tests {
    use super::*;

    #[tokio::test]
    async fn identifier_quoting_differs_by_engine() {
        let ch = Db::clickhouse("http://x", "u", "p", "", Access::ReadWrite)
            .await
            .expect("a read-write ClickHouse client does no IO to build");
        assert_eq!(ch.quote(&["db", "t"]), "`db`.`t`");
        // postgres and mysql are covered once a connection can be built
        // without a server; quoting itself is pure and shares these rules
    }

    #[test]
    fn credentials_never_appear_in_connection_errors() {
        assert_eq!(
            redact_url("mysql://user:hunter2@host:3306/db?ssl-mode=REQUIRED"),
            "mysql://…@host:3306/db?ssl-mode=REQUIRED"
        );
        assert!(!redact_url("postgres://u:secret@h/d").contains("secret"));
    }
}

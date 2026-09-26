//! `ClickHouse` access.
//!
//! Results come back as a byte stream in a text format rather than typed
//! rows — see docs/ARCHITECTURE.md. Everything is rendered to `String` here;
//! a typed cell model comes later with the adapter trait.

use anyhow::{Context, Result};
use clickhouse::{Client, Compression};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct Db {
    client: Client,
}

#[derive(Debug, Default, Clone)]
pub struct QueryResult {
    /// (column name, declared type)
    pub columns: Vec<(String, String)>,
    pub rows: Vec<Vec<String>>,
    /// true when the row cap stopped us short of the full result
    pub truncated: bool,
    /// true when the caller cancelled mid-stream
    pub cancelled: bool,
}

/// How many rows we are willing to hold. An unbounded `SELECT *` against a
/// large remote table is the main way this client can hang itself.
pub const ROW_CAP: usize = 10_000;

/// Client-side deadline. We cancel and kill when this elapses.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Server-side backstop, deliberately longer than `QUERY_TIMEOUT` so the
/// client normally wins and can kill cleanly. This exists for the case no
/// client-side code can cover: the app crashing mid-query.
const MAX_EXECUTION_TIME: &str = "60";

/// Bounded wait for the kill we issue while shutting down.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

// Too small is useless; too large defeats the point on a remote table.
const _: () = assert!(ROW_CAP >= 1_000 && ROW_CAP <= 100_000);

impl Db {
    pub fn connect(url: &str, user: &str, password: &str) -> Self {
        Self {
            client: Client::default()
                .with_url(url)
                .with_user(user)
                .with_password(password)
                // text formats are not LZ4 framed; leaving compression on
                // yields Decompression("incorrect magic number")
                .with_compression(Compression::None)
                // without this, Decimal arrives as a bare JSON number and
                // loses precision through f64
                .with_setting("output_format_json_quote_decimals", "1")
                .with_setting("output_format_json_quote_64bit_integers", "1")
                // backstop for abandoned queries; see MAX_EXECUTION_TIME
                .with_setting("max_execution_time", MAX_EXECUTION_TIME),
        }
    }

    /// The crate parses `?` as a bind placeholder. We never bind, so every
    /// `?` in user SQL is literal and must be escaped.
    pub(crate) fn escape(sql: &str) -> String {
        sql.replace('?', "??")
    }

    pub async fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_cancellable(sql, "", &CancellationToken::new(), QUERY_TIMEOUT)
            .await
    }

    /// Streams the result, stopping early on cancellation or at `ROW_CAP`.
    ///
    /// Cancelling here only stops *us reading*. The server keeps working
    /// until `kill` targets `query_id`, which is why the id is explicit.
    /// `deadline` bounds the whole exchange, connect included. A black-holed
    /// endpoint — a dropped VPN route, say — otherwise waits forever.
    pub async fn query_cancellable(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        tokio::time::timeout(deadline, self.run(sql, query_id, cancel))
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {}s", deadline.as_secs()))?
    }

    async fn run(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
    ) -> Result<QueryResult> {
        let mut q = self.client.query(&Self::escape(sql));
        if !query_id.is_empty() {
            q = q.with_setting("query_id", query_id);
        }
        let mut cursor = q
            .fetch_bytes("JSONCompactEachRowWithNamesAndTypes")
            .context("submitting query")?;

        let mut out = QueryResult::default();
        let mut pending = String::new();
        let mut header = 0usize;

        loop {
            let chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    out.cancelled = true;
                    break;
                }
                c = cursor.next() => c.context("reading result stream")?,
            };
            let Some(chunk) = chunk else { break };
            pending.push_str(&String::from_utf8_lossy(&chunk));

            while let Some(nl) = pending.find('\n') {
                let line: String = pending.drain(..=nl).collect();
                let line = line.trim_end();
                if line.is_empty() {
                    continue;
                }
                match header {
                    0 => {
                        let names: Vec<String> =
                            serde_json::from_str(line).context("parsing column names")?;
                        out.columns = names.into_iter().map(|n| (n, String::new())).collect();
                        header = 1;
                    }
                    1 => {
                        let types: Vec<String> =
                            serde_json::from_str(line).context("parsing column types")?;
                        for (i, t) in types.into_iter().enumerate() {
                            if let Some(c) = out.columns.get_mut(i) {
                                c.1 = t;
                            }
                        }
                        header = 2;
                    }
                    _ => {
                        if out.rows.len() >= ROW_CAP {
                            out.truncated = true;
                            break;
                        }
                        let vals: Vec<serde_json::Value> =
                            serde_json::from_str(line).context("parsing result row")?;
                        out.rows.push(vals.iter().map(render_cell).collect());
                    }
                }
            }
            if out.truncated {
                break;
            }
        }

        Ok(out)
    }

    /// Stop the query server-side. Dropping the read future does not.
    pub async fn kill(&self, query_id: &str) -> Result<()> {
        let sql = format!(
            "KILL QUERY WHERE query_id = '{}' SYNC",
            query_id.replace('\'', "''")
        );
        self.query(&sql).await.map(|_| ())
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        let r = self
            .query("SELECT name FROM system.databases ORDER BY name")
            .await?;
        Ok(r.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }

    pub async fn tables(&self, database: &str) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT name FROM system.tables WHERE database = '{}' ORDER BY name",
            database.replace('\'', "''")
        );
        let r = self.query(&sql).await?;
        Ok(r.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }
}

fn render_cell(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "NULL".to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clickhouse crate parses `?` as a bind placeholder and rejects
    /// arbitrary SQL containing one. We never bind, so every `?` is literal.
    #[test]
    fn question_marks_are_escaped() {
        assert_eq!(Db::escape("SELECT 1"), "SELECT 1");
        assert_eq!(Db::escape("SELECT 'what?'"), "SELECT 'what??'");
        assert_eq!(Db::escape("SELECT 'huh??'"), "SELECT 'huh????'");
    }

    #[test]
    fn cells_render_null_and_strings_without_quotes() {
        assert_eq!(render_cell(&serde_json::Value::Null), "NULL");
        assert_eq!(render_cell(&serde_json::json!("a")), "a");
        assert_eq!(render_cell(&serde_json::json!(1)), "1");
        // decimals arrive as strings and must survive byte-for-byte
        assert_eq!(
            render_cell(&serde_json::json!("123456789.123456789012345678")),
            "123456789.123456789012345678"
        );
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn result_defaults_are_not_truncated_or_cancelled() {
        let r = QueryResult::default();
        assert!(!r.truncated);
        assert!(!r.cancelled);
        assert!(r.rows.is_empty());
    }
}

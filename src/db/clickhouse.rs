//! `ClickHouse` over HTTP. Results arrive as a text byte stream, not typed
//! rows, so every value is rendered to `String` here.

use super::access::{Access, CLICKHOUSE_READONLY};
use super::{QUERY_TIMEOUT, QueryResult, ROW_CAP, render_cell};
use anyhow::{Context, Result};
use clickhouse::{Client, Compression};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct ClickHouseDb {
    client: Client,
    access: Access,
}

/// Longer than `QUERY_TIMEOUT` so the client normally kills first; this only
/// matters when nothing client-side is left running, such as after a crash.
const MAX_EXECUTION_TIME: &str = "60";

/// An explicit config field beats what the connection string carried; an
/// empty one means "whatever the DSN said".
fn pick<'a>(configured: &'a str, from_dsn: Option<&'a str>) -> &'a str {
    if configured.is_empty() {
        from_dsn.unwrap_or("")
    } else {
        configured
    }
}

impl ClickHouseDb {
    /// `url` may use the `clickhouse://` scheme other tools write; see
    /// `dsn::clickhouse_url` for why the port is not rewritten with it.
    pub fn connect(url: &str, creds: super::Creds<'_>, access: Access) -> Result<Self> {
        let target = super::dsn::clickhouse_target(url).map_err(|e| anyhow::anyhow!(e))?;
        // config wins where it says something; otherwise take what the DSN
        // carried, which for a stored connection string is everything
        let user = pick(creds.user, target.user.as_deref());
        let password = pick(creds.password, target.password.as_deref());
        let database = pick(creds.database, target.database.as_deref());
        let mut client = Client::default()
            .with_url(&target.url)
            .with_user(user)
            .with_password(password)
            // text formats are not LZ4 framed; compression breaks fetch_bytes
            .with_compression(Compression::None)
            // without these, Decimal arrives as a JSON number and loses
            // precision through f64
            .with_setting("output_format_json_quote_decimals", "1")
            .with_setting("output_format_json_quote_64bit_integers", "1")
            .with_setting("max_execution_time", MAX_EXECUTION_TIME);
        if !database.is_empty() {
            client = client.with_database(database);
        }
        // on the client, not per query, so the catalog, the kill path and
        // anything added later inherit it without remembering to
        if access.is_read_only() {
            client = client.with_setting(CLICKHOUSE_READONLY.0, CLICKHOUSE_READONLY.1);
        }
        Ok(Self { client, access })
    }

    pub fn access(&self) -> Access {
        self.access
    }

    /// Read back the setting the server applied to a request of ours. The
    /// value cannot be lowered by the SQL we go on to send, so seeing `2`
    /// here is enough.
    pub async fn verify_read_only(&self) -> Result<()> {
        let r = self
            .query("SELECT value FROM system.settings WHERE name = 'readonly'")
            .await
            .context("asking the server which readonly level it applied")?;
        let got = r
            .rows
            .first()
            .and_then(|c| c.first())
            .map_or("", String::as_str);
        anyhow::ensure!(
            got == CLICKHOUSE_READONLY.1,
            "server applied readonly={got:?}, expected {:?}; refusing to open a read-only connection",
            CLICKHOUSE_READONLY.1
        );
        Ok(())
    }

    /// the crate reads `?` as a bind placeholder; we never bind, so escape it
    pub(crate) fn escape(sql: &str) -> String {
        sql.replace('?', "??")
    }

    pub async fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_cancellable(sql, "", &CancellationToken::new(), QUERY_TIMEOUT)
            .await
    }

    /// Cancelling stops us reading; the server keeps working until `kill`
    /// targets `query_id`, which is why the id is explicit.
    /// `deadline` bounds the whole exchange including connect, because a
    /// black-holed endpoint otherwise waits forever.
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
        let mut budget = super::Budget::default();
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
                        let mut cells: Vec<String> = vals.iter().map(render_cell).collect();
                        if !budget.accept(&mut cells) {
                            out.truncated = true;
                            break;
                        }
                        out.rows.push(cells);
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

    /// Columns, types, nullability and key membership.
    ///
    /// `ClickHouse` carries nullability inside the type — `Nullable(String)` —
    /// so it is derived here rather than read from a column, to keep the
    /// shape identical across the three engines and out of the UI.
    pub async fn structure(&self, database: &str, table: &str) -> Result<QueryResult> {
        let sql = format!(
            "SELECT name AS `name`, type AS `type`, \
             if(startsWith(type, 'Nullable('), 'YES', 'NO') AS `nullable`, \
             if(is_in_primary_key, 'PK', '') AS `key`, \
             default_expression AS `default` \
             FROM system.columns WHERE database = '{}' AND table = '{}' \
             ORDER BY position",
            database.replace('\'', "''"),
            table.replace('\'', "''")
        );
        self.query(&sql).await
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The clickhouse crate parses `?` as a bind placeholder and rejects
    /// arbitrary SQL containing one. We never bind, so every `?` is literal.
    #[test]
    fn question_marks_are_escaped() {
        assert_eq!(ClickHouseDb::escape("SELECT 1"), "SELECT 1");
        assert_eq!(ClickHouseDb::escape("SELECT 'what?'"), "SELECT 'what??'");
        assert_eq!(ClickHouseDb::escape("SELECT 'huh??'"), "SELECT 'huh????'");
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
        assert!(r.rows.is_empty(), "a zero-row result carried {:?}", r.rows);
    }
}

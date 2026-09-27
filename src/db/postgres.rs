//! PostgreSQL over sqlx.
//!
//! Unlike `ClickHouse`, sqlx gives typed rows with runtime metadata, so
//! values are converted to text here rather than parsed out of a stream.

use super::{QueryResult, ROW_CAP};
use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, Column, Row, TypeInfo, postgres::PgPoolOptions, postgres::PgRow};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct PgDb {
    pool: sqlx::PgPool,
}

impl PgDb {
    pub async fn connect(url: &str, deadline: Duration) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(deadline)
            .connect(url)
            .await
            .with_context(|| format!("connecting to {}", super::redact_url(url)))?;
        Ok(Self { pool })
    }

    pub async fn query_cancellable(
        &self,
        sql: &str,
        _query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        // executing on &Pool would require the sql to be 'static; a checked
        // out connection does not
        let mut conn = tokio::time::timeout(deadline, self.pool.acquire())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out after {}s acquiring a connection",
                    deadline.as_secs()
                )
            })?
            .context("acquiring a connection")?;

        if cancel.is_cancelled() {
            return Ok(QueryResult {
                cancelled: true,
                ..Default::default()
            });
        }

        // Postgres identifies a query by the backend serving it, so the id
        // comes from this connection rather than from the caller
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await
            .context("reading backend pid")?;

        // sqlx 0.9 accepts only &'static str by default to discourage
        // injection; this text is the user's own editor buffer
        let run = sqlx::query(AssertSqlSafe(sql.to_owned())).fetch_all(&mut *conn);
        let rows: Vec<PgRow> = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.cancel_backend(pid).await;
                return Ok(QueryResult { cancelled: true, ..Default::default() });
            }
            r = tokio::time::timeout(deadline, run) => {
                let Ok(rows) = r else {
                    // a timeout leaves the statement running server-side
                    self.cancel_backend(pid).await;
                    anyhow::bail!("timed out after {}s", deadline.as_secs())
                };
                rows.context("running query")?
            },
        };

        let mut out = QueryResult::default();
        if let Some(first) = rows.first() {
            out.columns = first
                .columns()
                .iter()
                .map(|c| (c.name().to_string(), c.type_info().name().to_string()))
                .collect();
        }
        out.truncated = rows.len() > ROW_CAP;
        for row in rows.iter().take(ROW_CAP) {
            out.rows.push(
                (0..out.columns.len())
                    .map(|i| cell_to_string(row, i))
                    .collect(),
            );
        }
        Ok(out)
    }

    /// Cancellation happens inside `query_cancellable`, which knows the
    /// backend pid. Nothing to do from the outside.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn kill(&self, _query_id: &str) -> Result<()> {
        Ok(())
    }

    /// Best effort on a second connection; a failure here must not mask the
    /// cancellation the user asked for.
    async fn cancel_backend(&self, pid: i32) {
        let r = sqlx::query("SELECT pg_cancel_backend($1)")
            .bind(pid)
            .execute(&self.pool)
            .await;
        if let Err(e) = r {
            eprintln!("adit: could not cancel postgres backend {pid}: {e}");
        }
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        // schemas, not databases: a connection is bound to one database
        let r = self
            .query_cancellable(
                "SELECT nspname FROM pg_namespace \
                 WHERE nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' \
                 ORDER BY nspname",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await?;
        Ok(r.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }

    pub async fn tables(&self, schema: &str) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT tablename FROM pg_tables WHERE schemaname = '{}' ORDER BY tablename",
            schema.replace('\'', "''")
        );
        let res = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        Ok(res.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }
}

/// Values become text without passing through `f64`; numerics keep their
/// exact decimal representation.
fn cell_to_string(row: &PgRow, i: usize) -> String {
    use sqlx::ValueRef;
    if row.try_get_raw(i).is_ok_and(|v| v.is_null()) {
        return "NULL".into();
    }
    if let Ok(v) = row.try_get::<String, _>(i) {
        return v;
    }
    if let Ok(v) = row.try_get::<rust_decimal::Decimal, _>(i) {
        return v.to_string();
    }
    for f in [
        |r: &PgRow, i: usize| r.try_get::<i64, _>(i).map(|v| v.to_string()),
        |r: &PgRow, i: usize| r.try_get::<i32, _>(i).map(|v| v.to_string()),
        |r: &PgRow, i: usize| r.try_get::<bool, _>(i).map(|v| v.to_string()),
        |r: &PgRow, i: usize| r.try_get::<f64, _>(i).map(|v| v.to_string()),
        |r: &PgRow, i: usize| {
            r.try_get::<chrono::DateTime<chrono::Utc>, _>(i)
                .map(|v| v.to_rfc3339())
        },
        |r: &PgRow, i: usize| {
            r.try_get::<chrono::NaiveDateTime, _>(i)
                .map(|v| v.to_string())
        },
        // text arrays render like ClickHouse's, so the same value looks the
        // same in both engines
        |r: &PgRow, i: usize| {
            r.try_get::<Vec<String>, _>(i)
                .map(|v| serde_json::to_string(&v).unwrap_or_default())
        },
        |r: &PgRow, i: usize| r.try_get::<chrono::NaiveDate, _>(i).map(|v| v.to_string()),
        |r: &PgRow, i: usize| r.try_get::<uuid::Uuid, _>(i).map(|v| v.to_string()),
        |r: &PgRow, i: usize| r.try_get::<serde_json::Value, _>(i).map(|v| v.to_string()),
    ] {
        if let Ok(v) = f(row, i) {
            return v;
        }
    }
    "<unsupported>".into()
}

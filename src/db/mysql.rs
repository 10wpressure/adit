//! MySQL over sqlx.
//!
//! Shares the typed-row shape with Postgres but differs in catalog depth,
//! identifier quoting and TLS handling.

use super::{QueryResult, ROW_CAP};
use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, Column, Row, TypeInfo, mysql::MySqlPoolOptions, mysql::MySqlRow};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct MySqlDb {
    pool: sqlx::MySqlPool,
}

impl MySqlDb {
    /// These servers commonly require TLS while presenting a self-signed
    /// certificate that Rust's TLS stack rejects, so callers usually want
    /// `?ssl-mode=REQUIRED`: encrypt, do not verify.
    pub async fn connect(url: &str, deadline: Duration) -> Result<Self> {
        let pool = MySqlPoolOptions::new()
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

        let rows: Vec<MySqlRow> = tokio::time::timeout(
            deadline,
            sqlx::query(AssertSqlSafe(sql.to_owned())).fetch_all(&mut *conn),
        )
        .await
        .map_err(|_| anyhow::anyhow!("timed out after {}s", deadline.as_secs()))?
        .context("running query")?;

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
                    .map(|i| cell_to_string(row, i, &out.columns[i].1))
                    .collect(),
            );
        }
        Ok(out)
    }

    /// Not implemented: needs `KILL QUERY <id>` on a second connection.
    /// `Capabilities::can_cancel` is false for MySQL.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn kill(&self, _query_id: &str) -> Result<()> {
        Ok(())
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

    pub async fn tables(&self, database: &str) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = '{}' ORDER BY table_name",
            database.replace('\'', "''")
        );
        let r = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        Ok(r.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }
}

fn cell_to_string(row: &MySqlRow, i: usize, declared: &str) -> String {
    use sqlx::ValueRef;
    if row.try_get_raw(i).is_ok_and(|v| v.is_null()) {
        return "NULL".into();
    }
    // MySQL sends BOOLEAN as TINYINT(1), so an integer probe would win and
    // render 1/0 where the other engines render true/false
    let is_bool = declared.eq_ignore_ascii_case("boolean") || declared.eq_ignore_ascii_case("bool");
    if is_bool && let Ok(v) = row.try_get::<bool, _>(i) {
        return v.to_string();
    }
    if let Ok(v) = row.try_get::<String, _>(i) {
        return v;
    }
    // decimals must not pass through f64
    if let Ok(v) = row.try_get::<rust_decimal::Decimal, _>(i) {
        return v.to_string();
    }
    for f in [
        |r: &MySqlRow, i: usize| r.try_get::<i64, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<u64, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<i32, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<bool, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<f64, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| {
            r.try_get::<chrono::NaiveDateTime, _>(i)
                .map(|v| v.to_string())
        },
        |r: &MySqlRow, i: usize| r.try_get::<chrono::NaiveDate, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<serde_json::Value, _>(i).map(|v| v.to_string()),
        |r: &MySqlRow, i: usize| r.try_get::<Vec<u8>, _>(i).map(|v| format!("0x{}", hex(&v))),
    ] {
        if let Ok(v) = f(row, i) {
            return v;
        }
    }
    "<unsupported>".into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02X}");
        s
    })
}

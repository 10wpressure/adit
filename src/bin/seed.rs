//! Populate the dev databases with deterministic fake data.
//!
//! `ClickHouse` is seeded directly. Postgres and `MySQL` have no backend in
//! adit yet, so they are not seeded here.

use adit::db::{Access, Creds, Db};
use adit::seed;
use anyhow::{Context, Result};

const URL: &str = "http://127.0.0.1:18123";
const USER: &str = "adit";
const PASS: &str = "adit";

#[tokio::main]
async fn main() -> Result<()> {
    let data = seed::generate(500, 2_000, 50_000);
    println!(
        "  generated {} users, {} orders, {} events (seed {:#x})",
        data.users.len(),
        data.orders.len(),
        data.events.len(),
        seed::SEED
    );

    let db = Db::clickhouse(
        URL,
        Creds {
            user: USER,
            password: PASS,
            database: "",
        },
        Access::ReadWrite,
    )
    .await?;
    let sql = data.clickhouse_sql();
    let mut applied = 0usize;
    for stmt in sql.split(";\n").filter(|s| !s.trim().is_empty()) {
        db.query(stmt)
            .await
            .with_context(|| format!("applying: {}", &stmt[..stmt.len().min(60)]))?;
        applied += 1;
    }
    println!("  clickhouse: {applied} statements applied");

    for table in ["users", "orders", "events", "torture"] {
        let r = db
            .query(&format!("SELECT count() FROM adit_dev.{table}"))
            .await?;
        let n = r
            .rows
            .first()
            .and_then(|c| c.first())
            .cloned()
            .unwrap_or_default();
        println!("    {table}: {n} rows");
    }
    Ok(())
}

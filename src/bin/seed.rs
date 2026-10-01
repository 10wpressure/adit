//! Populate the dev databases with deterministic fake data.
//!
//! All three, from one generated dataset. It used to be `ClickHouse` only,
//! with the honest note that Postgres and `MySQL` had no backend yet; both
//! landed and nobody came back. The consequence was that the cross-engine
//! comparison this fixture exists for had nothing to compare.

use adit::db::{Access, Creds, Db};
use adit::seed;
use anyhow::{Context, Result};

// the throwaway stack in dev/compose.yaml, on its deliberately offset ports
const CH_URL: &str = "http://127.0.0.1:18123";
const PG_URL: &str = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
const MY_URL: &str = "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED";
const USER: &str = "adit";
const PASS: &str = "adit";

fn creds() -> Creds<'static> {
    Creds {
        user: USER,
        password: PASS,
        database: "",
    }
}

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

    let ch = Db::clickhouse(CH_URL, creds(), Access::ReadWrite).await?;
    apply(&ch, "clickhouse", &data.clickhouse_sql()).await?;
    count(&ch, "clickhouse", "adit_dev.").await?;

    let pg = Db::postgres(PG_URL, creds(), Access::ReadWrite).await?;
    apply(&pg, "postgres", &data.postgres_sql()).await?;
    count(&pg, "postgres", "").await?;

    let my = Db::mysql(MY_URL, creds(), Access::ReadWrite).await?;
    apply(&my, "mysql", &data.mysql_sql()).await?;
    count(&my, "mysql", "").await?;

    Ok(())
}

/// One statement at a time: sqlx's extended protocol refuses several, and
/// splitting keeps the error pointing at the statement that failed rather
/// than at a kilobyte of SQL.
async fn apply(db: &Db, engine: &str, sql: &str) -> Result<()> {
    let mut applied = 0usize;
    for stmt in sql.split(";\n").filter(|s| !s.trim().is_empty()) {
        db.query(stmt)
            .await
            .with_context(|| format!("{engine}, applying: {}", &stmt[..stmt.len().min(60)]))?;
        applied += 1;
    }
    println!("  {engine}: {applied} statements applied");
    Ok(())
}

async fn count(db: &Db, engine: &str, prefix: &str) -> Result<()> {
    for table in ["users", "orders", "events", "torture"] {
        let r = db
            .query(&format!("SELECT count(*) FROM {prefix}{table}"))
            .await
            .with_context(|| format!("{engine}: counting {table}"))?;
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

mod db;
mod ui;

use anyhow::Result;
use db::{Db, QueryResult};

// Hardcoded for the first slice; config comes later.
const URL: &str = "http://127.0.0.1:18123";
const USER: &str = "adit";
const PASS: &str = "adit";

#[tokio::main]
async fn main() -> Result<()> {
    let db = Db::connect(URL, USER, PASS);

    // `adit --dump` prints catalog and a sample query without a TTY, so the
    // data path can be exercised in CI and from scripts.
    if std::env::args().any(|a| a == "--dump") {
        return dump(&db).await;
    }
    if std::env::args().any(|a| a == "--cancel-check") {
        return cancel_check(&db).await;
    }

    ui::run(db).await
}

async fn dump(db: &Db) -> Result<()> {
    let dbs = db.databases().await?;
    println!("databases ({}):", dbs.len());
    for d in &dbs {
        println!("  {d}");
    }

    let target = if dbs.iter().any(|d| d == "adit_dev") {
        "adit_dev"
    } else {
        dbs.first().map(String::as_str).unwrap_or("default")
    };
    let tables = db.tables(target).await?;
    println!("\ntables in {target} ({}):", tables.len());
    for t in &tables {
        println!("  {t}");
    }

    if let Some(t) = tables.first() {
        let sql = format!("SELECT * FROM {target}.{t} LIMIT 5");
        println!("\n{sql}");
        print_result(&db.query(&sql).await?);
    }

    // Standing regression check: Decimal(38,18) must survive exactly. If
    // this ever prints a rounded value, something started routing decimals
    // through f64. See docs/ARCHITECTURE.md.
    if tables.iter().any(|t| t == "types_precision") {
        const EXPECT: &str = "123456789.123456789012345678";
        let r = db
            .query(&format!("SELECT money FROM {target}.types_precision"))
            .await?;
        let got = r
            .rows
            .first()
            .and_then(|c| c.first())
            .cloned()
            .unwrap_or_default();
        println!(
            "\nprecision check: {} (expected {EXPECT}, got {got})",
            if got == EXPECT { "PASS" } else { "FAIL" }
        );
    }
    Ok(())
}

/// Acceptance check for the execution contract: cancelling must stop the query *server-side*,
/// not merely stop us reading. Verified against system.processes.
async fn cancel_check(db: &Db) -> Result<()> {
    use tokio_util::sync::CancellationToken;

    let id = format!("adit-cancel-check-{}", std::process::id());
    let cancel = CancellationToken::new();
    let sql = "SELECT sleep(3), number FROM numbers(20)";

    let running = {
        let (id, cancel) = (id.clone(), cancel.clone());
        let db2 = Db::connect(URL, USER, PASS);
        tokio::spawn(async move { db2.query_cancellable(sql, &id, &cancel).await })
    };

    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let before = count_running(db, &id).await?;
    println!("  in system.processes while running : {before}");

    cancel.cancel();
    let r = running.await??;
    println!("  returned cancelled={} rows={}", r.cancelled, r.rows.len());

    db.kill(&id).await?;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let after = count_running(db, &id).await?;
    println!("  in system.processes after kill    : {after}");

    let ok = before >= 1 && after == 0 && r.cancelled;
    println!("\n  cancel-check: {}", if ok { "PASS" } else { "FAIL" });
    Ok(())
}

async fn count_running(db: &Db, id: &str) -> Result<usize> {
    let sql = format!("SELECT count() FROM system.processes WHERE query_id = '{id}'");
    let r = db.query(&sql).await?;
    Ok(r.rows
        .first()
        .and_then(|c| c.first())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

fn print_result(r: &QueryResult) {
    let header: Vec<String> = r
        .columns
        .iter()
        .map(|(n, t)| format!("{n} [{t}]"))
        .collect();
    println!("  {}", header.join(" | "));
    for row in &r.rows {
        println!("  {}", row.join(" | "));
    }
}

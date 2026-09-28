mod checks;

use adit::config::Config;
use adit::conn::Registry;
use adit::db::{Access, Creds, Db, QueryResult};
use anyhow::{Context, Result};
use std::sync::Arc;

// fallback so a fresh checkout plus `mise run up` works with no setup
const URL: &str = "http://127.0.0.1:18123";
const USER: &str = "adit";
const PASS: &str = "adit";

#[tokio::main]
async fn main() -> Result<()> {
    let started = std::time::Instant::now();
    let args: Vec<String> = std::env::args().collect();
    let profile = flag(&args, "--profile").or_else(|| flag(&args, "-p"));
    let (reg, active, db) = open(profile.as_deref()).await?;
    // connecting is network and possibly a GPG prompt, so it is reported
    // apart from the frame: the 100 ms target is ours, not the server's
    adit::timing("connected", started.elapsed());

    // `adit --dump` prints catalog and a sample query without a TTY, so the
    // data path can be exercised in CI and from scripts.
    if std::env::args().any(|a| a == "--dump") {
        return dump(&db).await;
    }
    if std::env::args().any(|a| a == "--cancel-check") {
        // starts from ClickHouse because the first phases read
        // system.processes; the Postgres and MySQL phases connect themselves
        let ch = Db::clickhouse(
            URL,
            Creds {
                user: USER,
                password: PASS,
                database: "",
            },
            Access::ReadWrite,
        )
        .await?;
        return checks::cancel::cancel_check(&ch).await;
    }
    if std::env::args().any(|a| a == "--switch-check") {
        return checks::switch::switch_check().await;
    }
    if std::env::args().any(|a| a == "--readonly-check") {
        return checks::read_only::read_only_check().await;
    }

    adit::ui::run(reg, &active, db, started).await
}

/// Value of `--name value`, if present.
fn flag(args: &[String], name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).cloned()
}

/// The registry of profiles, plus the one connection to open now. Opening the
/// first profile eagerly keeps startup honest: a config that cannot connect
/// should say so at the prompt, not from inside the TUI.
async fn open(profile: Option<&str>) -> Result<(Registry, String, Arc<Db>)> {
    let path = Config::path();
    if !path.exists() {
        if profile.is_some() {
            anyhow::bail!("no config at {}; cannot select a profile", path.display());
        }
        eprintln!(
            "adit: no config at {}, using the local dev stack",
            path.display()
        );
        let db = Arc::new(
            Db::clickhouse(
                URL,
                Creds {
                    user: USER,
                    password: PASS,
                    database: "",
                },
                Access::ReadWrite,
            )
            .await?,
        );
        return Ok((
            Registry::with_connection("dev", db.clone()),
            "dev".to_string(),
            db,
        ));
    }

    let cfg = Config::load(&path)?;
    let name = cfg.select(profile)?.0.to_string();
    let mut reg = Registry::new(cfg);
    // the registry resolves the password and verifies a read-only guard, so a
    // profile that asked for read-only and did not get it fails here
    let db = reg
        .acquire(&name)
        .await
        .with_context(|| format!("opening profile {name:?}"))?;
    Ok((reg, name, db))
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
        dbs.first().map_or("default", String::as_str)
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
        // printing FAIL and exiting 0 is how a regression ships: `mise run
        // smoke` succeeded either way until this was here
        anyhow::ensure!(
            got == EXPECT,
            "decimal precision lost: expected {EXPECT}, got {got}"
        );
    }
    Ok(())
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

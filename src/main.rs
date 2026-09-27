mod checks;

use adit::config::Config;
use adit::db::{Access, Db, QueryResult};
use anyhow::{Context, Result};

// fallback so a fresh checkout plus `mise run up` works with no setup
const URL: &str = "http://127.0.0.1:18123";
const USER: &str = "adit";
const PASS: &str = "adit";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let profile = flag(&args, "--profile").or_else(|| flag(&args, "-p"));
    let (db, label) = open(profile.as_deref()).await?;

    // `adit --dump` prints catalog and a sample query without a TTY, so the
    // data path can be exercised in CI and from scripts.
    if std::env::args().any(|a| a == "--dump") {
        return dump(&db).await;
    }
    if std::env::args().any(|a| a == "--cancel-check") {
        // starts from ClickHouse because the first phases read
        // system.processes; the Postgres and MySQL phases connect themselves
        let ch = Db::clickhouse(URL, USER, PASS, "", Access::ReadWrite);
        return checks::cancel::cancel_check(&ch).await;
    }
    if std::env::args().any(|a| a == "--readonly-check") {
        return checks::read_only::read_only_check().await;
    }

    adit::ui::run(db, &label).await
}

/// Value of `--name value`, if present.
fn flag(args: &[String], name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).cloned()
}

/// Build a connection from config. The password resolves here, at connect
/// time, not when the config was parsed.
async fn open(profile: Option<&str>) -> Result<(Db, String)> {
    let path = Config::path();
    if !path.exists() {
        if profile.is_some() {
            anyhow::bail!("no config at {}; cannot select a profile", path.display());
        }
        eprintln!(
            "adit: no config at {}, using the local dev stack",
            path.display()
        );
        return Ok((
            Db::clickhouse(URL, USER, PASS, "", Access::ReadWrite),
            "dev".to_string(),
        ));
    }

    let cfg = Config::load(&path)?;
    let (name, p) = cfg.select(profile)?;
    let pw = p
        .resolve_password()
        .with_context(|| format!("resolving the password for profile {name:?}"))?;
    let access = Access::read_only(p.read_only);
    let db = match p.backend {
        adit::config::Backend::ClickHouse => {
            Db::clickhouse(&p.url, &p.user, pw.expose(), &p.database, access)
        }
        adit::config::Backend::Postgres => Db::postgres(&p.url, access).await?,
        adit::config::Backend::MySql => Db::mysql(&p.url, access).await?,
    };

    // before any user SQL can run: a profile that asked for read-only and did
    // not get it must not open at all
    db.verify_access().await.with_context(|| {
        format!("profile {name:?} is configured read_only but the server did not confirm it")
    })?;
    Ok((db, name.to_string()))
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

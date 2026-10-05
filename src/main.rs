// the same allowance `lib.rs` carries: a test that cannot panic cannot
// assert, and the deny exists for the running application
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod checks;
mod query;

use adit::config::Config;
use adit::conn::Registry;
use adit::db::{Access, Creds, Db};
use adit::ui::Settings;
use adit::ui::langmap::LangMap;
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

    // Before anything opens a connection: `query` builds its own registry,
    // because the TUI's survivable-failure handling and its no-config dev
    // fallback are both wrong for a caller that is a program.
    if let Some(parsed) = query::parse(&args) {
        let code = match parsed {
            Ok(a) => query::run(a).await,
            Err(why) => {
                eprintln!("{why}");
                query::USAGE
            }
        };
        std::process::exit(code);
    }

    let profile = flag(&args, "--profile").or_else(|| flag(&args, "-p"));
    // A floor for this run, not a remembered preference: see the access design for
    // why the state file it replaces was not worth building. There is no
    // `--read-write` to match it on purpose — loosening stays a deliberate
    // keystroke on the connection itself.
    let read_only = args.iter().any(|a| a == "--read-only");
    // What the editor starts with. For `adit.nvim`, which hands over the
    // visual selection — a file rather than an argument, because a long
    // statement on argv is shell-quoting misery and lands in the process
    // table besides.
    let initial_sql = match starting_sql(&args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("adit: {e:#}");
            std::process::exit(query::USAGE);
        }
    };
    let (reg, active, opened, mut settings) = open(profile.as_deref(), read_only).await?;
    // set here rather than inside `open`, which has four exits and no
    // business knowing about command-line flags
    settings.read_only_lock = read_only;
    settings.initial_sql = initial_sql;
    let (db, opening_failed) = match opened {
        Ok(db) => (Some(db), None),
        // not fatal: the tunnel may be down or a password command may have
        // failed, and exiting to the shell is the least useful response.
        // Start, say why, and offer the picker.
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    // connecting is network and possibly a GPG prompt, so it is reported
    // apart from the frame: the 100 ms target is ours, not the server's
    adit::timing("connected", started.elapsed());

    // `adit --dump` prints catalog and a sample query without a TTY, so the
    // data path can be exercised in CI and from scripts.
    if std::env::args().any(|a| a == "--dump") {
        // headless, so a connection that will not open is fatal here even
        // though it is survivable in the TUI
        // ...but report why, rather than stashing the reason for a status
        // bar that will never be drawn
        let Some(db) = db.as_ref() else {
            anyhow::bail!("{}", opening_failed.unwrap_or_default());
        };
        return dump(db).await;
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
    if std::env::args().any(|a| a == "--key-probe") {
        let flags = std::env::args()
            .skip_while(|a| a != "--key-probe")
            .nth(1)
            .and_then(|a| a.parse().ok())
            .unwrap_or(checks::key_probe::DEFAULT_FLAGS);
        return checks::key_probe::key_probe(flags);
    }
    if std::env::args().any(|a| a == "--switch-check") {
        return checks::switch::switch_check().await;
    }
    if std::env::args().any(|a| a == "--cross-engine-check") {
        return checks::cross_engine::cross_engine_check().await;
    }
    if std::env::args().any(|a| a == "--stream-check") {
        return checks::stream::stream_check().await;
    }
    if std::env::args().any(|a| a == "--query-check") {
        return checks::query_cli::query_check().await;
    }
    if std::env::args().any(|a| a == "--index-check") {
        return checks::index::index_check().await;
    }
    if std::env::args().any(|a| a == "--structure-check") {
        return checks::structure::structure_check().await;
    }
    if std::env::args().any(|a| a == "--readonly-check") {
        return checks::read_only::read_only_check().await;
    }

    adit::ui::run(reg, &active, settings, db, opening_failed, started).await
}

/// Value of `--name value`, if present.
fn flag(args: &[String], name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).cloned()
}

/// The registry of profiles, plus the one connection to open now. Opening the
/// first profile eagerly keeps startup honest: a config that cannot connect
/// should say so at the prompt, not from inside the TUI.
type Opened = (Registry, String, Result<Arc<Db>>, Settings);

/// The registry of profiles, plus an attempt at the first connection. The
/// attempt's failure comes back rather than propagating: only a broken
/// *config* should stop adit starting at all.
/// `--sql TEXT` or `--sql-file PATH`, for a caller that has a statement
/// already — `adit.nvim` handing over the visual selection, in practice.
fn starting_sql(args: &[String]) -> Result<Option<String>> {
    let literal = flag(args, "--sql");
    let path = flag(args, "--sql-file");
    anyhow::ensure!(
        !(literal.is_some() && path.is_some()),
        "--sql and --sql-file are alternatives, not a pair"
    );
    if let Some(p) = path {
        let text = std::fs::read_to_string(&p).with_context(|| format!("reading {p}"))?;
        return Ok(Some(text));
    }
    Ok(literal)
}

async fn open(profile: Option<&str>, read_only: bool) -> Result<Opened> {
    // applied at every construction below, not just the happy one: a
    // config that fails to load must not quietly drop the floor
    let registry = |c: Config| {
        let r = Registry::new(c);
        if read_only { r.read_only() } else { r }
    };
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
                // the fallback opens writable, which `--read-only` has to
                // reach as well — it is the one connection on this path
                if read_only {
                    Access::ReadOnly
                } else {
                    Access::ReadWrite
                },
            )
            .await?,
        );
        let mut reg = Registry::with_connection("dev", db.clone());
        if read_only {
            reg = reg.read_only();
        }
        return Ok((reg, "dev".to_string(), Ok(db), Settings::default()));
    }

    // A file adit cannot read must not stop adit starting. The error is
    // reported and the application comes up with nothing connected,
    // because exiting to a shell with one line of complaint leaves the
    // person with the broken file and no tool to look at it with.
    // `--dump` still fails: it bails when there is no connection.
    let cfg = match Config::load(&path) {
        Ok(cfg) => cfg,
        Err(e) => {
            return Ok((
                registry(Config::default()),
                String::new(),
                Err(e),
                Settings::default(),
            ));
        }
    };
    // Same for the keymap. Keymap validation made a bad `[keys]` section an error
    // rather than something silently skipped, and it still is — but
    // reporting it on the status bar is not silent, and refusing to open
    // is not a fix anyone can act on.
    let langmap = match LangMap::from_config(&cfg.keys) {
        Ok(m) => m,
        Err(e) => {
            return Ok((registry(cfg), String::new(), Err(e), Settings::default()));
        }
    };
    let name = match cfg.select(profile) {
        Ok((name, _)) => name.to_string(),
        Err(e) => {
            return Ok((registry(cfg), String::new(), Err(e), Settings::default()));
        }
    };
    let settings = Settings {
        langmap,
        fold_others: cfg.tree.fold_others,
        focus_query: cfg.tree.focus_query,
        history_limit: cfg.history.limit,
        // the command-line ones are filled in by the caller: `open` has
        // four exits and no business knowing about flags
        ..Settings::default()
    };
    let mut reg = registry(cfg);
    // the registry resolves the password and verifies a read-only guard, so a
    // profile that asked for read-only and did not get it fails here
    let db = reg.acquire(&name).await;
    Ok((reg, name, db, settings))
}

/// The schemas, where this engine has them.
async fn schemas_of(db: &Db) -> Result<Option<Vec<String>>> {
    if db.connected_database().is_none() {
        return Ok(None);
    }
    Ok(Some(db.schemas().await?))
}

/// Prefer the named one, else whatever came first.
fn pick(from: &[String], preferred: &str) -> String {
    from.iter()
        .find(|d| *d == preferred)
        .or_else(|| from.first())
        .cloned()
        .unwrap_or_else(|| preferred.to_string())
}

async fn dump(db: &Db) -> Result<()> {
    // first, because it is the thing a diagnostic is most often run to
    // settle — and the only way to see from a shell that `--read-only`
    // actually took effect
    println!("access: {}", db.access().label());
    let dbs = db.databases().await?;
    println!("databases ({}):", dbs.len());
    for d in &dbs {
        println!("  {d}");
    }

    // The qualifier tables actually hang from: a schema on Postgres, a
    // database elsewhere. Picking the database on Postgres lists
    // nothing — and the decimal check below is guarded on finding its
    // table, so it would have gone quiet while --dump still exited 0.
    let target = if let Some(schemas) = schemas_of(db).await? {
        println!("\nschemas ({}):", schemas.len());
        for s in &schemas {
            println!("  {s}");
        }
        pick(&schemas, "public")
    } else {
        pick(&dbs, "adit_dev")
    };
    let tables = db.tables(&target).await?;
    anyhow::ensure!(
        !tables.is_empty(),
        "no tables under {target:?}; the catalog is reporting a level that holds none"
    );
    println!("\ntables in {target} ({}):", tables.len());
    for t in &tables {
        println!("  {t}");
    }

    if let Some(t) = tables.first() {
        let sql = format!("SELECT * FROM {target}.{t} LIMIT 5");
        println!("\n{sql}");
        // the same renderer `adit query` uses: two headless paths that can
        // disagree about what a row looks like is one too many
        println!(
            "{}",
            crate::query::render(&db.query(&sql).await?, crate::query::Format::Csv)
        );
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

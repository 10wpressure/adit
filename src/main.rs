// the same allowance `lib.rs` carries: a test that cannot panic cannot
// assert, and the deny exists for the running application
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod catalog_cli;
mod checks;
mod demo;
mod query;

use adit::config::Config;
use adit::conn::Registry;
use adit::db::{Access, Db};
use adit::ui::Settings;
use adit::ui::langmap::LangMap;
use anyhow::{Context, Result};
use std::sync::Arc;

const HELP: &str = "\
adit — a terminal SQL client for MySQL, PostgreSQL, ClickHouse and SQLite

    adit [-p PROFILE] [-g GROUP]... [--read-only] [--sql TEXT | --sql-file PATH]
    adit query ...        run one statement and print it (adit query --help)
    adit profiles|tables|describe ...
                          the catalog without a terminal (adit tables --help)
    adit --demo           a small sample database, no config, no server
    adit --dump           print the catalog and a sample query
                          (--expect-precision: fail without the dev fixture)
    adit --key-probe      report what your terminal sends, for a bug report

Options:
    -p, --profile NAME    which profile to open; default_profile otherwise
    -g, --group NAME      only the profiles in this group, for the whole run;
                          repeat for several. Nothing outside can be opened
        --read-only       refuse writes for this run, whatever the config says
        --sql TEXT        start with this statement in the editor
        --sql-file PATH   ...read it from a file instead
    -V, --version
    -h, --help

Config lives in ~/.config/adit/config.toml, and adit offers to write one
when there is none. It holds references to credentials — a command to run
or an environment variable — never the credentials themselves.";

#[tokio::main]
async fn main() -> Result<()> {
    let started = std::time::Instant::now();
    watch_signals();
    let args: Vec<String> = std::env::args().collect();

    // Before everything: `adit --help` used to try to open the TUI, which
    // is the first thing anyone types and the first thing that would have
    // looked broken.
    // before the config is looked at: the whole point is that there is
    // none
    if args.iter().any(|a| a == "--demo") {
        // the demo has no config and so no groups; a limit it cannot
        // honour is refused, not ignored
        if args.iter().any(|a| a == "-g" || a == "--group") {
            eprintln!("adit: --demo has no groups, so -g has nothing to limit");
            std::process::exit(query::USAGE);
        }
        let (path, db) = demo::open().await?;
        eprintln!("adit: demo database at {}, read-only", path.display());
        let settings = Settings {
            read_only_lock: true,
            ..Settings::default()
        };
        let db = Arc::new(db);
        let reg = Registry::with_connection("demo", db.clone()).read_only();
        return adit::ui::run(reg, "demo", settings, Some(db), None, started).await;
    }
    if wants_global_help(&args) {
        println!("{HELP}");
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("adit {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    // Before anything opens a connection: `query` builds its own registry,
    // because the TUI's survivable-failure handling is wrong for a caller
    // that is a program.
    if let Some(code) = subcommand(&args).await {
        std::process::exit(code);
    }

    // before `open`, which would otherwise spend its own deadline on a
    // default profile pointing at the stopped stack
    if std::env::args().any(|a| checks::NEEDS_STACK.contains(&a.as_str())) {
        checks::stack_is_up().await?;
    }
    let dump_requested = args.iter().any(|a| a == "--dump");
    // Diagnostics own their connections. Opening the user's profile can run a secret helper.
    if !dump_requested {
        if args.iter().any(|a| a == "--sqlite-check") {
            return checks::sqlite_file::sqlite_check().await;
        }
        if args.iter().any(|a| a == "--cancel-check") {
            // starts from ClickHouse because the first phases read
            // system.processes; the Postgres and MySQL phases connect themselves
            let ch = Db::clickhouse(checks::CH_URL, checks::dev_creds(), Access::ReadWrite).await?;
            return checks::cancel::cancel_check(&ch).await;
        }
        if args.iter().any(|a| a == "--key-probe") {
            let flags = flag(&args, "--key-probe")
                .and_then(|a| a.parse().ok())
                .unwrap_or(checks::key_probe::DEFAULT_FLAGS);
            return checks::key_probe::key_probe(flags);
        }
        if args.iter().any(|a| a == "--switch-check") {
            return checks::switch::switch_check().await;
        }
        if args.iter().any(|a| a == "--cross-engine-check") {
            return checks::cross_engine::cross_engine_check().await;
        }
        if args.iter().any(|a| a == "--flood-one") {
            let mut args = std::env::args().skip_while(|a| a != "--flood-one").skip(1);
            let engine = args.next().unwrap_or_default();
            let rows = args.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            let access = args.next().unwrap_or_default();
            return checks::stream::flood_one(&engine, rows, &access).await;
        }
        if args.iter().any(|a| a == "--stream-check") {
            return checks::stream::stream_check().await;
        }
        if args.iter().any(|a| a == "--query-check") {
            return checks::query_cli::query_check().await;
        }
        if args.iter().any(|a| a == "--index-check") {
            return checks::index::index_check().await;
        }
        if args.iter().any(|a| a == "--structure-check") {
            return checks::structure::structure_check().await;
        }
        if args.iter().any(|a| a == "--readonly-check") {
            return checks::read_only::read_only_check().await;
        }
    }
    run_profile(&args, dump_requested, started).await
}

async fn run_profile(
    args: &[String],
    dump_requested: bool,
    started: std::time::Instant,
) -> Result<()> {
    let profile = flag(args, "--profile").or_else(|| flag(args, "-p"));
    let groups = flags(args, &["-g", "--group"]);
    // A floor for this run, not a remembered preference: a persisted
    // permission outlives the reason for it. There is no `--read-write` to
    // match it on purpose — loosening stays a deliberate keystroke on the
    // connection itself.
    let read_only = args.iter().any(|a| a == "--read-only");
    // What the editor starts with. For `adit.nvim`, which hands over the
    // visual selection — a file rather than an argument, because a long
    // statement on argv is shell-quoting misery and lands in the process
    // table besides.
    let initial_sql = match starting_sql(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("adit: {}", adit::ui::whole(&e));
            std::process::exit(query::USAGE);
        }
    };
    let (reg, active, opened, mut settings) = open(profile.as_deref(), read_only, &groups).await?;
    // set here rather than inside `open`, which has four exits and no
    // business knowing about command-line flags
    settings.read_only_lock = read_only;
    settings.initial_sql = initial_sql;
    let (db, opening_failed) = match opened {
        Ok(db) => (Some(db), None),
        // not fatal: the tunnel may be down or a password command may have
        // failed, and exiting to the shell is the least useful response.
        // Start, say why, and leave the tree to open another.
        Err(e) => (None, Some(adit::ui::whole(&e))),
    };
    // connecting is network and possibly a GPG prompt, so it is reported
    // apart from the frame: the 100 ms target is ours, not the server's
    adit::timing("connected", started.elapsed());

    // `adit --dump` prints catalog and a sample query without a TTY, so the
    // data path can be exercised in CI and from scripts.
    if dump_requested {
        // headless, so a connection that will not open is fatal here even
        // though it is survivable in the TUI
        // ...but report why, rather than stashing the reason for a status
        // bar that will never be drawn
        let Some(db) = db.as_ref() else {
            anyhow::bail!("{}", opening_failed.unwrap_or_default());
        };
        return dump(db).await;
    }
    adit::ui::run(reg, &active, settings, db, opening_failed, started).await
}

/// The way out on a signal, for the whole run.
///
/// A secret helper runs in a process group of its own, so the terminal's
/// `^C` or hangup reaches adit and not the helper: left to the signal's
/// default, adit died and the helper waiting on a prompt ran on alone. So
/// `^C`, terminate and hangup end every helper, then adit, with the exit
/// code a shell would report (`128` + the signal).
///
/// Once for the life of the process, because that is how long tokio keeps
/// a signal once it has taken one: a watcher scoped to one call left the
/// rest of the run ignoring `^C`. The TUI, once it is up, takes these
/// itself as a quit, so the terminal is put back first; until then, and
/// in every other mode, they end adit here.
#[cfg(unix)]
fn watch_signals() {
    use tokio::signal::unix::{SignalKind, signal};
    // each one that can be watched, not all or none: one taken and then
    // dropped because another failed would be swallowed for the whole run
    let mut signals: Vec<_> = [
        (SignalKind::interrupt(), 2),
        (SignalKind::terminate(), 15),
        (SignalKind::hangup(), 1),
    ]
    .into_iter()
    .filter_map(|(kind, n)| signal(kind).ok().map(|s| (s, n)))
    .collect();
    if signals.is_empty() {
        return;
    }
    tokio::spawn(async move {
        loop {
            let waits = signals
                .iter_mut()
                .map(|(s, n)| Box::pin(async move { s.recv().await.map(|()| *n) }));
            let (got, ..) = futures::future::select_all(waits).await;
            let Some(signalled) = got else { return };
            if adit::ui::takes_signals() {
                continue;
            }
            adit::config::end_secret_helpers();
            if query::interrupt(signalled) {
                // Give an executing statement time to send its server-side cancel.
                tokio::time::sleep(adit::db::SHUTDOWN_GRACE + std::time::Duration::from_secs(1))
                    .await;
            }
            std::process::exit(128 + signalled);
        }
    });
}

#[cfg(not(unix))]
fn watch_signals() {}

/// `adit query` and the catalog commands, which run without a terminal and
/// exit with their own code. `None` when the arguments are for the TUI.
async fn subcommand(args: &[String]) -> Option<i32> {
    if let Some(parsed) = catalog_cli::parse(args) {
        return Some(match parsed {
            Ok(a) => catalog_cli::run(a).await,
            Err(why) => {
                eprintln!("{why}");
                query::USAGE
            }
        });
    }
    let parsed = query::parse(args)?;
    Some(match parsed {
        Ok(a) => query::run(a).await,
        Err(why) => {
            eprintln!("{why}");
            query::USAGE
        }
    })
}

/// Every value of a flag that may be given more than once.
fn flags(args: &[String], names: &[&str]) -> Vec<String> {
    args.windows(2)
        .filter(|w| names.contains(&w[0].as_str()))
        .map(|w| w[1].clone())
        .collect()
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
/// `-h` meant for adit itself, rather than for `adit query`.
///
/// The subcommand has its own help and its own options; answering with
/// the global one would hide them.
fn wants_global_help(args: &[String]) -> bool {
    // a subcommand's --help is that subcommand's
    args.iter().any(|a| a == "-h" || a == "--help")
        && query::parse(args).is_none()
        && catalog_cli::parse(args).is_none()
}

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

async fn open(profile: Option<&str>, read_only: bool, groups: &[String]) -> Result<Opened> {
    // applied at every construction below, not just the happy one: a
    // config that fails to load must not quietly drop the floor, and a
    // scope must hold even for the registry of a config that failed
    let registry = |c: Config| {
        let r = Registry::new(c);
        let r = if read_only { r.read_only() } else { r };
        if groups.is_empty() {
            r
        } else {
            r.scope(groups.to_vec())
        }
    };
    // a scope that cannot be honoured is refused before the terminal is
    // taken over, like any other usage mistake
    let refuse = |why: String| -> ! {
        eprintln!("adit: {why}");
        std::process::exit(query::USAGE);
    };
    let path = Config::path();
    if !path.exists() {
        // No hardcoded fallback. It used to open ClickHouse on loopback
        // with a guessed password so a fresh checkout worked with no
        // setup; `dev/xdg/adit/config.toml` serves that now, and a
        // published binary that quietly connects somewhere nobody named
        // is both confusing and a small security smell.
        if let Some(p) = profile {
            anyhow::bail!("no config at {}; cannot select {p}", path.display());
        }
        if !groups.is_empty() {
            refuse(format!(
                "no config at {}, so no groups to open",
                path.display()
            ));
        }
        return Ok((
            registry(Config::default()),
            String::new(),
            Err(anyhow::anyhow!(
                "no config at {} — press ␣p to write one",
                path.display()
            )),
            Settings::default(),
        ));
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
    // Same for the keymap. A bad `[keys]` section is an error rather than
    // something silently skipped — but reporting it on the status bar is
    // not silent, and refusing to open is not a fix anyone can act on.
    let langmap = match LangMap::from_config(&cfg.keys) {
        Ok(m) => m,
        Err(e) => {
            return Ok((registry(cfg), String::new(), Err(e), Settings::default()));
        }
    };
    let (cfg, scope_note) = match cfg.scoped(groups, profile) {
        Ok(x) => x,
        Err(e) => refuse(adit::ui::whole(&e)),
    };
    let (theme, mut theme_notes) = adit::ui::theme::Palette::from_config(&cfg.theme);
    // groups a profile asks to be looser than, and the like: said once on
    // the status bar, and never applied
    theme_notes.extend(cfg.warnings());
    let settings = Settings {
        langmap,
        theme,
        theme_notes,
        fold_others: cfg.tree.fold_others,
        focus_query: cfg.tree.focus_query,
        history_limit: cfg.history.limit,
        mouse_enabled: cfg.mouse.enabled,
        scope: groups.to_vec(),
        // the command-line ones are filled in by the caller: `open` has
        // four exits and no business knowing about flags
        ..Settings::default()
    };
    // Scoped away from its default, adit opens on the tree with nothing
    // connected and says why — even when one profile is left, which
    // `select` would otherwise open on its own: a run you limited should
    // not connect anywhere you did not name.
    if profile.is_none()
        && let Some(n) = scope_note
    {
        let why = anyhow::anyhow!("{n} · ⏎ a connection");
        return Ok((registry(cfg), String::new(), Err(why), settings));
    }
    let name = match cfg.select(profile) {
        Ok((name, _)) => name.to_string(),
        Err(e) => return Ok((registry(cfg), String::new(), Err(e), settings)),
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
    Ok(Some(
        db.schemas().await?.into_iter().map(|s| s.name).collect(),
    ))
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
        match t.kind.tag() {
            Some(tag) => println!("  {}  ({tag})", t.name),
            None => println!("  {}", t.name),
        }
    }

    if let Some(t) = tables.first().map(|t| &t.name) {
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
    // smoke and CI pass `--expect-precision`, where a missing table is a
    // failure: `pick` falling back to another database used to skip this
    // in silence and exit 0. Elsewhere `--dump` is a look at any profile,
    // which has no such table, so it only says the check did not run.
    let has_precision = tables.iter().any(|t| t.name == "types_precision");
    if !has_precision {
        anyhow::ensure!(
            !std::env::args().any(|a| a == "--expect-precision"),
            "no types_precision under {target:?}, so the precision check cannot run"
        );
        println!("\nprecision check: not run (no types_precision under {target})");
    }
    if has_precision {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `mise run smoke` and CI's databases job run the same checks. They
    /// drifted while a comment said they could not: CI never ran the
    /// query, SQLite or index checks, so the proofs that `adit query`
    /// cannot write and reads every type exactly ran on one laptop only.
    #[test]
    fn smoke_and_ci_run_the_same_checks() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |p: &str| std::fs::read_to_string(root.join(p)).expect(p);
        let normal = |what: &str| what.trim().trim_end_matches(['"', ',']).trim().to_owned();

        let mise = read("mise.toml");
        let smoke = &mise[mise.find("[tasks.smoke]").expect("a smoke task")..];
        let smoke = &smoke[..smoke[1..].find("\n[").map_or(smoke.len(), |i| i + 1)];
        let mut local: Vec<String> = smoke
            .lines()
            .filter_map(|l| {
                let l = l.trim().trim_start_matches('"');
                l.strip_prefix("cargo run --bin adit -- ")
                    .map(|a| format!("adit {}", normal(a)))
                    .or_else(|| {
                        l.starts_with("cargo run --features dev --bin seed")
                            .then(|| "seed".into())
                    })
            })
            .collect();

        let ci = read(".github/workflows/ci.yml");
        let jobs = &ci[ci.find("  databases:").expect("a databases job")..];
        let mut remote: Vec<String> = jobs
            .lines()
            .filter_map(|l| {
                let l = l.trim().trim_start_matches("run: ");
                l.strip_prefix("./target/debug/adit ")
                    .map(|a| format!("adit {}", normal(a)))
                    .or_else(|| {
                        l.starts_with("cargo run --features dev --bin seed")
                            .then(|| "seed".into())
                    })
            })
            .collect();

        local.sort();
        remote.sort();
        assert!(local.len() > 5, "the smoke list was not read: {local:?}");
        assert_eq!(local, remote, "mise run smoke and CI differ");
    }

    fn argv(rest: &[&str]) -> Vec<String> {
        std::iter::once("adit".to_string())
            .chain(rest.iter().map(|s| (*s).to_string()))
            .collect()
    }

    /// `adit --help` used to try to open the TUI, which is the first thing
    /// anyone types and the first thing that would have looked broken.
    #[test]
    fn help_is_answered_rather_than_opening_the_interface() {
        assert!(wants_global_help(&argv(&["--help"])));
        assert!(wants_global_help(&argv(&["-h"])));
        assert!(!wants_global_help(&argv(&[])));
        assert!(!wants_global_help(&argv(&["-p", "pg-dev"])));
        assert!(!wants_global_help(&argv(&["tables", "--help"])));
        assert!(!wants_global_help(&argv(&["describe", "-h"])));
        // -g is repeatable, under either spelling
        let args = argv(&["-g", "dev", "-p", "x", "--group", "demo"]);
        assert_eq!(flags(&args, &["-g", "--group"]), ["dev", "demo"]);
    }

    /// But the subcommand has its own options, and answering with the
    /// global help would hide them.
    #[test]
    fn query_keeps_its_own_help() {
        assert!(!wants_global_help(&argv(&["query", "--help"])));
        assert!(!wants_global_help(&argv(&["query", "-h"])));
    }

    #[test]
    fn the_help_points_at_the_things_someone_needs_first() {
        for want in ["--profile", "query", "--read-only", "config.toml"] {
            assert!(HELP.contains(want), "the help never mentions {want}");
        }
        // and it says what the config holds, since that is the surprising
        // part of adit's design
        assert!(HELP.contains("never the credentials"), "{HELP}");
    }

    #[test]
    fn sql_and_sql_file_are_alternatives() {
        let both = argv(&["--sql", "x", "--sql-file", "y"]);
        assert!(starting_sql(&both).is_err());
        assert_eq!(
            starting_sql(&argv(&["--sql", "SELECT 1"])).ok().flatten(),
            Some("SELECT 1".to_string())
        );
        assert_eq!(starting_sql(&argv(&[])).ok().flatten(), None);
    }
}

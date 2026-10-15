//! Checks that need real servers, so they cannot be `#[test]`s.
//!
//! Each is a subcommand rather than a test binary: `adit --cancel-check`,
//! `adit --readonly-check`. Both are wired into `mise run smoke`.

pub mod cancel;
pub mod cross_engine;
pub mod index;
pub mod key_probe;
pub mod query_cli;
pub mod read_only;
pub mod sqlite_file;
pub mod stream;
pub mod structure;
pub mod switch;
pub mod types;

use adit::config::{Backend, Config, Profile};

pub const CH_URL: &str = "http://127.0.0.1:18123";
pub const PG_URL: &str = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
pub const MY_URL: &str = "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED";

/// The checks that talk to the compose stack; `--sqlite-check` builds its
/// own file and `--key-probe` reads the terminal.
pub const NEEDS_STACK: [&str; 8] = [
    "--cancel-check",
    "--switch-check",
    "--cross-engine-check",
    "--stream-check",
    "--query-check",
    "--index-check",
    "--structure-check",
    "--readonly-check",
];

/// Refuses to start when the stack is not listening.
///
/// With it stopped, `--query-check` sat for over five minutes: every
/// connection it opened waited out its own deadline. One look at the three
/// ports first turns that into one line, at once, that says what to run.
pub async fn stack_is_up() -> anyhow::Result<()> {
    use std::time::Duration;
    let mut down = Vec::new();
    for (engine, port) in [("postgres", 15432), ("mysql", 13306), ("clickhouse", 18123)] {
        let probe = tokio::net::TcpStream::connect(("127.0.0.1", port));
        if !matches!(
            tokio::time::timeout(Duration::from_secs(1), probe).await,
            Ok(Ok(_))
        ) {
            down.push(format!("{engine} on 127.0.0.1:{port}"));
        }
    }
    anyhow::ensure!(
        down.is_empty(),
        "the dev stack is down ({}): run `mise run up`",
        down.join(", ")
    );
    Ok(())
}

fn profile(backend: Backend, url: &str) -> Profile {
    Profile {
        backend,
        url: url.into(),
        user: "adit".into(),
        database: "adit_dev".into(),
        // a real command, so the blocking-thread resolution path is exercised
        password_command: Some("printf adit".into()),
        read_only: Some(false),
        ..Profile::default()
    }
}

/// The `dev/compose.yaml` stack as profiles, built here rather than read from
/// the user's config so a check can never reach a real database.
pub fn dev_config() -> Config {
    let mut cfg = Config::default();
    cfg.profiles
        .insert("ch-dev".into(), profile(Backend::ClickHouse, CH_URL));
    cfg.profiles
        .insert("pg-dev".into(), profile(Backend::Postgres, PG_URL));
    cfg.profiles
        .insert("my-dev".into(), profile(Backend::MySql, MY_URL));
    cfg
}

/// The throwaway stack's credentials. Literal here and nowhere else: they
/// are in dev/compose.yaml already.
pub fn dev_creds() -> adit::db::Creds<'static> {
    adit::db::Creds {
        user: "adit",
        password: "adit",
        database: "",
    }
}

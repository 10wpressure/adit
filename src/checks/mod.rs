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

use adit::config::{Backend, Config, Profile};

pub const CH_URL: &str = "http://127.0.0.1:18123";
pub const PG_URL: &str = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
pub const MY_URL: &str = "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED";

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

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

async fn silent_peer<T>(
    probe: impl AsyncFnOnce(std::net::SocketAddr) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use anyhow::Context;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("binding a silent loopback peer")?;
    let probe = probe(listener.local_addr()?);
    tokio::pin!(probe);
    let mut held = Vec::new();
    loop {
        tokio::select! {
            result = &mut probe => return result,
            accepted = listener.accept() => {
                // keep sockets open so only the client's deadline ends the probe
                held.push(accepted.context("accepting a probe connection")?.0);
            }
        }
    }
}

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

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use tokio::{io::AsyncReadExt, net::TcpStream, time::timeout};

    #[tokio::test]
    async fn silent_peers_close_on_success_failure_and_cancellation() {
        for outcome in ["success", "failure", "cancellation"] {
            let mut target = None;
            let mut stream = None;
            let result = timeout(
                Duration::from_secs(1),
                super::silent_peer(async |addr| {
                    target = Some(addr);
                    stream = Some(TcpStream::connect(addr).await?);
                    // let the listener accept before the probe finishes
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    match outcome {
                        "success" => Ok(()),
                        "failure" => anyhow::bail!("probe failed"),
                        _ => std::future::pending().await,
                    }
                }),
            )
            .await;
            match outcome {
                "success" => result.unwrap().unwrap(),
                "failure" => assert_eq!(result.unwrap().unwrap_err().to_string(), "probe failed"),
                _ => assert!(result.is_err()),
            }
            assert!(TcpStream::connect(target.unwrap()).await.is_err());
            let mut byte = [0];
            let closed = timeout(Duration::from_secs(1), stream.unwrap().read(&mut byte))
                .await
                .expect("accepted connection was left open");
            assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
        }
    }
}

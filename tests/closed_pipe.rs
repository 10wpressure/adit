//! Keep this test in its own process. On macOS a concurrent spawn can inherit
//! the reader before Rust sets close-on-exec, hiding a broken pipe.

#![cfg(unix)]

mod common;

use std::{fs, process::Command};

use anyhow::Context;
use common::{fixture, run};
use serde_json::{Value, json};

#[test]
fn a_closed_output_pipe_fails_without_replaying_sql() -> anyhow::Result<()> {
    let dir = fixture("pipe")?;
    let setup = run(
        &dir,
        &[
            "query",
            "-p",
            "fixture",
            "--allow-writes",
            "CREATE TABLE t (x)",
        ],
    )?;
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    for (format, expected) in [("json", "1"), ("csv", "2")] {
        for args in [
            &[
                "query",
                "-p",
                "fixture",
                "--allow-writes",
                "INSERT INTO t VALUES (1) RETURNING x",
            ][..],
            &["profiles"],
            &["tables", "-p", "fixture"],
            &["describe", "-p", "fixture", "t"],
        ] {
            let case = format!("{} -f {format}", args[0]);
            let (reader, writer) = std::io::pipe().with_context(|| case.clone())?;
            drop(reader);
            let out = Command::new(env!("CARGO_BIN_EXE_adit"))
                .current_dir(&dir)
                .env("XDG_CONFIG_HOME", &dir)
                .args(args)
                .args(["-f", format])
                .stdout(writer)
                .output()
                .with_context(|| case.clone())?;
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{case}: {err}");
            assert!(
                err.contains("writing output") && !err.contains("panicked"),
                "{case}: {err}"
            );
        }
        let count = run(&dir, &["query", "-p", "fixture", "SELECT count(*) FROM t"])?;
        assert!(
            count.status.success(),
            "count after query -f {format}: {}",
            String::from_utf8_lossy(&count.stderr)
        );
        let result: Value = serde_json::from_slice(&count.stdout)
            .with_context(|| format!("count after query -f {format}"))?;
        assert_eq!(
            result["rows"],
            json!([[expected]]),
            "query -f {format} must insert exactly once"
        );
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

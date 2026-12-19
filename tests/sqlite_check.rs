//! Standalone diagnostics run even on a machine with an unusable default profile.
#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    process::Command,
};

#[test]
fn diagnostics_skip_the_default_profile() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("adit-profile-check-{}", std::process::id()));
    let config = dir.join("adit/config.toml");
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    fs::create_dir(dir.join("adit"))?;
    fs::write(
        &config,
        r#"default_profile = "fixture"
[profiles.fixture]
backend = "postgres"
url = "postgres://fixture@127.0.0.1:1/fixture"
password_command = ": > helper-called; exit 1"
"#,
    )?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let run = |arg| {
        Command::new(env!("CARGO_BIN_EXE_adit"))
            .arg(arg)
            .env("XDG_CONFIG_HOME", &dir)
            .env("TMPDIR", &dir)
            .current_dir(&dir)
            .output()
    };
    let marker = dir.join("helper-called");
    let check = run("--sqlite-check")?;
    let invoked = marker.try_exists()?;
    let probe = run("--key-probe")?;
    let probe_invoked = marker.try_exists()?;
    // Positive control: the same config must really select the fixture and invoke its helper.
    let dump = run("--dump")?;
    let dump_invoked = marker.try_exists()?;
    fs::remove_dir_all(&dir)?;

    assert!(!probe.status.success());
    assert!(String::from_utf8_lossy(&probe.stdout).starts_with("adit key probe"));
    assert!(
        !probe_invoked,
        "--key-probe invoked the default profile helper"
    );
    let report = String::from_utf8(check.stdout)?;
    assert!(
        check.status.success(),
        "{report}\n{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let passed: Vec<_> = report
        .lines()
        .filter_map(|line| line.split_once("PASS (").map(|(phase, _)| phase.trim()))
        .collect();
    assert_eq!(
        passed,
        [
            "missing file",
            "read-write",
            "read-only",
            "layers",
            "indexes"
        ],
        "{report}"
    );
    assert!(
        !invoked,
        "--sqlite-check invoked the default profile helper"
    );
    assert!(
        dump_invoked && !dump.status.success(),
        "--dump must attempt its default profile"
    );
    Ok(())
}

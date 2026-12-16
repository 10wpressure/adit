#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use anyhow::Context;
use serde_json::{Value, json};

#[test]
fn batch_reports_an_error_and_keeps_running_on_the_same_session() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("adit-query-batch-{}", std::process::id()));
    fs::create_dir_all(dir.join("adit"))?;
    let database = dir.join("fixture.db");
    fs::File::create(&database)?;
    let config = dir.join("adit/config.toml");
    fs::write(
        &config,
        format!(
            "[profiles.fixture]\nbackend = \"sqlite\"\nurl = {:?}\nread_only = false\n",
            database.display().to_string()
        ),
    )?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_adit"))
            .args(["query", "-p", "fixture"])
            .args(args)
            .env("XDG_CONFIG_HOME", &dir)
            .output()
    };
    let statements = [
        "BEGIN",
        "CREATE TABLE batch_probe (value text)",
        "INSERT INTO batch_probe VALUES ('é\"value')",
        "SELECT missing FROM batch_probe",
        "SELECT value, NULL, zeroblob(32768) FROM batch_probe",
    ];
    let batch = run(&["--batch", "--allow-writes", &statements.join("; ")]);
    let after = run(&["SELECT count(*) FROM sqlite_schema WHERE name = 'batch_probe'"]);
    fs::remove_dir_all(&dir)?;
    let batch = batch?;
    let after = after?;

    assert_eq!(batch.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&batch.stdout)?;
    assert_eq!(doc["failed"], 1);
    let entries = doc["statements"].as_array().context("statements array")?;
    assert_eq!(entries.len(), statements.len());
    for (entry, statement) in entries.iter().zip(statements) {
        assert_eq!(entry["sql"], statement);
    }
    assert!(entries[3]["error"]["message"].is_string());
    assert!(String::from_utf8_lossy(&batch.stderr).contains("adit: statement 4:"));
    assert_eq!(entries[4]["rows"][0][0], "é\"value");
    assert!(entries[4]["rows"][0][1].is_null());
    assert!(
        entries[4]["rows"][0][2]
            .as_str()
            .is_some_and(|s| s.starts_with("0x"))
    );
    assert_eq!(entries[4]["truncated_cells"], json!([[0, 2]]));
    assert_eq!(entries[4]["unreadable_cells"], json!([]));
    assert_eq!(entries[4]["truncated"], false);

    assert!(after.status.success());
    let after: Value = serde_json::from_slice(&after.stdout)?;
    assert_eq!(after["rows"], json!([["0"]]));
    Ok(())
}

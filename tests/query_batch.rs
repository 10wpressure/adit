#![cfg(unix)]

mod common;

use std::{fs, process::Command};

use anyhow::Context;
use common::{fixture, run};
use serde_json::{Value, json};

#[test]
fn query_demo_needs_no_setup_and_ignores_profiles() -> anyhow::Result<()> {
    let dir = fixture("demo")?;
    let config = dir.join("adit/config.toml");
    let query = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_adit"))
            .env_clear()
            .env("HOME", &dir)
            .env("XDG_CONFIG_HOME", &dir)
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("PATH", "")
            .args(["query", "--demo"])
            .args(args)
            .output()
    };
    let sql = "select id, total from orders order by id limit 2";
    let saved = dir.join("saved.toml");
    fs::rename(&config, &saved)?;
    let strict = query(&["--require-complete", "select NULL, '19.9900'"])?;
    assert!(strict.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&strict.stdout)?["rows"],
        json!([[null, "19.9900"]])
    );
    let first = query(&[sql])?;
    assert!(!config.exists());
    fs::rename(&saved, &config)?;
    let csv = query(&["-f", "csv", sql])?;
    let write = query(&["DELETE FROM orders"])?;
    fs::write(&config, "[broken")?;
    let batch = query(&["--batch", "select count(*) from orders; select 42"])?;
    fs::remove_dir_all(dir)?;

    assert!(first.status.success());
    let doc: Value = serde_json::from_slice(&first.stdout)?;
    assert_eq!(doc["rows"], json!([["1", "19.99"], ["2", "4.50"]]));
    assert!(csv.status.success());
    assert_eq!(csv.stdout, b"id,total\n1,19.99\n2,4.50\n");
    assert_eq!(write.status.code(), Some(1));
    assert!(batch.status.success());
    let batch: Value = serde_json::from_slice(&batch.stdout)?;
    assert_eq!(batch["statements"][0]["rows"], json!([["7"]]));
    assert_eq!(batch["statements"][1]["rows"], json!([["42"]]));
    Ok(())
}

async fn clickhouse_reply(
    body: &str,
    split: usize,
    args: &[&str],
) -> anyhow::Result<std::process::Output> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let dir = fixture(&format!("ch-{}", addr.port()))?;
    fs::write(
        dir.join("adit/config.toml"),
        format!("[profiles.fixture]\nbackend='clickhouse'\nurl='http://{addr}'\n"),
    )?;
    let args = ["query", "-p", "fixture", "--timeout", "3"]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let child = tokio::task::spawn_blocking(move || {
        let out = run(&dir, &args.iter().map(String::as_str).collect::<Vec<_>>());
        fs::remove_dir_all(dir)?;
        out
    });
    let mut queries = 0;
    let serve = async {
        loop {
            let (socket, _) = listener.accept().await?;
            let mut conn = BufReader::new(socket);
            let mut length = None;
            loop {
                let mut line = String::new();
                anyhow::ensure!(conn.read_line(&mut line).await? > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(n.trim().parse()?);
                }
            }
            let mut sql = vec![0; length.context("request length")?];
            conn.read_exact(&mut sql).await?;
            let (reply, cut) =
                if sql == b"SELECT value FROM system.settings WHERE name = 'readonly'" {
                    ("[\"value\"]\n[\"String\"]\n[\"2\"]\n".as_bytes(), 0)
                } else {
                    assert_eq!(sql, b"SELECT 1");
                    queries += 1;
                    (body.as_bytes(), split)
                };
            conn.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                )
                .as_bytes(),
            )
            .await?;
            conn.write_all(&reply[..cut]).await?;
            tokio::task::yield_now().await;
            conn.write_all(&reply[cut..]).await?;
        }
    };
    let out = tokio::select! {
        output = child => output??,
        error = serve => return error,
    };
    assert_eq!(queries, 1, "{out:?}");
    Ok(out)
}

async fn malformed_clickhouse(body: &str, diagnostic: &str) -> anyhow::Result<()> {
    let out = clickhouse_reply(body, body.len() - 1, &["--batch", "SELECT 1; SELECT 2"]).await?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("private-marker"));
    }
    let doc: Value = serde_json::from_slice(&out.stdout)?;
    let err = &doc["statements"][0]["error"];
    assert!(
        err["code"].is_null()
            && err["message"]
                .as_str()
                .is_some_and(|s| s.contains(diagnostic)),
        "{doc}"
    );
    assert_eq!(doc["statements"][1]["error"]["code"], "adit:not-run");
    Ok(())
}

#[tokio::test]
async fn clickhouse_checks_every_record_width() -> anyhow::Result<()> {
    let header = "[\"id\",\"id\"]\n[\"String\",\"Nullable(String)\"]\n";
    let row = "[\"ok\",null]\n";
    let out = clickhouse_reply(&format!("{header}{row}"), 4, &["SELECT 1"]).await?;
    let doc: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(doc["rows"], json!([["ok", null]]));
    assert_eq!(doc["columns"][0]["name"], "id");
    assert_eq!(doc["columns"][1]["name"], "id");
    for (types, count) in [("[]", 0), ("[\"String\",\"private-marker\"]", 2)] {
        malformed_clickhouse(
            &format!("[\"id\"]\n{types}"),
            &format!("expected 1 types, got {count}"),
        )
        .await?;
    }
    for (bad, count) in [
        ("[]", 0),
        ("[\"private-marker\"]", 1),
        ("[\"private-marker\",1,2]", 3),
    ] {
        for i in 0..3 {
            let body = format!("{header}{}{bad}\n{}", row.repeat(i), row.repeat(2 - i));
            malformed_clickhouse(
                &body,
                &format!("row {}: expected 2 cells, got {count}", i + 1),
            )
            .await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn clickhouse_error_frame_is_outside_json() -> anyhow::Result<()> {
    let body =
        "[\"id\"]\n[\"String\"]\n[\"ok\"]\n__exception__\r\nCode: 395. DB::Exception: boom\n";
    let out = clickhouse_reply(body, body.len() - 3, &["SELECT 1"]).await?;
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(doc["error"]["code"], "395");
    malformed_clickhouse("__exception__\r\n", "incomplete ClickHouse exception").await
}

#[tokio::test]
async fn clickhouse_finishes_the_last_record_once() -> anyhow::Result<()> {
    let body = "[\"id\"]\n[\"String\"]\n[\"1\"]\n[\"й\"]";
    for split in [1, body.len() - 3, body.len()] {
        let out = clickhouse_reply(body, split, &["SELECT 1"]).await?;
        assert!(out.status.success(), "{out:?}");
        let doc: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(doc["rows"], json!([["1"], ["й"]]));
        assert_eq!(doc["truncated"], false);
    }
    let csv = clickhouse_reply(body, 9, &["-f", "csv", "SELECT 1"]).await?;
    assert!(csv.status.success(), "{csv:?}");
    assert_eq!(csv.stdout, "id\n1\nй\n".as_bytes());
    let batch = clickhouse_reply(body, 7, &["--batch", "SELECT 1"]).await?;
    assert!(batch.status.success(), "{batch:?}");
    let doc: Value = serde_json::from_slice(&batch.stdout)?;
    assert_eq!(doc["failed"], 0);
    assert_eq!(doc["statements"][0]["rows"], json!([["1"], ["й"]]));
    for empty in ["", "[\"id\"]\n[\"String\"]"] {
        let out = clickhouse_reply(empty, 0, &["SELECT 1"]).await?;
        assert!(out.status.success(), "{out:?}");
    }
    malformed_clickhouse("[\"id\"]\n", "missing column types").await?;
    malformed_clickhouse(
        "[\"id\"]\n\"private-marker\"",
        "invalid ClickHouse column types",
    )
    .await?;
    malformed_clickhouse(
        "[\"id\"]\n[\"String\"]\n[\"1\"]\n[\"private-marker",
        "row 2",
    )
    .await
}

#[test]
fn cli_write_flag_respects_a_read_only_group() -> anyhow::Result<()> {
    let dir = fixture("access")?;
    let path = dir.join("adit/config.toml");
    let profile = fs::read_to_string(&path)?;
    for (locked, allow_writes, writable) in [
        (false, false, false),
        (false, true, true),
        (true, false, false),
        (true, true, false),
    ] {
        fs::write(
            &path,
            format!("{profile}group = \"agent\"\n[groups.agent]\nread_only = {locked}\n"),
        )?;
        let mut args = vec!["query", "-p", "fixture"];
        if allow_writes {
            args.push("--allow-writes");
        }
        let sql = format!("CREATE TABLE probe_{locked}_{allow_writes} (id INTEGER)");
        args.push(&sql);
        let out = run(&dir, &args)?;
        assert_eq!(
            out.status.success(),
            writable,
            "locked={locked}, allow_writes={allow_writes}: {out:?}"
        );
        if !writable {
            assert_eq!(out.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&out.stderr).contains("readonly"));
        }
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn credential_errors_keep_commands_and_output_private() -> anyhow::Result<()> {
    let dir = fixture("helper")?;
    let path = dir.join("adit/config.toml");
    let profile = fs::read_to_string(&path)?;
    let script = dir.join("helper.sh");
    let marker = "output-marker/é \"quote\"";
    fs::write(dir.join("payload"), marker)?;
    // The marker is data read from a file, never interpolated into shell code.
    for (body, reason, blocked) in [
        (":", "produced no output", false),
        (
            "cat payload; cat payload >&2; exit 127",
            "exit status: 127",
            false,
        ),
        (
            "cat payload; cat payload >&2; exit 7",
            "exit status: 7",
            false,
        ),
        (
            "printf 'gpg: ' >&2; cat payload >&2; echo ' Operation not permitted' >&2; exit 2",
            "exit status: 2",
            true,
        ),
        (
            "printf '\\377'; cat payload",
            "produced non-utf8 output",
            false,
        ),
    ] {
        fs::write(&script, body)?;
        for field in ["url", "user", "password"] {
            let config = if field == "url" {
                "[profiles.fixture]\nbackend = \"sqlite\"\n"
            } else {
                &profile
            };
            fs::write(
                &path,
                format!("{config}{field}_command = \"sh ./helper.sh # command-marker\"\n"),
            )?;
            let out = run(&dir, &["query", "-p", "fixture", "select 1"])?;
            assert_eq!(out.status.code(), Some(2), "{field}: {out:?}");
            let error = &serde_json::from_slice::<Value>(&out.stdout)?["error"];
            assert_eq!(error["code"] == "adit:gpg-blocked", blocked);
            assert!(error.to_string().contains(reason), "{field}: {error}");
            for value in [
                String::from_utf8(out.stdout)?,
                String::from_utf8(out.stderr)?,
                error["message"].as_str().unwrap_or_default().into(),
                error["detail"].as_str().unwrap_or_default().into(),
                error["hint"].as_str().unwrap_or_default().into(),
            ] {
                for private in ["command-marker", "output-marker", "helper.sh", marker] {
                    assert!(!value.contains(private), "{field}: {value}");
                }
            }
        }
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn headless_values_do_not_trigger_global_actions() -> anyhow::Result<()> {
    let dir = fixture("flags")?;
    for name in ["--version", "-V", "--demo", "--help", "-h"] {
        fs::write(dir.join(name), "SELECT 42")?;
        let out = run(&dir, &["query", "-p", "fixture", "--file", name])?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout)?["rows"],
            json!([["42"]])
        );
    }
    for flag in ["--version", "-V", "--help", "-h"] {
        let out = run(&dir, &[flag])?;
        assert!(out.status.success() && !out.stdout.is_empty(), "{out:?}");
    }
    for cmd in ["query", "profiles", "tables", "describe"] {
        let out = run(&dir, &[cmd, "--help"])?;
        assert_eq!(out.status.code(), Some(3));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&format!("adit {cmd} ")),
            "{out:?}"
        );
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn ambiguous_compound_batch_is_rejected_before_credentials() -> anyhow::Result<()> {
    let dir = fixture("compound")?;
    fs::write(
        dir.join("adit/config.toml"),
        r#"[profiles.fixture]
backend = "mysql"
url_command = ": > invoked; exit 1"
"#,
    )?;
    let out = run(
        &dir,
        &[
            "query",
            "-p",
            "fixture",
            "--batch",
            "BEGIN NOT ATOMIC END IF; SELECT 1",
        ],
    )?;
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let error = &serde_json::from_slice::<Value>(&out.stdout)?["error"];
    assert_eq!(error["code"], "adit:usage");
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("none of this was run")
    );
    assert!(!dir.join("invoked").exists());
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn empty_sql_is_a_usage_error_before_connecting() -> anyhow::Result<()> {
    let dir = fixture("empty")?;
    fs::write(
        dir.join("adit/config.toml"),
        r#"[profiles.fixture]
backend = "sqlite"
url_command = ": > invoked; echo $PWD/fixture.db"
"#,
    )?;
    let sql = dir.join("empty.sql");
    fs::write(&sql, "-- a comment\n; /* another comment */ ;\n")?;
    let marker = dir.join("invoked");
    for batch in [false, true] {
        for source in ["empty.sql", "-"] {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_adit"));
            cmd.current_dir(&dir)
                .env("XDG_CONFIG_HOME", &dir)
                .args(["query", "-p", "fixture"]);
            if batch {
                cmd.arg("--batch");
            }
            let out = cmd
                .args(["--file", source])
                .stdin(fs::File::open(&sql)?)
                .output()?;
            assert_eq!(out.status.code(), Some(3));
            assert_eq!(
                serde_json::from_slice::<Value>(&out.stdout)?["error"]["code"],
                "adit:usage"
            );
            assert!(!marker.try_exists()?);
        }
    }
    let out = Command::new(env!("CARGO_BIN_EXE_adit"))
        .current_dir(&dir)
        .env("XDG_CONFIG_HOME", &dir)
        .args(["query", "-p", "fixture", "SELECT 1 WHERE FALSE"])
        .output()?;
    assert!(marker.try_exists()? && out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?["rows"],
        json!([])
    );
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn batch_reports_an_error_and_keeps_running_on_the_same_session() -> anyhow::Result<()> {
    let dir = fixture("batch")?;
    let statements = [
        "BEGIN",
        "CREATE TABLE batch_probe (value text)",
        "INSERT INTO batch_probe VALUES ('é\"value')",
        "SELECT missing FROM batch_probe",
        "SELECT value, NULL, zeroblob(32768) FROM batch_probe",
    ];
    let batch = run(
        &dir,
        &[
            "query",
            "-p",
            "fixture",
            "--batch",
            "--allow-writes",
            &statements.join("; "),
        ],
    );
    let after = run(
        &dir,
        &[
            "query",
            "-p",
            "fixture",
            "SELECT count(*) FROM sqlite_schema WHERE name = 'batch_probe'",
        ],
    );
    fs::remove_dir_all(&dir)?;
    let batch = batch?;
    let after = after?;

    assert_eq!(batch.status.code(), Some(1));
    assert!(batch.stdout.ends_with(b"}\n"));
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

#[test]
fn csv_stdout_has_only_the_encoded_records() -> anyhow::Result<()> {
    let dir = fixture("csv")?;
    let cases: &[(&[&str], &[u8])] = &[
        (
            &[
                "query",
                "-p",
                "fixture",
                "-f",
                "csv",
                "SELECT 42 AS v WHERE 0",
            ],
            b"v\n",
        ),
        (
            &["query", "-p", "fixture", "-f", "csv", "SELECT 42 AS v"],
            b"v\n42\n",
        ),
        (
            &["query", "-p", "fixture", "-f", "csv", "SELECT '' AS v"],
            b"v\n\"\"\n",
        ),
        (
            &[
                "query",
                "-p",
                "fixture",
                "-f",
                "csv",
                "SELECT 'first\nlast' AS v",
            ],
            b"v\n\"first\nlast\"\n",
        ),
        (
            &["tables", "-p", "fixture", "-f", "csv"],
            b"database,schema,name,kind,partitions,readable\n",
        ),
        (
            &["profiles", "-f", "csv"],
            b"name,group,backend,read_only,production\nfixture,,sqlite,false,false\n",
        ),
    ];
    let outputs = cases
        .iter()
        .map(|(args, _)| run(&dir, args))
        .collect::<Vec<_>>();
    let json = run(&dir, &["query", "-p", "fixture", "SELECT 42 AS v"]);
    fs::remove_dir_all(dir)?;

    for ((args, expected), output) in cases.iter().zip(outputs) {
        let output = output?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, *expected, "{args:?}");
    }
    let json = json?;
    assert!(json.status.success());
    assert!(json.stdout.ends_with(b"}\n"));
    assert_eq!(
        serde_json::from_slice::<Value>(&json.stdout)?["rows"],
        json!([["42"]])
    );
    Ok(())
}

#[test]
fn rejected_password_options_do_not_echo_the_value() -> anyhow::Result<()> {
    let dir = fixture("password")?;
    let secret = "canary-do-not-log";
    for cmd in ["query", "profiles", "tables", "describe"] {
        for flag in ["--password", "--pass"] {
            let joined = format!("{flag}={secret}");
            for args in [vec![cmd, flag, secret], vec![cmd, &joined]] {
                let out = run(&dir, &args)?;
                assert_eq!(out.status.code(), Some(3));
                assert_eq!(out.stdout.as_slice(), b"");
                let err = String::from_utf8(out.stderr)?;
                assert!(err.contains("password_command") && !err.contains(secret));
            }
        }
        let other = run(&dir, &[cmd, "--bogus"])?;
        assert!(String::from_utf8(other.stderr)?.contains("--bogus"));
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn strict_json_distinguishes_a_full_page_from_a_partial_result() -> anyhow::Result<()> {
    let dir = fixture("complete")?;
    for (n, code) in [(10000, 0), (10001, 1)] {
        let sql = format!(
            "with recursive t(i) as (select 1 union all select i+1 from t where i<{n}) select i from t"
        );
        fs::write(dir.join("q.sql"), &sql)?;
        let path = dir.join("q.sql");
        let output = run(
            &dir,
            &[
                "query",
                "-p",
                "fixture",
                "--require-complete",
                "--file",
                path.to_str().context("path")?,
            ],
        )?;
        assert_eq!(output.status.code(), Some(code));
        let data: Value = serde_json::from_slice(&output.stdout)?;
        if code == 0 {
            assert_eq!(data["row_count"], n);
        } else {
            assert_eq!(data["error"]["code"], "adit:incomplete");
            assert!(data.get("rows").is_none());
            let normal = run(&dir, &["query", "-p", "fixture", &sql])?;
            assert!(normal.status.success());
            assert_eq!(
                serde_json::from_slice::<Value>(&normal.stdout)?["truncated"],
                true
            );
        }
    }
    for opts in [&["--allow-writes"][..], &["--batch"], &["-f", "csv"]] {
        let out = run(
            &dir,
            &[&["query", "--require-complete"][..], opts, &["select 1"]].concat(),
        )?;
        assert_eq!(out.status.code(), Some(3));
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn export_publishes_complete_csv_or_leaves_the_directory_unchanged() -> anyhow::Result<()> {
    let dir = fixture("export")?;
    let file = dir.join("rows.csv");
    let export = |sql: &str| {
        run(
            &dir,
            &["export", "-p", "fixture", "--output", "rows.csv", sql],
        )
    };
    for sql in [
        "select 1; select 2",
        "insert into sqlite_schema values(1,2,3,4,5)",
        "select cast(x'ff' as text)",
        "select zeroblob(65536)",
        "select printf('%070000d',1)",
        "with recursive t(n) as (select 1 union all select n+1 from t where n<20000) select case when n>12000 then abs(-9223372036854775808) else n end from t",
    ] {
        assert!(!export(sql)?.status.success(), "{sql}");
        assert!(!file.exists());
        assert_eq!(dir.read_dir()?.count(), 2);
    }
    let out = export(
        r#"select null as a, '\N' as b, 'NULL' as c, '000.100' as d, 'a,"b' || char(10) as e, x'00ff' as f"#,
    )?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bytes = fs::read_to_string(&file)?;
    assert_eq!(
        bytes,
        "a,b,c,d,e,f\n\\N,\\\\N,NULL,000.100,\"a,\"\"b\n\",0x00FF\n"
    );
    assert!(!export("select 1")?.status.success());
    assert_eq!(fs::read_to_string(&file)?, bytes);
    fs::remove_file(&file)?;
    let sql = "with recursive t(i) as (select 1 union all select i+1 from t where i<10001) select i from t";
    let out = export(sql)?;
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?["row_count"],
        10001
    );
    assert_eq!(fs::read_to_string(&file)?.lines().count(), 10002);
    fs::remove_dir_all(dir)?;
    Ok(())
}

//! `adit --query-check`: the headless subcommand against real servers.
//!
//! The claim this verifies is the one the CLI exists to make: an agent may
//! compose any statement it likes and the database will not change. That is
//! not a promise the client keeps by inspecting SQL — it is the server
//! refusing, which is why the refusal is asserted against a statement the
//! same connection accepts when writes are allowed. Without that control,
//! a check would pass just as well against a CLI whose every statement
//! failed.
//!
//! Exit codes are checked too, because a caller that cannot tell a bad
//! query from a bad tunnel will retry the wrong one.

use super::{CH_URL, MY_URL, PG_URL, dev_config};
use crate::query::{self, Args, Format, Source};
use adit::config::{Backend, Config, Profile};
use anyhow::{Context, Result, ensure};

/// A statement every engine rejects when the session is read-only, and
/// accepts otherwise. Dropped again straight after, so a check leaves
/// nothing behind.
const MAKE: &str = "CREATE TABLE adit_cli_probe (i Int32) ENGINE = Memory";
const MAKE_SQL: &str = "CREATE TABLE adit_cli_probe (i int)";
const DROP: &str = "DROP TABLE adit_cli_probe";
/// Run first, so a check interrupted halfway does not make the next run
/// fail with "already exists" — which reads as the refusal being broken
/// rather than the table being left behind. Found by a control run doing
/// exactly that.
const CLEAN: &str = "DROP TABLE IF EXISTS adit_cli_probe";

struct Engine {
    profile: &'static str,
    make: &'static str,
}

const ENGINES: [Engine; 3] = [
    Engine {
        profile: "ch-dev",
        make: MAKE,
    },
    Engine {
        profile: "pg-dev",
        make: MAKE_SQL,
    },
    Engine {
        profile: "my-dev",
        make: MAKE_SQL,
    },
];

fn args(profile: &'static str, sql: &str, allow_writes: bool) -> Args {
    Args {
        demo: false,
        profile: Some(profile.to_string()),
        database: None,
        timeout: adit::db::QUERY_TIMEOUT,
        format: Format::Json,
        sql: Source::Literal(sql.to_string()),
        allow_writes,
        groups: Vec::new(),
        mode: crate::query::Mode::Single,
    }
}

pub async fn query_check() -> Result<()> {
    println!("query-check");
    let mut failures = 0;

    report("secrets", no_secret_escapes().await, &mut failures);

    for e in &ENGINES {
        report(e.profile, one(e).await, &mut failures);
    }

    report("batch", batch().await, &mut failures);
    report("database", query_database().await, &mut failures);
    report("one conn", one_connection().await, &mut failures);
    report("TUI session", Box::pin(tui_sessions()).await, &mut failures);
    report("routines", routines().await, &mut failures);
    report("bodies", bodies().await, &mut failures);
    report("catalog", catalog().await, &mut failures);
    report("catalog db", catalog_database().await, &mut failures);
    report("catalog cap", catalog_cap().await, &mut failures);
    report("foreign keys", foreign_keys(MY_URL).await, &mut failures);
    report("index parts", index_parts().await, &mut failures);
    report("empty", empty().await, &mut failures);
    report("CH format", clickhouse_output_format().await, &mut failures);
    report("null", nulls().await, &mut failures);
    report("cell loss", incomplete_cells().await, &mut failures);
    report("-g", scope().await, &mut failures);
    report("group", read_only_group().await, &mut failures);
    report("types", super::types::types().await, &mut failures);
    report("connect", connect_failures().await, &mut failures);
    report("server limit", server_timeouts().await, &mut failures);
    report("CLI timeout", statement_timeouts().await, &mut failures);
    report("exit codes", codes().await, &mut failures);

    ensure!(failures == 0, "{failures} check(s) failed");
    println!("\n  query-check: PASS");
    Ok(())
}

/// One line for one check, counted if it failed.
fn report(name: &str, r: Result<String>, failures: &mut usize) {
    match r {
        Ok(note) => println!("  {name:<12} PASS ({note})"),
        Err(why) => {
            println!("  {name:<12} FAIL ({why:#})");
            *failures += 1;
        }
    }
}

async fn one(e: &Engine) -> Result<String> {
    let _ = query::execute(dev_config(), args(e.profile, CLEAN, true)).await;

    // a read lands and carries its shape
    let out = query::execute(dev_config(), args(e.profile, "SELECT 1", false)).await;
    ensure!(out.code == query::OK, "a plain SELECT exited {}", out.code);
    let v: serde_json::Value = serde_json::from_str(&out.data)?;
    ensure!(v["row_count"] == 1, "row_count is {}", v["row_count"]);
    ensure!(
        v["caveats"].is_array(),
        "the caveats field is missing, so a caller cannot tell a capped \
         result from a complete one"
    );

    // the write is refused, by the server
    let out = query::execute(dev_config(), args(e.profile, e.make, false)).await;
    ensure!(
        out.code == query::QUERY_FAILED,
        "a CREATE TABLE under the default exited {}, not {}",
        out.code,
        query::QUERY_FAILED
    );
    // stdout carries the refusal as an error object, and never rows
    let v: serde_json::Value = serde_json::from_str(&out.data)
        .map_err(|e| anyhow::anyhow!("a refused write printed something unparseable: {e}"))?;
    ensure!(
        v["error"]["message"].is_string() && v.get("rows").is_none(),
        "a refused write printed data rather than an error: {v}"
    );

    // the control: the same statement, allowed. Without this the check
    // passes against a CLI that cannot run anything at all.
    let out = query::execute(dev_config(), args(e.profile, e.make, true)).await;
    ensure!(
        out.code == query::OK,
        "--allow-writes could not create the probe table either (exit {}), \
         so the refusal above proves nothing",
        out.code
    );
    let out = query::execute(dev_config(), args(e.profile, DROP, true)).await;
    ensure!(
        out.code == query::OK,
        "could not drop the probe table (exit {})",
        out.code
    );

    Ok("read ok · write refused · allowed write accepted · cleaned up".into())
}

/// A url may legitimately carry an inline password for a local stack, so
/// the one place it could escape is a connect error quoting the url back.
///
/// Captured rather than eyeballed: "I did not see it in the output" is how
/// a leak ships. Every shape a credential arrives in, inline and through
/// the commands that resolve it, against port 1 so each fails to connect
/// and the error quotes what it was given. stdout is checked as well as
/// stderr: with `-f json` the error is data too. The first version only
/// knew the inline url, and three of these went out whole to a prod
/// diagnostic.
/// The profiles `no_secret_escapes` runs, each failing on loopback port 1,
/// and whether each is opened read-write.
fn leaky_profiles() -> (Config, Vec<(&'static str, bool)>) {
    // profile, backend, url, url_command, password_command
    type Case = (
        &'static str,
        Backend,
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
    );
    let cases: [Case; 6] = [
        (
            "inline",
            Backend::Postgres,
            "postgres://adit:S3cretInline@127.0.0.1:1/adit_dev",
            None,
            None,
        ),
        (
            "go-dsn",
            Backend::MySql,
            "",
            Some("printf 'adit:S3cretGoDsn@tcp(127.0.0.1:1)/adit_dev'"),
            None,
        ),
        (
            "at-sign",
            Backend::Postgres,
            "",
            Some("printf 'postgres://adit:S3cret@AtSign@127.0.0.1:1/adit_dev'"),
            None,
        ),
        (
            "query",
            Backend::Postgres,
            "",
            Some("printf 'postgres://127.0.0.1:1/adit_dev?user=adit&password=S3cretQuery'"),
            None,
        ),
        (
            "jdbc",
            Backend::MySql,
            "",
            Some("printf 'jdbc:mysql://adit:S3cretJdbc@127.0.0.1:1/adit_dev'"),
            None,
        ),
        (
            "command",
            Backend::MySql,
            "mysql://adit@127.0.0.1:1/adit_dev",
            None,
            Some("printf S3cretCommand"),
        ),
    ];
    let mut cfg = Config::default();
    for (name, backend, url, url_command, password_command) in cases {
        cfg.profiles.insert(
            name.into(),
            Profile {
                backend,
                url: url.into(),
                url_command: url_command.map(str::to_string),
                password_command: password_command.map(str::to_string),
                ..Profile::default()
            },
        );
    }
    // read-write ClickHouse does no IO to open, so its first failure comes
    // from the query, outside `open`: the case the process-wide scrub is for
    for (name, url, password_command) in [
        ("ch-inline", "http://adit:S3cretChInline@127.0.0.1:1", None),
        (
            "ch-command",
            "http://127.0.0.1:1",
            Some("printf S3cretChCommand"),
        ),
    ] {
        cfg.profiles.insert(
            name.into(),
            Profile {
                backend: Backend::ClickHouse,
                url: url.into(),
                user: "adit".into(),
                password_command: password_command.map(str::to_string),
                ..Profile::default()
            },
        );
    }
    let names: Vec<(&'static str, bool)> = cases
        .iter()
        .map(|c| (c.0, false))
        .chain([("ch-inline", true), ("ch-command", true)])
        .collect();
    (cfg, names)
}

async fn no_secret_escapes() -> Result<String> {
    let (cfg, names) = leaky_profiles();
    // Port 1 on loopback: --allow-writes here has nothing to write to.
    let runs = names.iter().map(|&(name, writes)| {
        let cfg = cfg.clone();
        async move {
            (
                name,
                query::execute(cfg, args(name, "SELECT 1", writes)).await,
            )
        }
    });
    for (name, out) in futures::future::join_all(runs).await {
        let said = format!("{}\n{}", out.notes.join("\n"), out.data);
        ensure!(
            !said.contains("S3cret") && !said.contains("AtSign"),
            "{name}: a password reached the output:\n{said}"
        );
        ensure!(
            out.code != query::OK && (said.contains("127.0.0.1") || said.contains("refused")),
            "{name}: no connect failure was reported, so this proves nothing:\n{said}"
        );
    }
    Ok(format!(
        "{} credential shapes, inline and from commands, reach neither stdout nor stderr",
        names.len()
    ))
}

/// Profiles that cannot connect: nothing listening, a wrong password,
/// and a user spelled like its password.
fn failing_profiles() -> Config {
    let mut cfg = Config::default();
    for (name, backend, url) in [
        (
            "pg-refused",
            Backend::Postgres,
            "postgres://adit@127.0.0.1:1/adit_dev",
        ),
        (
            "my-refused",
            Backend::MySql,
            "mysql://adit@127.0.0.1:1/adit_dev",
        ),
        (
            "pg-badpass",
            Backend::Postgres,
            "postgres://adit@127.0.0.1:15432/adit_dev",
        ),
        (
            "my-badpass",
            Backend::MySql,
            "mysql://adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED",
        ),
    ] {
        cfg.profiles.insert(
            name.into(),
            Profile {
                backend,
                url: url.into(),
                password_command: Some("printf NotAditsPassword".into()),
                ..Profile::default()
            },
        );
    }
    // a user spelled like its password: the server's message names it, so
    // it is cut out — and the code has to survive the cut
    for (name, backend, url) in [
        (
            "pg-userpass",
            Backend::Postgres,
            "postgres://adit_nobody@127.0.0.1:15432/adit_dev",
        ),
        (
            "my-userpass",
            Backend::MySql,
            "mysql://adit_nobody@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED",
        ),
    ] {
        cfg.profiles.insert(
            name.into(),
            Profile {
                backend,
                url: url.into(),
                password_command: Some("printf adit_nobody".into()),
                ..Profile::default()
            },
        );
    }
    cfg
}

/// A connection that cannot open says why, and says it at once.
///
/// sqlx's pool retried a refused connect for the whole 30 s deadline and
/// then reported only `pool timed out`, so a stopped server, a wrong port
/// and a wrong password were one message after one wait. Refused and
/// rejected are asserted fast and in their own words; a host that never
/// answers is the one case that should wait, and is given a short
/// deadline so it can be asserted to.
async fn connect_failures() -> Result<String> {
    use std::time::{Duration, Instant};
    const FAST: Duration = Duration::from_secs(2);

    let cfg = failing_profiles();

    for name in ["pg-refused", "my-refused"] {
        let t0 = Instant::now();
        let out = query::execute(cfg.clone(), args(name, "SELECT 1", false)).await;
        let took = t0.elapsed();
        let said = format!("{}\n{}", out.notes.join("\n"), out.data);
        ensure!(
            out.code == query::CANNOT_CONNECT,
            "{name}: exited {}, not {}",
            out.code,
            query::CANNOT_CONNECT
        );
        ensure!(took < FAST, "{name}: a refused port took {took:?} to fail");
        ensure!(
            said.to_lowercase().contains("refused"),
            "{name}: the refusal is not named:\n{said}"
        );
    }

    // the server's own code, so a caller can tell a credential from a route
    for (name, code) in [
        ("pg-badpass", "28P01"),
        ("my-badpass", "28000"),
        ("pg-userpass", "28P01"),
        ("my-userpass", "28000"),
    ] {
        let t0 = Instant::now();
        let out = query::execute(cfg.clone(), args(name, "SELECT 1", false)).await;
        let took = t0.elapsed();
        ensure!(
            out.code == query::CANNOT_CONNECT,
            "{name}: exited {}, not {}",
            out.code,
            query::CANNOT_CONNECT
        );
        ensure!(
            took < FAST,
            "{name}: a wrong password took {took:?} to fail"
        );
        let v: serde_json::Value = serde_json::from_str(&out.data)
            .map_err(|e| anyhow::anyhow!("{name}: stdout is not an error object: {e}"))?;
        ensure!(
            v["error"]["code"] == code,
            "{name}: the code is {}, not {code}: {v}",
            v["error"]["code"]
        );
        let said = format!("{}\n{}", out.notes.join("\n"), out.data);
        ensure!(
            !said.contains("adit_nobody"),
            "{name}: the password reached the output:\n{said}"
        );
    }

    unanswering().await?;
    second_database().await?;
    clickhouse_read_write().await?;

    Ok("refused in under 2s and named · 28P01 / 28000 on a wrong password, kept when the message quotes it · an unanswering host times out connecting · a second database is named in its own error · read-write ClickHouse answers before it opens".into())
}

/// A silent peer must fail at the client deadline and name that timeout.
async fn unanswering() -> Result<()> {
    use adit::db::access::Access;
    use std::time::{Duration, Instant};

    let deadline = Duration::from_secs(2);
    let creds = super::dev_creds();
    let t0 = Instant::now();
    let pg = super::silent_peer(async |addr| {
        Ok(adit::db::postgres::PgDb::connect(
            &format!("postgres://{addr}/adit_dev"),
            creds,
            deadline,
            Access::ReadOnly,
        )
        .await
        .err())
    })
    .await?;
    let my = super::silent_peer(async |addr| {
        Ok(adit::db::mysql::MySqlDb::connect(
            &format!("mysql://{addr}/adit_dev"),
            creds,
            deadline,
            Access::ReadOnly,
        )
        .await
        .err())
    })
    .await?;
    let took = t0.elapsed();
    for (name, e) in [("postgres", pg), ("mysql", my)] {
        let why = e.map_or_default(|e| format!("{e:#}"));
        ensure!(
            why.contains("timed out after 2s connecting to"),
            "{name}: an unanswering host said {why:?}"
        );
    }
    ensure!(
        took < 2 * deadline + Duration::from_secs(1),
        "two 2s deadlines took {took:?}"
    );

    Ok(())
}

/// A database opened with the profile's url and another database on the
/// options — how the tree opens a second Postgres database — is the one
/// its error names. It said `…/adit_dev` while the server said the other.
async fn second_database() -> Result<()> {
    use adit::db::access::Access;
    use std::time::Duration;

    let creds = adit::db::Creds {
        database: "adit_missing",
        ..super::dev_creds()
    };
    let deadline = Duration::from_secs(5);
    let pg = adit::db::postgres::PgDb::connect(
        "postgres://127.0.0.1:15432/adit_dev",
        creds,
        deadline,
        Access::ReadOnly,
    )
    .await
    .err();
    let my = adit::db::mysql::MySqlDb::connect(
        "mysql://127.0.0.1:13306/adit_dev",
        creds,
        deadline,
        Access::ReadOnly,
    )
    .await
    .err();
    for (name, e) in [("postgres", pg), ("mysql", my)] {
        let why = e.map_or_default(|e| format!("{e:#}"));
        ensure!(
            why.contains(":15432/adit_missing") || why.contains(":13306/adit_missing"),
            "{name}: the error does not name the database being opened: {why:?}"
        );
        ensure!(
            !why.contains("/adit_dev"),
            "{name}: the error names the profile's database: {why:?}"
        );
    }
    Ok(())
}

async fn incomplete_cells() -> Result<String> {
    let cap = adit::db::CELL_CAP;
    let marker = adit::db::ELIDED;
    for e in ENGINES {
        let sql = format!(
            "SELECT repeat('x', {cap}) AS exact_size, repeat('x', {}) AS oversized, \
             'literal{marker}' AS marker",
            cap + 1
        );
        let out = query::execute(dev_config(), args(e.profile, &sql, false)).await;
        ensure!(out.code == query::OK, "{}: {:?}", e.profile, out.notes);
        let data: serde_json::Value = serde_json::from_str(&out.data)?;
        ensure!(
            data["truncated"] == false
                && data["truncated_cells"] == serde_json::json!([[0, 1]])
                && data["unreadable_cells"] == serde_json::json!([])
                && data["rows"][0][0].as_str().is_some_and(|s| s.len() == cap)
                && data["rows"][0][1]
                    .as_str()
                    .is_some_and(|s| s.ends_with(marker))
                && data["rows"][0][2] == format!("literal{marker}"),
            "{}: wrong cell metadata or changed control values",
            e.profile
        );
    }

    let out = query::execute(
        dev_config(),
        Args {
            mode: crate::query::Mode::Batch,
            ..args(
                "pg-dev",
                "SELECT NULL::tsvector AS v, to_tsvector('simple', 'alpha') AS v; SELECT 42",
                false,
            )
        },
    )
    .await;
    ensure!(out.code == query::OK, "{:?}", out.notes);
    let data: serde_json::Value = serde_json::from_str(&out.data)?;
    let entries = &data["statements"];
    ensure!(
        entries[0]["rows"] == serde_json::json!([[null, null]])
            && entries[0]["columns"][0]["name"] == "v"
            && entries[0]["columns"][1]["name"] == "v"
            && entries[0]["unreadable_cells"] == serde_json::json!([[0, 1]])
            && entries[1]["unreadable_cells"] == serde_json::json!([]),
        "{data}"
    );
    Ok("cell limits on all three servers and unreadable cells beside SQL NULL in a batch".into())
}

async fn clickhouse_output_format() -> Result<String> {
    let run = |sql, batch| {
        query::execute(
            dev_config(),
            Args {
                mode: if batch {
                    query::Mode::Batch
                } else {
                    query::Mode::Single
                },
                ..args("ch-dev", sql, false)
            },
        )
    };
    let incompatible = "SELECT 'alpha' AS v FORMAT JSONCompactEachRow";
    for sql in [
        incompatible,
        "SELECT 1 FORMAT Null",
        "SELECT 1 foRMAt /* comment */ \"CSV\" SETTINGS max_threads=1",
    ] {
        let out = run(sql, false).await;
        ensure!(out.code == query::QUERY_FAILED, "{sql}: {}", out.data);
        let result: serde_json::Value = serde_json::from_str(&out.data)?;
        ensure!(
            result["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("incompatible with Adit")),
            "{sql}: {result}"
        );
    }

    let sql = format!(
        "{incompatible}; \
         SELECT 'FORMAT CSV' AS format /* FORMAT JSON */; \
         SELECT 'alpha' AS v WHERE 0 FORMAT JSONCompactEachRowWithNamesAndTypes"
    );
    let out = run(&sql, true).await;
    ensure!(out.code == query::QUERY_FAILED, "{}", out.data);
    let result: serde_json::Value = serde_json::from_str(&out.data)?;
    let entries = &result["statements"];
    ensure!(result["failed"] == 1, "{result}");
    ensure!(
        entries[1]["rows"] == serde_json::json!([["FORMAT CSV"]])
            && entries[2]["row_count"] == 0
            && entries[2]["columns"] == serde_json::json!([{"name": "v", "type": "String"}]),
        "{result}"
    );
    let log = "Code: 62. DB::Exception: sample log text";
    let sql = format!(
        "SELECT '{log}' AS entry; \
         SELECT arrayJoin(['{log}', 'ok', '{log}']); \
         SELECT throwIf(number = 5000, 'boom') FROM numbers(10000) SETTINGS max_block_size = 100; \
         SELECT 1 SETTINGS max_threads = 1, http_write_exception_in_output_format = 1; \
         SELECT 2"
    );
    let out = run(&sql, true).await;
    let result: serde_json::Value = serde_json::from_str(&out.data)?;
    let entries = &result["statements"];
    ensure!(
        out.code == query::QUERY_FAILED
            && result["failed"] == 2
            && entries[0]["rows"] == serde_json::json!([[log]])
            && entries[1]["rows"] == serde_json::json!([[log], ["ok"], [log]])
            && entries[2]["error"]["code"] == "395"
            && entries[3]["error"]["message"]
                .as_str()
                .is_some_and(|s| s.contains("managed by Adit"))
            && entries[4]["rows"] == serde_json::json!([["2"]]),
        "unexpected ClickHouse batch response: {result}"
    );
    Ok(
        "rejects incompatible formats, preserves log text and recovers after late exceptions"
            .into(),
    )
}

async fn query_database() -> Result<String> {
    for (profile, sql, database) in [
        ("pg-dev", "SELECT current_database()", "postgres"),
        ("my-dev", "SELECT DATABASE()", "information_schema"),
        ("ch-dev", "SELECT currentDatabase()", "system"),
    ] {
        for (target, expected) in [(None, "adit_dev"), (Some(database), database)] {
            let out = query::execute(
                dev_config(),
                Args {
                    database: target.map(str::to_owned),
                    ..args(profile, sql, false)
                },
            )
            .await;
            ensure!(out.code == query::OK, "{profile}: {}", out.data);
            let data: serde_json::Value = serde_json::from_str(&out.data)?;
            ensure!(data["rows"][0][0] == expected, "{profile}: {data}");
        }

        let out = query::execute(
            dev_config(),
            Args {
                database: Some("missing_cli_database".into()),
                ..args(profile, sql, false)
            },
        )
        .await;
        ensure!(
            out.code == query::CANNOT_CONNECT && out.data.contains("missing_cli_database"),
            "{profile} did not report a connection failure for the selected database: {}",
            out.data
        );
    }

    let mut cfg = dev_config();
    cfg.profiles
        .get_mut("pg-dev")
        .context("missing pg-dev fixture profile")?
        .database = "missing_cli_database".into();
    let out = query::execute(
        cfg,
        Args {
            database: Some("postgres".into()),
            mode: crate::query::Mode::Batch,
            ..args(
                "pg-dev",
                "SELECT current_database(); SHOW transaction_read_only; SELECT current_database()",
                false,
            )
        },
    )
    .await;
    ensure!(out.code == query::OK, "batch: {}", out.data);
    let data: serde_json::Value = serde_json::from_str(&out.data)?;
    for (i, expected) in ["postgres", "on", "postgres"].into_iter().enumerate() {
        ensure!(
            data["statements"][i]["rows"][0][0] == expected,
            "batch: {data}"
        );
    }
    Ok("defaults and explicit targets on all three servers, read-only batch opens its target directly".into())
}

/// A read-write `ClickHouse` connection does no IO of its own until a
/// query: only a read-only one asks the server anything while opening. So a
/// wrong password or a dead port opened fine, "test connection" passed it,
/// and the failure came at the first query instead. Opening has to answer.
async fn clickhouse_read_write() -> Result<()> {
    use adit::db::access::Access;
    use std::time::{Duration, Instant};

    let open = |url: &'static str, password: &'static str| async move {
        let creds = adit::db::Creds {
            password,
            ..super::dev_creds()
        };
        let t0 = Instant::now();
        let got = adit::db::Db::clickhouse(url, creds, Access::ReadWrite).await;
        (got, t0.elapsed())
    };

    let (got, _) = open("http://127.0.0.1:18123", "NotAditsPassword").await;
    let e = got
        .err()
        .ok_or_else(|| anyhow::anyhow!("ch read-write: a wrong password opened a connection"))?;
    let code = adit::db::ServerError::from_error(&e).code;
    ensure!(
        code.as_deref() == Some("516"),
        "ch read-write: a wrong password is code {code:?}, not 516: {e:#}"
    );

    let (got, took) = open("http://127.0.0.1:1", "adit").await;
    let e = got.err().ok_or_else(|| {
        anyhow::anyhow!("ch read-write: a port with nothing listening opened a connection")
    })?;
    ensure!(
        took < Duration::from_secs(2),
        "ch read-write: a refused port took {took:?} to fail"
    );
    ensure!(
        format!("{e:#}").to_lowercase().contains("refused"),
        "ch read-write: the refusal is not named: {e:#}"
    );

    let (got, _) = open("http://127.0.0.1:18123", "adit").await;
    got.map_err(|e| anyhow::anyhow!("ch read-write: the right password did not open: {e:#}"))?;
    Ok(())
}

/// A caller that cannot tell a bad query from a bad tunnel will retry the
/// wrong one.
async fn codes() -> Result<String> {
    let out = query::execute(dev_config(), args("ch-dev", "SELECT nonsense(", false)).await;
    ensure!(
        out.code == query::QUERY_FAILED,
        "a broken statement exited {}",
        out.code
    );

    // and says why, in a form a caller can branch on: the server's code
    // in a JSON error object on stdout, the same words once on stderr
    for (profile, code) in [("pg-dev", "42P01"), ("my-dev", "42S02"), ("ch-dev", "60")] {
        let out = query::execute(
            dev_config(),
            args(profile, "SELECT * FROM adit_no_such_table", false),
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(&out.data)
            .map_err(|e| anyhow::anyhow!("{profile}: stdout is not an error object: {e}"))?;
        ensure!(
            v["error"]["code"] == code,
            "{profile}: error code {} rather than {code}",
            v["error"]["code"]
        );
        let note = out.notes.join("\n");
        ensure!(
            note.starts_with(&format!("[{code}] ")) && !note.contains("at line"),
            "{profile}: stderr is not the server's words: {note:?}"
        );
    }

    // a port nothing is listening on, so this is a connect failure rather
    // than a query one
    let mut cfg = Config::default();
    cfg.profiles.insert(
        "nowhere".into(),
        Profile {
            backend: Backend::Postgres,
            url: "postgres://127.0.0.1:1/adit_dev".into(),
            user: "adit".into(),
            password_command: Some("printf adit".into()),
            ..Profile::default()
        },
    );
    let out = query::execute(cfg, args("nowhere", "SELECT 1", false)).await;
    ensure!(
        out.code == query::CANNOT_CONNECT,
        "a dead port exited {}, not {}",
        out.code,
        query::CANNOT_CONNECT
    );

    // and a profile that is not there is the caller's mistake, not the
    // network's
    let out = query::execute(dev_config(), args("no-such-profile", "SELECT 1", false)).await;
    ensure!(
        out.code == query::USAGE,
        "an unknown profile exited {}",
        out.code
    );

    let _ = (CH_URL, PG_URL, MY_URL);
    Ok(format!(
        "query={} connect={} usage={}",
        query::QUERY_FAILED,
        query::CANNOT_CONNECT,
        query::USAGE
    ))
}

/// A read-only group is the stronger statement: `--allow-writes` against a
/// member is refused by the server, and said on stderr, even when the
/// profile itself asks for read-write. The control is the same profile
/// outside the group, whose write goes through — without it, a check that
/// refused everything would pass.
async fn read_only_group() -> Result<String> {
    let in_group = |grouped: bool| {
        let mut cfg = dev_config();
        if let Some(p) = cfg.profiles.get_mut("pg-dev") {
            p.read_only = Some(false);
            p.group = grouped.then(|| "locked".to_string());
        }
        cfg.groups.insert(
            "locked".into(),
            adit::config::Group {
                read_only: Some(true),
                production: None,
            },
        );
        cfg
    };
    let _ = query::execute(in_group(false), args("pg-dev", CLEAN, true)).await;

    let out = query::execute(in_group(true), args("pg-dev", MAKE_SQL, true)).await;
    ensure!(
        out.code == query::QUERY_FAILED,
        "a write to a read-only group's member exited {}",
        out.code
    );
    let said = out.notes.join("\n");
    ensure!(
        said.contains("read-only group locked") && said.contains("--allow-writes cannot widen it"),
        "the refusal was not explained: {said:?}"
    );
    ensure!(
        said.contains("stays read-only"),
        "the member's own read_only = false was not warned about: {said:?}"
    );

    let out = query::execute(in_group(false), args("pg-dev", MAKE_SQL, true)).await;
    ensure!(
        out.code == query::OK,
        "the control write outside the group exited {}",
        out.code
    );
    let _ = query::execute(in_group(false), args("pg-dev", DROP, true)).await;
    Ok("write refused and explained in a read-only group, accepted outside it".into())
}

/// `-g dev` is the whole boundary for a run: a profile inside it answers,
/// one outside is refused as a usage mistake before anything connects,
/// and a group that does not exist says which ones do.
async fn scope() -> Result<String> {
    let cfg = || {
        let mut c = dev_config();
        if let Some(p) = c.profiles.get_mut("pg-dev") {
            p.group = Some("dev".into());
        }
        c
    };
    let scoped = |profile: &'static str, groups: &[&str]| Args {
        groups: groups.iter().map(|g| (*g).to_string()).collect(),
        ..args(profile, "SELECT 1", false)
    };

    let out = query::execute(cfg(), scoped("pg-dev", &["dev"])).await;
    ensure!(
        out.code == query::OK,
        "a profile inside the scope exited {}",
        out.code
    );

    let out = query::execute(cfg(), scoped("my-dev", &["dev"])).await;
    ensure!(
        out.code == query::USAGE,
        "a profile outside the scope exited {}, not {}",
        out.code,
        query::USAGE
    );
    ensure!(
        out.notes.join(" ").contains("my-dev is not in dev"),
        "the refusal did not say why: {:?}",
        out.notes
    );

    let out = query::execute(cfg(), scoped("pg-dev", &["nope"])).await;
    ensure!(
        out.code == query::USAGE,
        "an unknown group exited {}",
        out.code
    );
    ensure!(
        out.notes.join(" ").contains("the groups are: dev"),
        "an unknown group did not list the real ones: {:?}",
        out.notes
    );
    Ok(
        "inside answers, outside refused before connecting, unknown group lists the real ones"
            .into(),
    )
}

/// `adit describe` says what an index covers when a part is an expression,
/// and under what condition when it is partial. Both used to vanish: an
/// expression part was dropped from `columns` (all of it, on MySQL, which
/// printed `null`), and a partial unique index read as a plain unique one.
/// The table is made with writes allowed and dropped again after.
async fn index_parts() -> Result<String> {
    use crate::catalog_cli::{Args as CArgs, Command, execute};
    // an index's name, its columns, and its WHERE
    type Want = &'static [(&'static str, &'static str, &'static str)];
    let cases: [(&str, Option<&str>, &str, Want); 2] = [
        (
            "pg-dev",
            None,
            "CREATE TABLE adit_idx_probe (id int PRIMARY KEY, name text, at date, tx int); \
             CREATE UNIQUE INDEX probe_after ON adit_idx_probe (tx) WHERE at >= '2025-01-01'; \
             CREATE INDEX probe_mixed ON adit_idx_probe (name, lower(name)) INCLUDE (tx); \
             CREATE UNIQUE INDEX probe_covering ON adit_idx_probe (id) INCLUDE (name, tx)",
            &[
                ("probe_after", "tx", "(at >= '2025-01-01'::date)"),
                ("probe_mixed", "name, lower(name) INCLUDE (tx)", ""),
                ("probe_covering", "id INCLUDE (name, tx)", ""),
            ],
        ),
        (
            "my-dev",
            Some("adit_dev"),
            "CREATE TABLE adit_idx_probe (id int PRIMARY KEY, name varchar(20), at date, tx int); \
             CREATE UNIQUE INDEX probe_after ON adit_idx_probe \
               ((CASE WHEN at >= '2025-01-01' THEN tx END)); \
             CREATE INDEX probe_mixed ON adit_idx_probe (name, (lower(name)))",
            &[
                (
                    "probe_after",
                    "(case when (`at` >= _utf8mb4'2025-01-01') then `tx` end)",
                    "",
                ),
                ("probe_mixed", "name, lower(`name`)", ""),
            ],
        ),
    ];
    for (profile, database, make, want) in cases {
        let mut setup = args(
            profile,
            &format!("DROP TABLE IF EXISTS adit_idx_probe; {make}"),
            true,
        );
        setup.mode = crate::query::Mode::Batch;
        let out = query::execute(dev_config(), setup).await;
        ensure!(
            out.code == query::OK,
            "{profile}: setup failed: {}",
            out.data
        );

        let out = execute(
            dev_config(),
            CArgs {
                command: Command::Describe("adit_idx_probe".into()),
                profile: Some(profile.to_string()),
                groups: Vec::new(),
                database: database.map(str::to_string),
                schema: None,
                format: Format::Json,
            },
        )
        .await;
        let _ = query::execute(dev_config(), args(profile, DROP_IDX, true)).await;
        ensure!(
            out.code == query::OK,
            "{profile}: describe exited {}",
            out.code
        );
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        for (name, columns, predicate) in want {
            let Some(ix) = v["indexes"]
                .as_array()
                .and_then(|i| i.iter().find(|x| x["name"] == *name))
            else {
                anyhow::bail!("{profile}: {name} not among {}", v["indexes"]);
            };
            ensure!(
                ix["columns"] == *columns && ix["where"] == *predicate,
                "{profile}: {name} described as columns {} where {}, not {columns:?} where {predicate:?}",
                ix["columns"],
                ix["where"]
            );
        }
    }
    // a server older than 8.0.13 has no `expression` column, and the
    // fallback for it is keyed on the code this fails with
    let out = query::execute(
        dev_config(),
        args(
            "my-dev",
            "SELECT no_such_column FROM information_schema.statistics",
            false,
        ),
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&out.data)?;
    ensure!(
        v["error"]["code"] == adit::db::mysql::UNKNOWN_COLUMN,
        "an unknown column fails with {}, not the code the index fallback waits for",
        v["error"]["code"]
    );
    Ok("expression parts, INCLUDE and a partial index's WHERE on Postgres and MySQL; the old-MySQL fallback's code is real".into())
}

const DROP_IDX: &str = "DROP TABLE adit_idx_probe";

/// A SELECT that matches nothing still says what it would have returned.
/// It used to answer `columns: []` on Postgres and MySQL, because the
/// columns were read off the first row — so "no rows" looked the same as
/// "a statement with no result set", and CSV lost its header. Duplicate
/// names stay two columns (`ClickHouse` refuses those, so it gets distinct
/// ones), and the batch path, which renders its own entries, is checked
/// beside the single query.
async fn empty() -> Result<String> {
    let cases = [
        (
            "pg-dev",
            "SELECT 1::int AS a, 'x'::text AS a, now() AS at WHERE false",
            ["a", "a", "at"],
        ),
        (
            "my-dev",
            "SELECT CAST(1 AS SIGNED) AS a, 'x' AS a, NOW() AS at FROM DUAL WHERE 1=0",
            ["a", "a", "at"],
        ),
        (
            "ch-dev",
            "SELECT toInt32(1) AS a, 'x' AS b, now() AS at WHERE 0",
            ["a", "b", "at"],
        ),
    ];
    for (profile, sql, names) in cases {
        let out = query::execute(dev_config(), args(profile, sql, false)).await;
        ensure!(
            out.code == query::OK,
            "{profile}: exited {} ({:?})",
            out.code,
            out.notes
        );
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        ensure!(v["row_count"] == 0, "{profile}: expected no rows: {v}");
        let got: Vec<(String, String)> = v["columns"].as_array().map_or_default(|cs| {
            cs.iter()
                .map(|c| {
                    (
                        c["name"].as_str().unwrap_or_default().to_string(),
                        c["type"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        });
        ensure!(
            got.iter().map(|(n, _)| n.as_str()).eq(names),
            "{profile}: an empty result named its columns {got:?}, not {names:?}"
        );
        ensure!(
            got.iter().all(|(_, t)| !t.is_empty()),
            "{profile}: an empty result lost its column types: {got:?}"
        );

        let mut csv = args(profile, sql, false);
        csv.format = Format::Csv;
        let out = query::execute(dev_config(), csv).await;
        ensure!(
            out.data.trim_end() == names.join(","),
            "{profile}: CSV of an empty result was {:?}, not just its header",
            out.data
        );

        let mut batch = args(profile, &format!("{sql}; {sql}"), false);
        batch.mode = crate::query::Mode::Batch;
        let out = query::execute(dev_config(), batch).await;
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        let counts: Vec<usize> = v["statements"].as_array().map_or_default(|ss| {
            ss.iter()
                .map(|s| s["columns"].as_array().map_or(0, Vec::len))
                .collect()
        });
        ensure!(
            counts == [names.len(), names.len()],
            "{profile}: batch entries had {counts:?} columns, not {}",
            names.len()
        );
    }
    Ok("names, types and the CSV header kept with no rows, single and batch, on all three".into())
}

/// SQL NULL, the text `NULL` and an empty string, in one nullable text
/// column, must come out as three different things — they used to be two,
/// with NULL and `"NULL"` identical and `caveats` empty, which is a wrong
/// answer nothing flags. In the same query, a large integer and a decimal
/// stay exact strings: the fix for NULL must not loosen the rule that kept
/// those right.
async fn nulls() -> Result<String> {
    let cases = [
        (
            "pg-dev",
            "SELECT k, v, 9007199254740993::bigint AS big, 123.456000::numeric(12,6) AS money FROM \
             (SELECT 1 AS k, NULL::text AS v UNION ALL SELECT 2, 'NULL' UNION ALL SELECT 3, '') t \
             ORDER BY k",
        ),
        (
            "my-dev",
            "SELECT k, v, CAST(9007199254740993 AS SIGNED) AS big, CAST(123.456 AS DECIMAL(12,6)) AS money FROM \
             (SELECT 1 AS k, CAST(NULL AS CHAR(4)) AS v UNION ALL SELECT 2, 'NULL' UNION ALL SELECT 3, '') t \
             ORDER BY k",
        ),
        (
            "ch-dev",
            "SELECT k, v, toInt64(9007199254740993) AS big, toDecimal64(123.456, 6) AS money FROM \
             (SELECT arrayJoin([(1, CAST(NULL, 'Nullable(String)')), (2, 'NULL'), (3, '')]) AS p, \
              p.1 AS k, p.2 AS v) ORDER BY k",
        ),
    ];
    for (profile, sql) in cases {
        let out = query::execute(dev_config(), args(profile, sql, false)).await;
        ensure!(
            out.code == query::OK,
            "{profile}: exited {} ({:?})",
            out.code,
            out.notes
        );
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        let col = |i: usize| -> Vec<serde_json::Value> {
            v["rows"]
                .as_array()
                .map_or_default(|rows| rows.iter().map(|r| r[i].clone()).collect())
        };
        ensure!(
            col(1) == [serde_json::Value::Null, "NULL".into(), "".into()],
            "{profile}: NULL, 'NULL' and '' came out as {:?}",
            col(1)
        );
        ensure!(
            col(2).iter().all(|c| c == "9007199254740993"),
            "{profile}: the large integer was not kept exact: {:?}",
            col(2)
        );
        ensure!(
            col(3)
                .iter()
                .all(|c| c.as_str().is_some_and(|s| s.starts_with("123.456"))),
            "{profile}: the decimal was not a string: {:?}",
            col(3)
        );
    }
    Ok("NULL, 'NULL' and '' distinct on all three; big integers and decimals exact".into())
}

/// `adit profiles`, `tables` and `describe` against the real servers: the
/// seeded table and view are listed with their kinds, `describe` gives the
/// columns and indexes `s` and `S` show, Postgres `--database` reaches
/// another database, and `profiles` prints nothing that locates or unlocks
/// one.
async fn catalog() -> Result<String> {
    use crate::catalog_cli::{Args as CArgs, Command, execute};
    let cargs = |command: Command, profile: Option<&str>, database: Option<&str>| CArgs {
        command,
        profile: profile.map(str::to_string),
        groups: Vec::new(),
        database: database.map(str::to_string),
        schema: None,
        format: Format::Json,
    };

    let out = execute(dev_config(), cargs(Command::Profiles, None, None)).await;
    ensure!(out.code == query::OK, "profiles exited {}", out.code);
    for leak in ["127.0.0.1", "printf", "adit:adit", "password"] {
        ensure!(!out.data.contains(leak), "profiles printed {leak:?}");
    }

    for (profile, database, index) in [
        ("pg-dev", None, "orders_user_id_idx"),
        ("my-dev", Some("adit_dev"), "orders_user_id_idx"),
        ("ch-dev", Some("adit_dev"), "(sorting key)"),
    ] {
        let out = execute(
            dev_config(),
            cargs(Command::Tables, Some(profile), database),
        )
        .await;
        ensure!(
            out.code == query::OK,
            "{profile}: tables exited {} {:?}",
            out.code,
            out.notes
        );
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        let kind = |n: &str| {
            v["tables"]
                .as_array()
                .and_then(|t| t.iter().find(|r| r["name"] == n))
                .map(|r| r["kind"].clone())
        };
        ensure!(
            kind("orders") == Some("table".into()),
            "{profile}: orders is {:?}",
            kind("orders")
        );
        ensure!(
            kind("recent_orders") == Some("view".into()),
            "{profile}: recent_orders is {:?} (has the seed run?)",
            kind("recent_orders")
        );

        // MySQL's fixture URL already names adit_dev. Put the ClickHouse
        // database in its URL too, so both describe calls exercise the DSN.
        let mut cfg = dev_config();
        if let Some(database) = database {
            let selected = cfg.profiles.get_mut(profile).context("fixture profile")?;
            selected.database.clear();
            if selected.backend == Backend::ClickHouse {
                selected.url = format!("{CH_URL}/{database}");
            }
        }
        let out = execute(
            cfg,
            cargs(Command::Describe("orders".into()), Some(profile), None),
        )
        .await;
        ensure!(
            out.code == query::OK,
            "{profile}: describe exited {} {:?}",
            out.code,
            out.notes
        );
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        ensure!(
            v["qualifier"] == database.unwrap_or("public") && v["columns"][0]["name"] == "id",
            "{profile}: unexpected table metadata {v}"
        );
        ensure!(
            v["indexes"]
                .as_array()
                .is_some_and(|i| i.iter().any(|x| x["name"] == index)),
            "{profile}: {index} not among {}",
            v["indexes"]
        );
    }

    // another Postgres database is another connection, opened like the tree's
    let out = execute(
        dev_config(),
        cargs(Command::Tables, Some("pg-dev"), Some("postgres")),
    )
    .await;
    ensure!(
        out.code == query::OK,
        "pg-dev --database postgres exited {} {:?}",
        out.code,
        out.notes
    );
    let v: serde_json::Value = serde_json::from_str(&out.data)?;
    ensure!(
        v["tables"]
            .as_array()
            .is_some_and(|t| t.iter().all(|r| r["database"] == "postgres")),
        "--database postgres listed another database's tables"
    );
    Ok("profiles leak nothing; tables and describe on all three; pg --database reaches another database".into())
}

async fn catalog_database() -> Result<String> {
    use crate::catalog_cli::{Args as CArgs, Command, execute};
    let counter = std::env::temp_dir().join(format!("catalog-{}", adit::db::new_query_id()));
    let counter_arg = counter.to_string_lossy().replace('\'', "'\\''");
    let absent = "missing_catalog_target";
    for e in ENGINES {
        for (command, database, expected) in [
            (Command::Tables, "adit_dev", query::OK),
            (Command::Describe("orders".into()), "adit_dev", query::OK),
            (
                Command::Describe("missing_catalog_table".into()),
                "adit_dev",
                query::QUERY_FAILED,
            ),
            (Command::Tables, absent, query::CANNOT_CONNECT),
            (
                Command::Describe("orders".into()),
                absent,
                query::CANNOT_CONNECT,
            ),
        ] {
            let mut cfg = dev_config();
            let profile = cfg
                .profiles
                .get_mut(e.profile)
                .context("missing fixture profile")?;
            let pg = profile.backend == Backend::Postgres;
            profile.group = Some("catalog".into());
            if database == "adit_dev" {
                profile.database = "missing_catalog_default".into();
            }
            profile.password_command = Some(format!("echo x >> '{counter_arg}'; printf adit"));
            let out = execute(
                cfg,
                CArgs {
                    command: command.clone(),
                    profile: Some(e.profile.into()),
                    groups: vec!["catalog".into()],
                    database: Some(database.into()),
                    schema: pg.then(|| "public".into()),
                    format: Format::Json,
                },
            )
            .await;
            let calls = std::fs::read_to_string(&counter)?;
            std::fs::remove_file(&counter)?;
            ensure!(
                calls.lines().count() == 1,
                "{}: {command:?} resolved credentials multiple times",
                e.profile
            );
            ensure!(
                out.code == expected,
                "{}: {command:?} --database {database}: {:?}",
                e.profile,
                out.notes
            );
            let data: serde_json::Value = serde_json::from_str(&out.data)?;
            match (command, expected) {
                (_, query::CANNOT_CONNECT) => ensure!(out.data.contains(absent), "{data}"),
                (_, query::QUERY_FAILED) => {
                    ensure!(data["error"]["code"] == "adit:not-found", "{data}");
                }
                (Command::Tables, _) => ensure!(
                    data["tables"]
                        .as_array()
                        .is_some_and(|tables| tables.iter().any(|t| {
                            t["database"] == database
                                && t["name"] == "orders"
                                && (!pg || t["schema"] == "public")
                        })),
                    "{data}"
                ),
                _ => ensure!(
                    data["columns"][0]["name"] == "id"
                        && data["qualifier"] == if pg { "public" } else { database },
                    "{data}"
                ),
            }
        }
    }
    Ok(
        "explicit target opened directly on all three servers with one credential resolution"
            .into(),
    )
}

async fn catalog_cap() -> Result<String> {
    use crate::catalog_cli::{Args as CArgs, Command, execute};
    use adit::db::{Access, Creds, Db, ROW_CAP};
    let admin = Db::postgres(PG_URL, super::dev_creds(), Access::ReadWrite).await?;
    let database = format!("adit_catalog_cap_{}", std::process::id());
    admin.query(&format!("CREATE DATABASE {database}")).await?;
    let checked = async {
        let creds = Creds {
            database: &database,
            ..super::dev_creds()
        };
        let db = Db::postgres(PG_URL, creds, Access::ReadWrite).await?;
        // Bound the number of locks held by any one fixture transaction.
        for start in (1..=ROW_CAP).step_by(1_000) {
            let end = (start + 999).min(ROW_CAP);
            db.query(&format!(
                "DO $$ BEGIN FOR i IN {start}..{end} LOOP \
                 EXECUTE format('CREATE VIEW public.%I AS SELECT 1', 'v_' || i); \
                 END LOOP; END $$"
            ))
            .await?;
        }
        for cut in [false, true] {
            if cut {
                db.query("CREATE VIEW public.z_extra AS SELECT 1").await?;
            }
            let out = execute(
                dev_config(),
                CArgs {
                    command: Command::Tables,
                    profile: Some("pg-dev".into()),
                    groups: Vec::new(),
                    database: Some(database.clone()),
                    schema: Some("public".into()),
                    format: Format::Json,
                },
            )
            .await;
            ensure!(out.code == query::OK, "{:?}", out.notes);
            let data: serde_json::Value = serde_json::from_str(&out.data)?;
            ensure!(
                data["tables"].as_array().map(Vec::len) == Some(ROW_CAP)
                    && data["truncated"] == cut
                    && out.notes.iter().any(|note| note.contains("incomplete")) == cut,
                "PostgreSQL schema expected truncated={cut}, got {} and {:?}",
                data["truncated"],
                out.notes
            );
        }
        postgres_foreign_keys(&db, &database).await?;
        db.close().await;
        anyhow::Ok(())
    }
    .await;
    let cleanup = admin
        .query(&format!("DROP DATABASE {database} WITH (FORCE)"))
        .await;
    admin.close().await;
    checked?;
    cleanup?;
    Ok("PostgreSQL schema lists exactly the cap and flags one more".into())
}

// Reuse the catalog cap's disposable database to exercise a non-default connection.
async fn postgres_foreign_keys(db: &adit::db::Db, database: &str) -> Result<()> {
    use crate::catalog_cli::{self, Command};
    use serde_json::json;

    db.query("CREATE SCHEMA other").await?;
    db.query("CREATE TABLE other.parent (a int UNIQUE, z int UNIQUE, PRIMARY KEY (z, a))")
        .await?;
    db.query(
        r#"CREATE TABLE public."kid's" (id int PRIMARY KEY, b int, c int, d int,
        CONSTRAINT first_fk FOREIGN KEY (b) REFERENCES other.parent(a),
        CONSTRAINT pair_fk FOREIGN KEY (c,b) REFERENCES other.parent(z,a),
        CONSTRAINT second_fk FOREIGN KEY (c) REFERENCES other.parent(z),
        CONSTRAINT self_fk FOREIGN KEY (d) REFERENCES public."kid's"(id))"#,
    )
    .await?;
    let describe = |schema: &str, table: &str| {
        catalog_cli::execute(
            dev_config(),
            catalog_cli::Args {
                command: Command::ForeignKeys(table.into()),
                profile: Some("pg-dev".into()),
                groups: Vec::new(),
                database: Some(database.into()),
                schema: Some(schema.into()),
                format: Format::Json,
            },
        )
    };
    let out = describe("public", "kid's").await;
    ensure!(out.code == query::OK, "{:?}", out.notes);
    let doc: serde_json::Value = serde_json::from_str(&out.data)?;
    let keys = doc["foreign_keys"]
        .as_array()
        .context("missing foreign keys")?;
    ensure!(
        keys.len() == 4
            && keys[0]["columns"][0]["referenced"] == "a"
            && keys[2]["columns"][0]["referenced"] == "z"
            && keys[1]["name"] == "pair_fk"
            && keys[1]["columns"]
                == json!([{"source":"c","referenced":"z"},{"source":"b","referenced":"a"}])
            && keys[1]["source"] == json!({"database":database, "schema":"public","table":"kid's"})
            && keys[1]["referenced"]
                == json!({"database":database, "schema":"other","table":"parent"})
            && keys[3]["source"] == keys[3]["referenced"],
        "unexpected PostgreSQL keys {doc}"
    );
    let out = describe("other", "parent").await;
    ensure!(serde_json::from_str::<serde_json::Value>(&out.data)?["foreign_keys"] == json!([]));
    Ok(())
}

async fn foreign_keys(url: &str) -> Result<String> {
    use adit::db::{Access, Db};
    use serde_json::json;

    let db = Db::mysql(url, super::dev_creds(), Access::ReadWrite).await?;
    let cleanup = "DROP TABLE IF EXISTS adit_fk_child, adit_fk_parent";
    db.query(cleanup).await?;
    let checked = async {
        db.query("CREATE TABLE adit_fk_parent (z INT, a INT, id INT UNIQUE, PRIMARY KEY (z, a))")
            .await?;
        db.query(
            "CREATE TABLE adit_fk_child (buyer INT, seller INT, left_col INT, right_col INT, \
                CONSTRAINT adit_fk_buyer FOREIGN KEY (buyer) REFERENCES adit_fk_parent(id), \
                CONSTRAINT adit_fk_seller FOREIGN KEY (seller) REFERENCES adit_fk_parent(id), \
                CONSTRAINT adit_fk_pair FOREIGN KEY (right_col, left_col) REFERENCES adit_fk_parent(z, a))",
        )
        .await?;
        let mut cfg = Config::default();
        let mut profile = super::profile(Backend::MySql, url);
        profile.group = Some("fixture".into());
        cfg.profiles.insert("local-fk".into(), profile);
        let describe = |table: &str, foreign_keys| {
            let mut args = vec!["adit", "describe", "-g", "fixture", "-p", "local-fk", table];
            if foreign_keys {
                args.push("--foreign-keys");
            }
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let parsed = crate::catalog_cli::parse(&args).unwrap_or_else(|| Err("missing command".into()));
            let cfg = cfg.clone();
            async move {
                let out = crate::catalog_cli::execute(cfg, parsed.map_err(anyhow::Error::msg)?).await;
                ensure!(out.code == query::OK, "catalog query failed: {}", out.data);
                Ok::<serde_json::Value, anyhow::Error>(serde_json::from_str(&out.data)?)
            }
        };
        let child = "adit_dev.adit_fk_child";
        let source = json!({ "database": "adit_dev", "table": "adit_fk_child" });
        let referenced = json!({ "database": "adit_dev", "table": "adit_fk_parent" });
        let key = |name, columns| json!({ "name": name, "source": source, "referenced": referenced, "columns": columns });
        let out = describe(child, true).await?;
        ensure!(out["foreign_keys"] == json!([
            key("adit_fk_buyer", json!([{ "source": "buyer", "referenced": "id" }])),
            key("adit_fk_pair", json!([
                { "source": "right_col", "referenced": "z" },
                { "source": "left_col", "referenced": "a" },
            ])),
            key("adit_fk_seller", json!([{ "source": "seller", "referenced": "id" }])),
        ]), "unexpected foreign keys: {out}");
        let parent = describe("adit_dev.adit_fk_parent", true).await?;
        ensure!(parent["foreign_keys"] == json!([]), "expected no outgoing keys: {parent}");
        let plain = describe(child, false).await?;
        ensure!(
            plain["columns"].is_array() && plain["indexes"].is_array() && plain.get("foreign_keys").is_none(),
            "plain describe changed: {plain}"
        );
        anyhow::Ok(())
    }.await;
    let cleanup = db.query(cleanup).await;
    db.close().await;
    checked?;
    cleanup?;
    Ok("two separate references, one ordered composite key, no outgoing keys, plain describe unchanged".into())
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the optional MariaDB fixture; mise run mariadb-check"]
async fn mariadb_foreign_keys() -> Result<()> {
    foreign_keys("mysql://adit:adit@127.0.0.1:13307/adit_dev?ssl-mode=DISABLED").await?;
    Ok(())
}

/// `--batch` resolves the secret once for many statements — counted, not
/// timed: the password command appends a line to a file each time it runs.
/// The control runs the same statements one call at a time and must count
/// one per call, or the counter proves nothing. A failing statement in the
/// middle is an entry, and the ones after it still run.
/// MySQL stored programs whose bodies hold `;`, split by their bodies and
/// judged by the server: every one is made in one batch, and what each
/// returns comes out right only if its whole body arrived. Split inside a
/// body, a statement of it runs on its own and the batch counts a failure.
async fn bodies() -> Result<String> {
    const PROC: &str = "CREATE PROCEDURE adit_cli_body() outer_: BEGIN \
        DECLARE i INT DEFAULT 0; \
        DECLARE CONTINUE HANDLER FOR SQLEXCEPTION BEGIN SET i = -1; END; \
        inner_: BEGIN SET i = i + 0; END inner_; \
        IF i = 0 THEN SET i = 1; ELSEIF i = 1 THEN SET i = 9; ELSE SET i = 9; END IF; \
        IF (i > 0) THEN SET i = i + 1; END IF; \
        CASE i WHEN 2 THEN SET i = i + 1; ELSE BEGIN END; END CASE; \
        CASE WHEN i THEN IF (i) THEN SET i = i + 1; END IF; END CASE; \
        SET i = CASE WHEN i = 4 THEN i + 1 ELSE 0 END; \
        l: LOOP SET i = i + 1; IF i > 6 THEN LEAVE l; END IF; END LOOP l; \
        WHILE i < 8 DO SET i = i + 1; END WHILE; \
        REPEAT SET i = i + 1; UNTIL i > 9 END REPEAT; \
        SELECT i, REPEAT('x', 2) AS r, IF(i > 1, 'a', 'b') AS f, 1 AS end; \
        END outer_";
    let drops = [
        "DROP PROCEDURE IF EXISTS adit_cli_body",
        "DROP FUNCTION IF EXISTS adit_cli_case",
        "DROP FUNCTION IF EXISTS adit_cli_if",
        "DROP EVENT IF EXISTS adit_cli_body_event",
        "DROP TABLE IF EXISTS adit_cli_body_t",
    ];
    let batch = |sql: String| {
        query::execute(
            dev_config(),
            Args {
                mode: crate::query::Mode::Batch,
                ..args("my-dev", &sql, true)
            },
        )
    };
    let _ = batch(drops.join(";\n")).await;

    let sql = [
        "CREATE TABLE adit_cli_body_t (a int)",
        PROC,
        // a body that is one IF, with no BEGIN
        "CREATE TRIGGER adit_cli_body_ins BEFORE INSERT ON adit_cli_body_t FOR EACH ROW \
         IF NEW.a > 1 THEN SET NEW.a = 1; ELSE SET NEW.a = 0; END IF",
        // as mysqldump writes one
        "/*!50003 CREATE*/ /*!50017 DEFINER=CURRENT_USER*/ /*!50003 TRIGGER adit_cli_body_upd \
         BEFORE UPDATE ON adit_cli_body_t FOR EACH ROW BEGIN SET NEW.a = 9; \
         SET NEW.a = NEW.a + 1; END */",
        "CREATE EVENT adit_cli_body_event ON SCHEDULE AT CURRENT_TIMESTAMP + INTERVAL 1 DAY \
         DO BEGIN SELECT 1; SELECT 2; END",
        "ALTER EVENT adit_cli_body_event DO BEGIN SELECT 3; SELECT 4; END",
        // refused whole until bodies were counted
        "CREATE FUNCTION adit_cli_case() RETURNS int DETERMINISTIC RETURN CASE WHEN 1 THEN 2 END",
        "CREATE FUNCTION adit_cli_if() RETURNS int DETERMINISTIC RETURN IF(1, 2, 3)",
        // and a transaction is still statements of its own
        "BEGIN",
        "INSERT INTO adit_cli_body_t VALUES (5), (0)",
        "COMMIT",
        "CALL adit_cli_body()",
        "SELECT adit_cli_case() + adit_cli_if()",
        "SELECT GROUP_CONCAT(a ORDER BY a) FROM adit_cli_body_t",
        "UPDATE adit_cli_body_t SET a = 1",
        "SELECT GROUP_CONCAT(a ORDER BY a) FROM adit_cli_body_t",
    ];
    let out = batch(sql.join(";\n")).await;
    let _ = batch(drops.join(";\n")).await;
    let v: serde_json::Value = serde_json::from_str(&out.data)?;
    let n = v["statements"].as_array().map_or(0, Vec::len);
    ensure!(
        n == sql.len() && v["failed"] == 0,
        "{n} statements for {} given, {} failed: {}",
        sql.len(),
        v["failed"],
        out.data
    );
    let cell = |i: usize| {
        v["statements"][i]["rows"][0][0]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    ensure!(
        cell(11) == "10",
        "the procedure returned {:?}, not 10",
        cell(11)
    );
    ensure!(
        cell(12) == "4",
        "the two functions returned {:?}, not 2 + 2",
        cell(12)
    );
    ensure!(cell(13) == "0,1", "the insert trigger left {:?}", cell(13));
    ensure!(
        cell(15) == "10,10",
        "the dumped update trigger left {:?}",
        cell(15)
    );

    body_alone(drops[0]).await?;
    Ok(format!(
        "{n} statements: every compound statement, a bare-IF and a dumped trigger, an \
         event and its ALTER, both functions once refused, a transaction"
    ))
}

/// A procedure with `;` in its body, as the one statement of a call.
async fn body_alone(drop: &str) -> Result<()> {
    let proc = "CREATE PROCEDURE adit_cli_body() BEGIN SELECT 1; SELECT 2; END";
    let made = query::execute(dev_config(), args("my-dev", proc, true)).await;
    let dropped = query::execute(dev_config(), args("my-dev", drop, true)).await;
    ensure!(
        made.code == query::OK,
        "a procedure alone exited {}: {}",
        made.code,
        made.data
    );
    ensure!(
        dropped.code == query::OK,
        "could not drop it (exit {})",
        dropped.code
    );
    Ok(())
}

/// `--batch` says one connection, and a transaction written into one
/// holds. It did not: each statement checked a connection out of the pool,
/// and the next usually got the other one, so `BEGIN; INSERT …; ROLLBACK`
/// kept the insert, on Postgres and MySQL alike.
async fn one_connection() -> Result<String> {
    let batch = |profile: &'static str, sql: &str| {
        query::execute(
            dev_config(),
            Args {
                mode: crate::query::Mode::Batch,
                ..args(profile, sql, true)
            },
        )
    };
    let cells = |out: &query::Outcome| -> Result<Vec<String>> {
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        Ok(v["statements"].as_array().map_or_default(|a| {
            a.iter()
                .map(|s| s["rows"][0][0].as_str().unwrap_or_default().to_owned())
                .collect()
        }))
    };
    for (profile, id) in [
        ("pg-dev", "pg_backend_pid()"),
        ("my-dev", "CONNECTION_ID()"),
    ] {
        let ids = cells(&batch(profile, &vec![format!("SELECT {id}"); 4].join("; ")).await)?;
        ensure!(
            ids.len() == 4 && ids.iter().all(|i| !i.is_empty() && *i == ids[0]),
            "{profile}: four statements of one batch ran on connections {ids:?}"
        );

        let _ = batch(profile, "DROP TABLE IF EXISTS adit_cli_tx").await;
        let got = cells(
            &batch(
                profile,
                "CREATE TABLE adit_cli_tx (a int); BEGIN; INSERT INTO adit_cli_tx VALUES (1); \
                 ROLLBACK; SELECT count(*) FROM adit_cli_tx; \
                 BEGIN; INSERT INTO adit_cli_tx VALUES (2)",
            )
            .await,
        )?;
        ensure!(
            got.get(4).map(String::as_str) == Some("0"),
            "{profile}: a ROLLBACK in a batch left {:?} rows",
            got.get(4)
        );
        // the batch ended inside a transaction, and its connection closed
        let left = cells(&batch(profile, "SELECT count(*) FROM adit_cli_tx").await)?;
        let _ = batch(profile, "DROP TABLE adit_cli_tx").await;
        ensure!(
            left.first().map(String::as_str) == Some("0"),
            "{profile}: a transaction left open at the end of a batch kept {left:?} rows"
        );
    }

    // A timeout leaves the connection in a state nobody knows, so what
    // follows is not run; a server's own error leaves it usable
    let db =
        adit::db::Db::postgres(PG_URL, super::dev_creds(), adit::db::Access::ReadWrite).await?;
    let mut s = db
        .session()
        .await?
        .with_deadline(std::time::Duration::from_secs(1));
    let refused = s.query("SELECT * FROM adit_no_such_table").await;
    let after_refusal = s.query("SELECT 1").await;
    let slow = s.query("SELECT pg_sleep(3)").await;
    let after_timeout = s.query("SELECT 1").await;
    drop(s);
    db.close().await;
    ensure!(refused.is_err(), "a missing table was found");
    ensure!(
        after_refusal.is_ok(),
        "the statement after a server's own error did not run: {:?}",
        after_refusal.err()
    );
    ensure!(slow.is_err(), "a 3s statement beat a 1s deadline");
    let code = after_timeout
        .as_ref()
        .err()
        .and_then(|e| adit::db::ServerError::from_error(e).code);
    ensure!(
        code.as_deref() == Some(adit::db::NotRun::CODE),
        "the statement after a timeout gave {code:?}, not {}",
        adit::db::NotRun::CODE
    );
    Ok(
        "pg and mysql: one connection per batch, ROLLBACK holds, an open transaction is \
        rolled back; after a timeout the rest is not run"
            .into(),
    )
}

/// MySQL will not prepare `CREATE` or `DROP` of a stored program, and
/// adit used to send nothing but prepared statements, so on MySQL it could
/// make and remove none of them. Each of the four is made, used and
/// dropped with writes allowed, and refused without — and the statement
/// that sends one as text is shown to be handed one statement only.
async fn routines() -> Result<String> {
    let run = |sql: &str, allow_writes: bool| {
        query::execute(dev_config(), args("my-dev", sql, allow_writes))
    };
    let first = |out: &query::Outcome| -> Result<String> {
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        Ok(v["rows"][0][0].as_str().unwrap_or_default().to_owned())
    };
    let drops = [
        "DROP PROCEDURE IF EXISTS adit_cli_proc",
        "DROP FUNCTION IF EXISTS adit_cli_func",
        "DROP TRIGGER IF EXISTS adit_cli_trig",
        "DROP EVENT IF EXISTS adit_cli_event",
        "DROP TABLE IF EXISTS adit_cli_routine",
    ];
    for d in drops {
        let _ = run(d, true).await;
    }
    let out = run("CREATE TABLE adit_cli_routine (a int)", true).await;
    ensure!(
        out.code == query::OK,
        "could not make the table (exit {})",
        out.code
    );

    let made = [
        (
            "procedure",
            "CREATE PROCEDURE adit_cli_proc() SELECT 'called'",
        ),
        (
            "function",
            "CREATE FUNCTION adit_cli_func() RETURNS int DETERMINISTIC RETURN 7",
        ),
        (
            "trigger",
            "CREATE TRIGGER adit_cli_trig BEFORE INSERT ON adit_cli_routine \
             FOR EACH ROW SET NEW.a = 7",
        ),
        (
            "event",
            "CREATE EVENT adit_cli_event ON SCHEDULE AT CURRENT_TIMESTAMP + INTERVAL 1 DAY DO SELECT 1",
        ),
    ];
    for (what, sql) in made {
        let out = run(sql, false).await;
        ensure!(
            out.code == query::QUERY_FAILED,
            "a read-only CREATE {what} exited {}",
            out.code
        );
        let out = run(sql, true).await;
        ensure!(
            out.code == query::OK,
            "CREATE {what} with writes allowed exited {}: {}",
            out.code,
            out.data
        );
    }

    let called = first(&run("CALL adit_cli_proc()", false).await)?;
    ensure!(called == "called", "the procedure returned {called:?}");
    let got = first(&run("SELECT adit_cli_func()", false).await)?;
    ensure!(got == "7", "the function returned {got:?}");
    let _ = run("INSERT INTO adit_cli_routine VALUES (1)", true).await;
    let got = first(&run("SELECT a FROM adit_cli_routine", false).await)?;
    ensure!(got == "7", "the trigger did not fire: a is {got:?}");

    // MySQL also will not prepare `START TRANSACTION`: as text, it would
    // open a read-write transaction inside the read-only one
    let out = run("START TRANSACTION READ WRITE", false).await;
    ensure!(
        out.code == query::QUERY_FAILED,
        "a read-only START TRANSACTION READ WRITE exited {}",
        out.code
    );

    one_statement_as_text().await?;

    for d in &drops[..4] {
        let out = run(d, false).await;
        ensure!(
            out.code == query::QUERY_FAILED,
            "a read-only `{d}` exited {}",
            out.code
        );
    }
    for d in drops {
        let out = run(d, true).await;
        ensure!(
            out.code == query::OK,
            "`{d}` exited {}: {}",
            out.code,
            out.data
        );
    }
    Ok("procedure, function, trigger, event made, used and dropped · refused read-only".into())
}

/// Two statements are a syntax error to a prepare, never "cannot be
/// prepared", so they are not sent again as text — where the server would
/// run both. Past the CLI's own one-statement rule, straight to the
/// connection, and the table `routines` made must still be there after.
async fn one_statement_as_text() -> Result<()> {
    let db = adit::db::Db::mysql(MY_URL, super::dev_creds(), adit::db::Access::ReadWrite).await?;
    let both = db.query("DROP TABLE adit_cli_routine; SELECT 1").await;
    let left = db
        .query(
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_name = 'adit_cli_routine'",
        )
        .await?;
    db.close().await;
    ensure!(both.is_err(), "two statements in one were run");
    ensure!(
        left.rows
            .first()
            .and_then(|r| r.first())
            .map(String::as_str)
            == Some("1"),
        "two statements in one were sent as text, and the first dropped the table"
    );
    Ok(())
}

async fn batch() -> Result<String> {
    let counter = std::env::temp_dir().join(format!("adit-batch-count-{}", std::process::id()));
    let _ = std::fs::remove_file(&counter);
    let cfg = || {
        let mut c = dev_config();
        c.profiles.insert(
            "pg-counted".into(),
            Profile {
                backend: Backend::Postgres,
                url: "postgres://127.0.0.1:15432/adit_dev".into(),
                user: "adit".into(),
                database: "adit_dev".into(),
                password_command: Some(format!("echo x >> '{}'; printf adit", counter.display())),
                ..Profile::default()
            },
        );
        c
    };
    let runs = || std::fs::read_to_string(&counter).map_or(0, |s| s.lines().count());
    let statements = [
        "SELECT 1",
        "SELECT * FROM adit_no_such_table",
        "SELECT 'a;b'",
    ];

    let out = query::execute(
        cfg(),
        Args {
            mode: crate::query::Mode::Batch,
            ..args("pg-counted", &statements.join(";\n"), false)
        },
    )
    .await;
    ensure!(
        out.code == query::QUERY_FAILED,
        "a batch with a failure exited {}",
        out.code
    );
    ensure!(
        runs() == 1,
        "the password command ran {} times for one batch",
        runs()
    );
    let v: serde_json::Value = serde_json::from_str(&out.data)?;
    ensure!(v["failed"] == 1, "failed is {}", v["failed"]);
    ensure!(
        v["statements"][1]["error"]["code"] == "42P01",
        "the failure: {}",
        v["statements"][1]
    );
    ensure!(
        v["statements"][2]["rows"][0][0] == "a;b",
        "the statement after the failure, with a ; in its string: {}",
        v["statements"][2]
    );

    for s in statements {
        let _ = query::execute(cfg(), args("pg-counted", s, false)).await;
    }
    ensure!(
        runs() == 4,
        "the control counted {} runs, not 1 + 3",
        runs()
    );
    let _ = std::fs::remove_file(&counter);
    Ok("one password run for three statements (control: one per call); a failure does not stop the rest".into())
}

async fn server_timeouts() -> Result<String> {
    use std::time::{Duration, Instant};

    let mut reg = adit::conn::Registry::new(dev_config());
    let expected = adit::db::QUERY_TIMEOUT.as_millis().to_string();
    for (profile, setting, shorter, slow, code, message) in [
        (
            "pg-dev",
            "SELECT setting FROM pg_settings WHERE name = 'statement_timeout'",
            "SET statement_timeout = 250",
            "SELECT pg_sleep(2)",
            "57014",
            "statement timeout",
        ),
        (
            "my-dev",
            "SELECT @@session.max_execution_time",
            "SET SESSION max_execution_time = 250",
            "SELECT 1 FROM types_mixed WHERE SLEEP(2) = 0 LIMIT 1",
            "HY000",
            "maximum statement execution time exceeded",
        ),
    ] {
        let db = reg.acquire(profile).await?;
        let mut sessions = Vec::new();
        for _ in 0..4 {
            sessions.push(db.session().await?);
        }
        for session in &mut sessions {
            let got = session.query(setting).await?;
            ensure!(
                got.rows == [vec![expected.clone()]],
                "{profile}: server timeout is {:?}, expected {expected} ms on every connection",
                got.rows
            );
        }
        let session = &mut sessions[0];
        session.query(shorter).await?;
        let t0 = Instant::now();
        let why = session.query(slow).await.err().ok_or_else(|| {
            anyhow::anyhow!("{profile}: the server let a two-second query finish")
        })?;
        let why = adit::db::ServerError::from_error(&why);
        ensure!(
            why.code.as_deref() == Some(code) && why.message.contains(message),
            "{profile}: no server timeout error: {why:?}"
        );
        ensure!(
            t0.elapsed() < Duration::from_secs(1),
            "{profile}: the user's shorter timeout was not applied promptly"
        );
        session.query("SELECT 1").await?;
        drop(sessions);
        db.close().await;
    }
    Ok("30s on all four connections per engine · a shorter SET wins with a server error · session still usable".into())
}

async fn statement_timeouts() -> Result<String> {
    use std::time::Duration;

    for (profile, sql, default, overridden) in [
        ("pg-dev", "SHOW statement_timeout", "30s", "41s"),
        ("my-dev", "SELECT @@max_execution_time", "30000", "41000"),
        (
            "ch-dev",
            "SELECT getSetting('max_execution_time')",
            "60",
            "41",
        ),
    ] {
        let out = query::execute(dev_config(), args(profile, sql, false)).await;
        ensure!(out.code == query::OK, "{profile}: {}", out.data);
        let data: serde_json::Value = serde_json::from_str(&out.data)?;
        ensure!(data["rows"][0][0] == default, "{profile}: {data}");

        for batch in [false, true] {
            let out = query::execute(
                dev_config(),
                Args {
                    timeout: Duration::from_secs(41),
                    mode: if batch {
                        query::Mode::Batch
                    } else {
                        query::Mode::Single
                    },
                    ..args(profile, sql, false)
                },
            )
            .await;
            ensure!(out.code == query::OK, "{profile}: {}", out.data);
            let data: serde_json::Value = serde_json::from_str(&out.data)?;
            let result = if batch { &data["statements"][0] } else { &data };
            ensure!(result["rows"][0][0] == overridden, "{profile}: {data}");
        }
    }

    let per_statement = query::execute(
        dev_config(),
        Args {
            timeout: Duration::from_secs(1),
            mode: crate::query::Mode::Batch,
            ..args(
                "pg-dev",
                "SELECT pg_sleep(0.6); SELECT pg_sleep(0.6)",
                false,
            )
        },
    )
    .await;
    ensure!(per_statement.code == query::OK, "{}", per_statement.data);
    let timed_out = query::execute(
        dev_config(),
        Args {
            timeout: Duration::from_secs(1),
            ..args("pg-dev", "SELECT pg_sleep(5)", false)
        },
    )
    .await;
    ensure!(
        timed_out.code == query::QUERY_FAILED
            && (timed_out.data.contains("57014") || timed_out.data.contains("timed out")),
        "{}",
        timed_out.data
    );
    Ok(
        "server defaults and 41s overrides on all three engines; 1s applies per batch statement"
            .into(),
    )
}

async fn tui_sessions() -> Result<String> {
    use adit::db::{Access, Db, NotRun, QUERY_TIMEOUT, ServerError};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    for db in [
        Db::postgres(PG_URL, super::dev_creds(), Access::ReadWrite).await?,
        Db::mysql(MY_URL, super::dev_creds(), Access::ReadWrite).await?,
    ] {
        let cancel = CancellationToken::new();
        let run = |sql| db.query_session_cancellable(sql, "tui-check", &cancel, QUERY_TIMEOUT);
        let (id, slow, running) = match &db {
            Db::Postgres(_) => (
                "SELECT pg_backend_pid()",
                "SELECT pg_sleep(5) /* adit-tui-session */",
                "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' \
                 AND query LIKE 'SELECT pg_sleep(5)%adit-tui-session%'",
            ),
            _ => (
                "SELECT CONNECTION_ID()",
                "SELECT SLEEP(5) /* adit-tui-session */",
                "SELECT count(*) FROM information_schema.processlist \
                 WHERE info LIKE 'SELECT SLEEP(5)%adit-tui-session%'",
            ),
        };
        run("DROP TABLE IF EXISTS adit_tui_tx").await?;
        run("CREATE TABLE adit_tui_tx (a int)").await?;
        let first = run(id).await?.rows;
        for _ in 0..3 {
            ensure!(
                run(id).await?.rows == first,
                "TUI statements changed connection"
            );
        }
        run("BEGIN").await?;
        run("INSERT INTO adit_tui_tx VALUES (1)").await?;
        ensure!(
            db.query("SELECT count(*) FROM adit_tui_tx").await?.rows[0][0] == "0",
            "the catalog connection saw an uncommitted TUI write"
        );
        ensure!(
            run("SELECT count(*) FROM adit_tui_tx").await?.rows[0][0] == "1",
            "the TUI did not see its own uncommitted write"
        );
        ensure!(
            run("SELECT * FROM adit_no_such_table").await.is_err(),
            "the error probe succeeded"
        );
        run("ROLLBACK").await?;
        ensure!(
            run("SELECT count(*) FROM adit_tui_tx").await?.rows[0][0] == "0",
            "ROLLBACK kept the write"
        );
        run("BEGIN").await?;
        run("INSERT INTO adit_tui_tx VALUES (2)").await?;
        run("COMMIT").await?;
        ensure!(
            db.query("SELECT count(*) FROM adit_tui_tx").await?.rows[0][0] == "1",
            "COMMIT lost the write"
        );

        // A timeout loses the session; a follow-up cannot escape the transaction.
        run("BEGIN").await?;
        run("INSERT INTO adit_tui_tx VALUES (3)").await?;
        ensure!(
            db.query_session_cancellable(slow, "tui-timeout", &cancel, Duration::from_millis(100))
                .await
                .is_err(),
            "the slow statement beat its deadline"
        );
        let after = run("INSERT INTO adit_tui_tx VALUES (4)")
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("the lost session ran a follow-up"))?;
        ensure!(
            ServerError::from_error(&after).code.as_deref() == Some(NotRun::CODE),
            "the lost session ran a follow-up: {after:#}"
        );
        ensure!(
            db.query("SELECT count(*) FROM adit_tui_tx").await?.rows[0][0] == "1",
            "a lost session kept uncommitted work"
        );
        ensure!(
            db.query(running).await?.rows[0][0] == "0",
            "the timed out statement is still running"
        );
        db.close().await;
        let reopened = match &db {
            Db::Postgres(_) => Db::postgres(PG_URL, super::dev_creds(), Access::ReadWrite).await?,
            _ => Db::mysql(MY_URL, super::dev_creds(), Access::ReadWrite).await?,
        };
        tui_session_cancel(&reopened, slow, running).await?;
        reopened.close().await;
    }

    tui_mysql_close().await?;
    let db = Db::postgres(PG_URL, super::dev_creds(), Access::ReadWrite).await?;
    db.query("DROP TABLE adit_tui_tx").await?;
    db.close().await;
    Ok("pg and mysql: shared connection, ROLLBACK after an error, COMMIT, catalog isolation, timeout/cancel lose session, close releases transaction and locks".into())
}

async fn tui_session_cancel(db: &adit::db::Db, slow: &str, running: &str) -> Result<()> {
    use adit::db::{NotRun, QUERY_TIMEOUT, ServerError};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let cancel = CancellationToken::new();
    for sql in ["BEGIN", "INSERT INTO adit_tui_tx VALUES (6)"] {
        db.query_session_cancellable(sql, "tui-check", &cancel, QUERY_TIMEOUT)
            .await?;
    }
    let pending = db.query_session_cancellable(slow, "tui-cancel", &cancel, QUERY_TIMEOUT);
    tokio::pin!(pending);
    let seen = async {
        loop {
            if db.query(running).await?.rows[0][0] == "1" {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        r = &mut pending => anyhow::bail!("the cancel probe finished before it was observed: {:?}", r?),
        r = tokio::time::timeout(Duration::from_secs(3), seen) => r??,
    }
    cancel.cancel();
    let r = tokio::time::timeout(Duration::from_secs(3), pending).await??;
    ensure!(
        r.cancelled && r.cancel_error.is_none(),
        "cancel was not confirmed: {r:?}"
    );
    let after = db
        .query_session_cancellable(
            "COMMIT",
            "tui-after-cancel",
            &CancellationToken::new(),
            QUERY_TIMEOUT,
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a cancelled session ran COMMIT"))?;
    ensure!(
        ServerError::from_error(&after).code.as_deref() == Some(NotRun::CODE),
        "cancel did not lose the session"
    );
    ensure!(
        db.session_status() == Some("session lost · reconnect"),
        "the lost session is not visible"
    );
    ensure!(
        db.query(running).await?.rows[0][0] == "0",
        "cancel left the server running"
    );
    ensure!(
        db.query("SELECT count(*) FROM adit_tui_tx").await?.rows[0][0] == "1",
        "cancel kept uncommitted work"
    );
    Ok(())
}

/// Explicitly closing a session must release its transactions and table locks.
async fn tui_mysql_close() -> Result<()> {
    use adit::db::{Access, Db, QUERY_TIMEOUT};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let db = Db::mysql(MY_URL, super::dev_creds(), Access::ReadWrite).await?;
    let cancel = CancellationToken::new();
    for sql in [
        "LOCK TABLES adit_tui_tx WRITE",
        "UNLOCK TABLES",
        "BEGIN",
        "INSERT INTO adit_tui_tx VALUES (5)",
    ] {
        db.query_session_cancellable(sql, "tui-close", &cancel, QUERY_TIMEOUT)
            .await?;
    }
    tokio::time::timeout(Duration::from_secs(2), db.close()).await?;
    let db = Db::mysql(MY_URL, super::dev_creds(), Access::ReadWrite).await?;
    ensure!(
        db.query("SELECT count(*) FROM adit_tui_tx").await?.rows[0][0] == "1",
        "reconnect kept the open transaction"
    );
    db.query_session_cancellable(
        "LOCK TABLES adit_tui_tx WRITE",
        "tui-lock",
        &cancel,
        QUERY_TIMEOUT,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(2), db.close()).await?;
    let db = Db::mysql(MY_URL, super::dev_creds(), Access::ReadWrite).await?;
    db.query("DROP TABLE adit_tui_tx").await?;
    db.close().await;
    Ok(())
}

#[cfg(test)]
mod timeout_tests {
    #[tokio::test]
    async fn silent_connections_hit_the_client_deadlines() {
        tokio::time::timeout(std::time::Duration::from_secs(6), super::unanswering())
            .await
            .expect("connect probes exceeded the outer guard")
            .unwrap();
    }
}

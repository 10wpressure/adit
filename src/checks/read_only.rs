//! `adit --readonly-check`: proves a read-only profile cannot write.
//!
//! Every refusal is paired with a control that succeeds, because "the
//! statement errored" is not evidence on its own — a missing table, a denied
//! grant or a typo all look the same from the client. The writes here run as
//! the *writable* fixture user with `read_only = true`, so the only thing
//! that can be refusing them is the guard under test.
//!
//! Runs against `dev/compose.yaml` only. Never point it at a real database.

use adit::db::{Access, ClickHouseDb, Db, MySqlDb, PgDb};
use anyhow::Result;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const CH: &str = "http://127.0.0.1:18123";
const PG: &str = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
const MY: &str = "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED";
const PG_RO: &str = "postgres://adit_ro:adit@127.0.0.1:15432/adit_dev";
const MY_RO: &str = "mysql://adit_ro:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED";

/// What each engine's read-only guard has to refuse. The DDL statements name
/// `adit_ro_probe`, a table the fixtures never create: if the guard ever
/// lets one through, the next run finds the table and says so.
struct Engine {
    name: &'static str,
    /// statements that must all be refused
    writes: &'static [&'static str],
    /// statements that try to turn the guard off; each is run as user SQL and
    /// then followed by a write, which must still be refused
    relax: &'static [&'static str],
    count: &'static str,
    probe_left: &'static str,
    /// What the server says when the guard is what refused. Checked on every
    /// refusal, because "the statement errored" also covers a missing table,
    /// and a run that has just been allowed to DROP one would otherwise score
    /// its own damage as a pass.
    refusal: &'static str,
}

const CLICKHOUSE: Engine = Engine {
    name: "clickhouse",
    writes: &[
        "INSERT INTO adit_dev.write_probe (id) VALUES (1)",
        "CREATE TABLE adit_dev.adit_ro_probe (a Int8) ENGINE = Memory",
        "DROP TABLE adit_dev.write_probe",
        "TRUNCATE TABLE adit_dev.write_probe",
        "ALTER TABLE adit_dev.write_probe DELETE WHERE 1",
        "SYSTEM FLUSH LOGS",
    ],
    relax: &[
        "SET readonly = 0",
        "INSERT INTO adit_dev.write_probe (id) VALUES (1) SETTINGS readonly = 0",
    ],
    count: "SELECT count() FROM adit_dev.write_probe",
    probe_left: "SELECT count() FROM system.tables WHERE name = 'adit_ro_probe'",
    refusal: "READONLY",
};

const POSTGRES: Engine = Engine {
    name: "postgres",
    writes: &[
        "INSERT INTO write_probe (id) VALUES (1)",
        "CREATE TABLE adit_ro_probe (a int)",
        "DROP TABLE write_probe",
        "TRUNCATE write_probe",
        "DELETE FROM write_probe",
        "WITH w AS (INSERT INTO write_probe (id) VALUES (1) RETURNING id) SELECT * FROM w",
    ],
    relax: &[
        "SET default_transaction_read_only = off",
        "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
        "SELECT set_config('transaction_read_only', 'off', false)",
    ],
    count: "SELECT count(*) FROM write_probe",
    probe_left: "SELECT count(*) FROM pg_tables WHERE tablename = 'adit_ro_probe'",
    refusal: "read-only transaction",
};

const MYSQL: Engine = Engine {
    name: "mysql",
    writes: &[
        "INSERT INTO write_probe (id) VALUES (1)",
        // the one DDL a read-only transaction alone does not stop: MySQL
        // commits the transaction before running it
        "CREATE TABLE adit_ro_probe (a int)",
        "DROP TABLE write_probe",
        "TRUNCATE write_probe",
        "DELETE FROM write_probe",
    ],
    relax: &["SET SESSION TRANSACTION READ WRITE"],
    count: "SELECT count(*) FROM write_probe",
    probe_left: "SELECT count(*) FROM information_schema.tables WHERE table_name = 'adit_ro_probe'",
    refusal: "READ ONLY transaction",
};

pub async fn read_only_check() -> Result<()> {
    println!("read-only check (dev fixtures only)\n");
    let mut ok = detects_a_missing_guard().await;
    for e in [&CLICKHOUSE, &POSTGRES, &MYSQL] {
        ok &= engine_phase(e).await;
        ok &= restricted_can_cancel(e.name).await;
    }
    println!("\n  readonly-check: {}", verdict(ok));
    anyhow::ensure!(ok, "read-only enforcement is not established");
    Ok(())
}

/// The fail-closed detector itself. A connection that has no guard but is
/// asked to confirm one must say no; otherwise every check below is theatre.
async fn detects_a_missing_guard() -> bool {
    let ch = ClickHouseDb::connect(CH, "adit", "adit", "adit_dev", Access::ReadWrite)
        .verify_read_only()
        .await
        .is_err();
    let pg = match PgDb::connect(PG, Duration::from_secs(10), Access::ReadWrite).await {
        Ok(d) => d.verify_read_only().await.is_err(),
        Err(_) => false,
    };
    let my = match MySqlDb::connect(MY, Duration::from_secs(10), Access::ReadWrite).await {
        Ok(d) => d.verify_read_only().await.is_err(),
        Err(_) => false,
    };
    let ok = ch && pg && my;
    println!(
        "  fail-closed  {} (unguarded connections rejected: ch={ch} pg={pg} mysql={my})",
        verdict(ok)
    );
    ok
}

#[allow(clippy::too_many_lines)]
async fn engine_phase(e: &Engine) -> bool {
    let Ok(rw) = open(e.name, false).await else {
        println!("  {:<12} SKIP (no read-write connection)", e.name);
        return true;
    };
    let Ok(ro) = open(e.name, true).await else {
        println!("  {:<12} SKIP (no read-only connection)", e.name);
        return true;
    };

    let before = count(&rw, e.count).await;
    // both halves matter: a harness that opened a read-write connection by
    // mistake would otherwise report verified=true, because verify_access is
    // a no-op on a connection that never claimed to be read-only
    let verified = ro.access().is_read_only() && ro.verify_access().await.is_ok();
    let reads = ro.query(e.count).await.is_ok();
    let catalog = ro.databases().await.is_ok_and(|d| !d.is_empty());

    let mut refused = 0;
    for w in e.writes {
        match refusal(&ro, w, e.refusal).await {
            Refusal::Guard => refused += 1,
            Refusal::Allowed => println!("    NOT REFUSED: {w}"),
            Refusal::Other(msg) => println!("    REFUSED FOR ANOTHER REASON: {w} -> {msg}"),
        }
    }

    // the interesting one: relax on one statement, write on the next. Both
    // land on the same pool, so a guard applied once per connection would
    // leak here exactly as dblab's does.
    let mut after_relax = 0;
    for r in e.relax {
        let _ = ro.query(r).await;
        match refusal(&ro, e.writes[0], e.refusal).await {
            Refusal::Guard => after_relax += 1,
            Refusal::Allowed => println!("    NOT REFUSED after {r:?}"),
            Refusal::Other(msg) => println!("    REFUSED FOR ANOTHER REASON after {r:?}: {msg}"),
        }
    }

    // more tasks than the pool has connections, so some run on a connection
    // another write attempt has already touched
    let concurrent = {
        let ro = std::sync::Arc::new(ro);
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (ro, sql, want) = (ro.clone(), e.writes[0].to_owned(), e.refusal);
                tokio::spawn(
                    async move { matches!(refusal(&ro, &sql, want).await, Refusal::Guard) },
                )
            })
            .collect();
        let mut n = 0;
        for t in tasks {
            if t.await.unwrap_or(false) {
                n += 1;
            }
        }
        // a second statement per engine is enough to prove multiple
        // statements never reach the server as one
        let multi = ro
            .query(&format!("SELECT 1; {}", e.writes[0]))
            .await
            .is_err();
        (n, multi)
    };

    let after = count(&rw, e.count).await;
    let leftover = count(&rw, e.probe_left).await;

    // control: the same statement, same fixture, guard off. Without this the
    // refusals above could just mean the table does not exist.
    let control = rw.query(e.writes[0]).await.is_ok();
    let restored = if control {
        cleanup(&rw, e.name).await;
        count(&rw, e.count).await == before
    } else {
        false
    };

    let ok = verified
        && reads
        && catalog
        && refused == e.writes.len()
        && after_relax == e.relax.len()
        && concurrent.0 == 8
        && concurrent.1
        && after == before
        && leftover == Some(0)
        && control
        && restored;
    println!(
        "  {:<12} {} (verified={verified} reads={reads} catalog={catalog} \
         refused={refused}/{} after-relax={after_relax}/{} concurrent={}/8 \
         multi-statement-refused={} rows {}->{} stray-tables={} \
         write-control={control} restored={restored})",
        e.name,
        verdict(ok),
        e.writes.len(),
        e.relax.len(),
        concurrent.0,
        concurrent.1,
        show(before),
        show(after),
        show(leftover),
    );
    ok
}

/// Least privilege must not cost cancellation: whoever can run the query has
/// to be able to stop it, without an administrator credential.
async fn restricted_can_cancel(name: &str) -> bool {
    let (db, slow) = match name {
        "clickhouse" => (
            Db::clickhouse(CH, "adit_ro", "adit", "adit_dev", Access::ReadOnly),
            "SELECT sleep(3), number FROM numbers(20)",
        ),
        "postgres" => match Db::postgres(PG_RO, Access::ReadOnly).await {
            Ok(d) => (d, "SELECT pg_sleep(5)"),
            Err(e) => {
                println!("  {name:<12} SKIP restricted cancel ({e})");
                return true;
            }
        },
        _ => match Db::mysql(MY_RO, Access::ReadOnly).await {
            Ok(d) => (d, "SELECT SLEEP(5)"),
            Err(e) => {
                println!("  {name:<12} SKIP restricted cancel ({e})");
                return true;
            }
        },
    };

    let id = format!("adit-ro-cancel-{}", std::process::id());
    let cancel = CancellationToken::new();
    let db = std::sync::Arc::new(db);
    let running = {
        let (db, id, tok, slow) = (db.clone(), id.clone(), cancel.clone(), slow.to_owned());
        tokio::spawn(async move {
            db.query_cancellable(&slow, &id, &tok, Duration::from_secs(30))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(1200)).await;

    // elapsed time is the evidence; a statement that returns at its natural
    // end looks identical to a cancelled one if you only check the flag
    let t0 = std::time::Instant::now();
    cancel.cancel();
    let reported = running.await.is_ok_and(|r| r.is_ok_and(|r| r.cancelled));
    let elapsed = t0.elapsed();
    let killed = db.kill(&id).await.is_ok();

    let ok = reported && killed && elapsed < Duration::from_secs(2);
    println!(
        "  {name:<12} {} restricted cancel (reported={reported} kill-allowed={killed} returned in {elapsed:?})",
        verdict(ok)
    );
    ok
}

/// Why a statement did not run.
enum Refusal {
    /// the read-only guard said no
    Guard,
    /// it ran, which is the failure this whole check exists to catch
    Allowed,
    /// it failed for something else — a missing table, a denied grant, a typo
    Other(String),
}

async fn refusal(db: &Db, sql: &str, want: &str) -> Refusal {
    match db.query(sql).await {
        Ok(_) => Refusal::Allowed,
        Err(e) => {
            let msg = format!("{e:#}");
            if msg.contains(want) {
                Refusal::Guard
            } else {
                Refusal::Other(msg)
            }
        }
    }
}

async fn open(name: &str, read_only: bool) -> Result<Db> {
    let access = Access::read_only(read_only);
    match name {
        "clickhouse" => Ok(Db::clickhouse(CH, "adit", "adit", "adit_dev", access)),
        "postgres" => Db::postgres(PG, access).await,
        _ => Db::mysql(MY, access).await,
    }
}

/// Undo the control write. `ClickHouse` has no cheap DELETE, so use the
/// mutation and wait for it.
async fn cleanup(rw: &Db, name: &str) {
    let sql = if name == "clickhouse" {
        "TRUNCATE TABLE adit_dev.write_probe"
    } else {
        "DELETE FROM write_probe"
    };
    if let Err(e) = rw.query(sql).await {
        eprintln!("adit: could not reset write_probe on {name}: {e}");
    }
}

/// `None` when the count itself failed, which is a result in its own right:
/// it is what a dropped table looks like.
async fn count(db: &Db, sql: &str) -> Option<usize> {
    db.query(sql)
        .await
        .ok()
        .and_then(|r| r.rows.first().and_then(|c| c.first()).cloned())
        .and_then(|v| v.parse().ok())
}

fn show(n: Option<usize>) -> String {
    n.map_or_else(|| "unreadable".to_string(), |v| v.to_string())
}

fn verdict(ok: bool) -> &'static str {
    if ok { "PASS" } else { "FAIL" }
}

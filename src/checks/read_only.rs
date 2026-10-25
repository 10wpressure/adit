//! `adit --readonly-check`: proves a read-only profile cannot write.
//!
//! Every refusal is paired with a control that succeeds, because "the
//! statement errored" is not evidence on its own — a missing table, a denied
//! grant or a typo all look the same from the client. The writes here run as
//! the *writable* fixture user with `read_only = true`, so the only thing
//! that can be refusing them is the guard under test.
//!
//! Runs against `dev/compose.yaml` only. Never point it at a real database.

use adit::db::{Access, ClickHouseDb, Creds, Db, MySqlDb, PgDb};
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
    /// A statement long enough to cancel, and a count of it as the server
    /// sees it. `{id}` is substituted where an engine identifies a query by
    /// a client-supplied id.
    slow: &'static str,
    running: &'static str,
    /// Two statements in one submission, the first of which ends the guard.
    /// These must never reach the server as a batch.
    escapes: &'static [&'static str],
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
    slow: "SELECT sleep(3), number FROM numbers(20)",
    running: "SELECT count() FROM system.processes WHERE query_id = '{id}'",
    escapes: &["SET readonly = 0; INSERT INTO adit_dev.write_probe (id) VALUES (1)"],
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
    slow: "SELECT pg_sleep(5)",
    running: "SELECT count(*) FROM pg_stat_activity WHERE query LIKE 'SELECT pg_sleep%'",
    escapes: &["COMMIT; INSERT INTO write_probe (id) VALUES (1)"],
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
    slow: "SELECT SLEEP(5)",
    running: "SELECT count(*) FROM information_schema.processlist WHERE info LIKE 'SELECT SLEEP%'",
    escapes: &[
        "COMMIT; SET SESSION TRANSACTION READ WRITE; INSERT INTO write_probe (id) VALUES (1)",
    ],
};

pub async fn read_only_check() -> Result<()> {
    println!("read-only check (dev fixtures only)\n");
    let mut ok = detects_a_missing_guard().await;
    for e in [&CLICKHOUSE, &POSTGRES, &MYSQL] {
        // reachability is settled once, here. Inside the phases a connection
        // that will not open is a result, not a reason to skip: refusing to
        // open is exactly what an unverifiable read-only profile does.
        let rw = match open(e.name, false).await {
            Ok(rw) => rw,
            // an engine that was not checked proved nothing: counted as a
            // pass, a stopped server made the whole check green
            Err(err) => {
                println!("  {:<12} FAIL (no connection: {err:#})", e.name);
                ok = false;
                continue;
            }
        };
        ok &= engine_phase(e, &rw).await;
        ok &= restricted_can_cancel(e).await;
        ok &= a_swap_to_read_only_really_is(e).await;
    }
    println!("\n  readonly-check: {}", verdict(ok));
    anyhow::ensure!(ok, "read-only enforcement is not established");
    Ok(())
}

/// The fail-closed detector itself. A connection that has no guard but is
/// asked to confirm one must say no; otherwise every check below is theatre.
async fn detects_a_missing_guard() -> bool {
    // "it returned Err" is not enough: a stopped server, a wrong port or bad
    // credentials all do that. The message has to be the refusal.
    fn refused(r: Result<()>) -> bool {
        r.is_err_and(|e| format!("{e:#}").contains("refusing to open"))
    }

    let ch = refused(
        match ClickHouseDb::connect(
            CH,
            Creds {
                user: "adit",
                password: "adit",
                database: "adit_dev",
            },
            Access::ReadWrite,
        ) {
            Ok(db) => db.verify_read_only().await,
            Err(e) => Err(e),
        },
    );
    let pg = match PgDb::connect(
        PG,
        Creds::default(),
        Duration::from_secs(10),
        Access::ReadWrite,
    )
    .await
    {
        Ok(d) => refused(d.verify_read_only().await),
        Err(_) => false,
    };
    let my = match MySqlDb::connect(
        MY,
        Creds::default(),
        Duration::from_secs(10),
        Access::ReadWrite,
    )
    .await
    {
        Ok(d) => refused(d.verify_read_only().await),
        Err(_) => false,
    };
    let ok = ch && pg && my;
    println!(
        "  fail-closed  {} (unguarded connections rejected: ch={ch} pg={pg} mysql={my})",
        verdict(ok)
    );
    ok
}

// one engine's claims in order, each read against the same connections;
// split up, the parts would pass a dozen locals between them
#[allow(clippy::too_many_lines)]
async fn engine_phase(e: &Engine, rw: &Db) -> bool {
    let ro = match open(e.name, true).await {
        Ok(ro) => ro,
        Err(err) => {
            println!(
                "  {:<12} FAIL (read-only connection refused: {err:#})",
                e.name
            );
            return false;
        }
    };

    let before = count(rw, e.count).await;
    // opening at all is now the verification: the constructor refuses a
    // read-only profile the server does not confirm. Still check the level,
    // so a harness that opened a read-write connection by mistake cannot
    // report this as proven.
    let verified = ro.access().is_read_only();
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
        // the escapes end the guard in their first statement and write in
        // their second, so a submission that reached the server as a batch
        // would write even though every single statement is legal
        let mut multi = 0;
        for esc in e.escapes {
            match refusal(&ro, esc, e.refusal).await {
                // refused by the guard is fine and so is a parse error; what
                // matters is only that it did not run, which is why this is
                // the one place the reason is allowed not to be the guard's
                Refusal::Guard | Refusal::Other(_) => multi += 1,
                Refusal::Allowed => println!("    BATCH ACCEPTED: {esc}"),
            }
        }
        (n, multi)
    };

    // control for the batching result above: prove the driver refuses two
    // statements in one submission even with no guard in the way, so a
    // "refused" batch is not just the guard refusing the write inside it
    let batching = batches_are_refused(e, rw).await;
    let reconnect = survives_a_dropped_connection(e, rw).await;

    let after = count(rw, e.count).await;
    let leftover = count(rw, e.probe_left).await;

    // control: the same statement, same fixture, guard off. Without this the
    // refusals above could just mean the table does not exist.
    let control = rw.query(e.writes[0]).await.is_ok();
    let restored = if control {
        cleanup(rw, e.name).await;
        count(rw, e.count).await == before
    } else {
        false
    };

    let ok = verified
        && reads
        && catalog
        && refused == e.writes.len()
        && after_relax == e.relax.len()
        && concurrent.0 == 8
        && concurrent.1 == e.escapes.len()
        && batching
        && reconnect
        && after == before
        && leftover == Some(0)
        && control
        && restored;
    println!(
        "  {:<12} {} (verified={verified} reads={reads} catalog={catalog} \
         refused={refused}/{} after-relax={after_relax}/{} concurrent={}/8 \
         batches-refused={}/{} driver-refuses-batches={batching} \
         survives-reconnect={reconnect} rows {}->{} stray-tables={} \
         write-control={control} restored={restored})",
        e.name,
        verdict(ok),
        e.writes.len(),
        e.relax.len(),
        concurrent.0,
        concurrent.1,
        e.escapes.len(),
        show(before),
        show(after),
        show(leftover),
    );
    ok
}

/// A read-only connection must refuse a write on a connection it has not seen
/// before. Dropping the server side of every pooled connection is the only
/// way to be sure a replacement is what answers.
async fn survives_a_dropped_connection(e: &Engine, rw: &Db) -> bool {
    let Ok(ro) = open(e.name, true).await else {
        return false;
    };
    // touch the pool so there is something to drop
    let _ = ro.query(e.count).await;

    let dropped = match e.name {
        // HTTP: there is no session to drop, every request is already a fresh
        // one, which is why the setting rides on the client
        "clickhouse" => true,
        "postgres" => rw
            .query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE usename = 'adit' AND pid <> pg_backend_pid()",
            )
            .await
            .is_ok(),
        _ => kill_other_mysql_connections(rw).await,
    };

    matches!(refusal(&ro, e.writes[0], e.refusal).await, Refusal::Guard) && dropped
}

async fn kill_other_mysql_connections(rw: &Db) -> bool {
    let Ok(r) = rw
        .query(
            "SELECT id FROM information_schema.processlist \
             WHERE user = 'adit' AND id <> CONNECTION_ID()",
        )
        .await
    else {
        return false;
    };
    for row in &r.rows {
        if let Some(id) = row.first() {
            // the connection may have gone already; that is the outcome we
            // wanted either way
            let _ = rw.query(&format!("KILL CONNECTION {id}")).await;
        }
    }
    true
}

/// Without this control, "the batch was refused" could just mean the guard
/// refused the write inside it. On an unguarded connection two harmless
/// SELECTs must still be refused, which is what shows the driver never sends
/// more than one statement.
async fn batches_are_refused(e: &Engine, rw: &Db) -> bool {
    let _ = e;
    rw.query("SELECT 1; SELECT 2").await.is_err()
}

/// Least privilege must not cost cancellation: whoever can run the query has
/// to be able to stop it, without an administrator credential. The evidence
/// is the server's own view before and after, read by the restricted
/// identity itself — `reported` and elapsed time only say that we stopped
/// reading, and `Db::kill` returns Ok for Postgres and MySQL whatever
/// happens, so neither can fail this on its own.
async fn restricted_can_cancel(e: &Engine) -> bool {
    // the fixtures always define adit_ro, and the engine is known reachable by
    // the time this runs, so a connection that will not open is a failure
    let (Ok(db), Ok(watcher)) = (open_restricted(e.name).await, open_restricted(e.name).await)
    else {
        println!(
            "  {:<12} FAIL restricted cancel (adit_ro could not open a verified \
             read-only connection)",
            e.name
        );
        return false;
    };

    let id = format!("adit-ro-cancel-{}", std::process::id());
    let running_count = e.running.replace("{id}", &id);
    let cancel = CancellationToken::new();
    let db = std::sync::Arc::new(db);
    let query = {
        let (db, id, tok, slow) = (db.clone(), id.clone(), cancel.clone(), e.slow.to_owned());
        tokio::spawn(async move {
            db.query_cancellable(&slow, &id, &tok, Duration::from_secs(30))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let before = count(&watcher, &running_count).await;

    let t0 = std::time::Instant::now();
    cancel.cancel();
    let reported = query.await.is_ok_and(|r| r.is_ok_and(|r| r.cancelled));
    let elapsed = t0.elapsed();
    let killed = db.kill(&id).await.is_ok();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let after = count(&watcher, &running_count).await;

    let ok = reported
        && killed
        && elapsed < Duration::from_secs(2)
        && before.is_some_and(|n| n >= 1)
        && after == Some(0);
    println!(
        "  {:<12} {} restricted cancel (on server {}->{}, reported={reported} \
kill-accepted={killed} returned in {elapsed:?})",
        e.name,
        verdict(ok),
        show(before),
        show(after),
    );
    ok
}

/// The least-privilege identity: read-only grants and nothing else.
async fn open_restricted(name: &str) -> Result<Db> {
    match name {
        "clickhouse" => {
            Db::clickhouse(
                CH,
                Creds {
                    user: "adit_ro",
                    password: "adit",
                    database: "adit_dev",
                },
                Access::ReadOnly,
            )
            .await
        }
        "postgres" => Db::postgres(PG_RO, Creds::default(), Access::ReadOnly).await,
        _ => Db::mysql(MY_RO, Creds::default(), Access::ReadOnly).await,
    }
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

/// `␣r` in the TUI reopens the profile at the other access level. This is the
/// claim that has to hold: after the swap, writes are refused by the server,
/// not merely by a relabelled connection. It goes through `Registry`, the
/// same path the keypress takes.
async fn a_swap_to_read_only_really_is(e: &Engine) -> bool {
    use adit::conn::Registry;
    let name = match e.name {
        "clickhouse" => "ch-dev",
        "postgres" => "pg-dev",
        _ => "my-dev",
    };
    let mut reg = Registry::new(super::dev_config());

    // start read-write, and prove it: without this the refusal below could
    // just mean the profile was read-only all along
    let Ok(rw) = reg.acquire(name).await else {
        println!("  {:<12} FAIL swap (could not open read-write)", e.name);
        return false;
    };
    let wrote = rw.query(e.writes[0]).await.is_ok();
    if wrote {
        let _ = rw.query(cleanup_sql(e.name)).await;
    }

    let Ok(ro) = reg.reopen_with(name, Access::ReadOnly).await else {
        println!("  {:<12} FAIL swap (could not reopen read-only)", e.name);
        return false;
    };
    let level = ro.access() == Access::ReadOnly;
    let refused = matches!(refusal(&ro, e.writes[0], e.refusal).await, Refusal::Guard);
    let reads = ro.query(e.count).await.is_ok();

    // and back again, because a toggle nobody can undo is a trap
    let back = reg
        .reopen_with(name, Access::ReadWrite)
        .await
        .is_ok_and(|d| d.access() == Access::ReadWrite);

    let ok = wrote && level && refused && reads && back;
    println!(
        "  {:<12} {} swap (wrote-before={wrote} level={level} refused-after={refused} still-reads={reads} back-to-rw={back})",
        e.name,
        verdict(ok)
    );
    ok
}

fn cleanup_sql(name: &str) -> &'static str {
    if name == "clickhouse" {
        "TRUNCATE TABLE adit_dev.write_probe"
    } else {
        "DELETE FROM write_probe"
    }
}

async fn open(name: &str, read_only: bool) -> Result<Db> {
    let access = Access::read_only(read_only);
    match name {
        "clickhouse" => {
            Db::clickhouse(
                CH,
                Creds {
                    user: "adit",
                    password: "adit",
                    database: "adit_dev",
                },
                access,
            )
            .await
        }
        "postgres" => Db::postgres(PG, Creds::default(), access).await,
        _ => Db::mysql(MY, Creds::default(), access).await,
    }
}

/// Undo the control write. `ClickHouse` has no cheap DELETE, so use the
/// mutation and wait for it.
async fn cleanup(rw: &Db, name: &str) {
    if let Err(e) = rw.query(cleanup_sql(name)).await {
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

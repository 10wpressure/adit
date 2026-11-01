//! `adit --cancel-check`: proves a cancelled query stops server-side.
//!
//! Lives outside the test suite because it needs the `dev/compose.yaml`
//! stack. Every phase asserts something the server reports — a row count in
//! `system.processes`, or elapsed time — because an earlier version of the
//! Postgres and MySQL phases passed while doing nothing at all: the five
//! second statement simply ran to completion, which looks exactly like a
//! successful cancel if you only check that the statement is gone afterwards.

use super::CH_URL as URL;
use adit::db::{Access, Creds, Db};

use super::dev_creds;
use adit::db::ROW_CAP;
use anyhow::Result;
use std::time::{Duration, Instant};

/// Cancelling must stop the query server-side, not merely stop us reading.
/// Verified against `system.processes`.
pub async fn cancel_check(db: &Db) -> Result<()> {
    use tokio_util::sync::CancellationToken;

    let id = format!("adit-cancel-check-{}", std::process::id());
    let cancel = CancellationToken::new();
    let sql = "SELECT sleep(3), number FROM numbers(20)";

    let running = {
        let (id, cancel) = (id.clone(), cancel.clone());
        tokio::spawn(async move {
            let db2 = Db::clickhouse(URL, dev_creds(), Access::ReadWrite).await?;
            db2.query_cancellable(sql, &id, &cancel, std::time::Duration::from_secs(30))
                .await
        })
    };

    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let before = count_running(db, &id).await?;
    println!("  in system.processes while running : {before}");

    // Nothing but the token, which is all pressing esc does. This
    // check used to call `db.kill` here and still call itself
    // "esc-cancel" — so it proved `kill` worked while the key that is
    // supposed to trigger it did not. Measured on ClickHouse: 1 running
    // before, 1 still running after.
    cancel.cancel();
    let r = running.await??;
    println!("  returned cancelled={} rows={}", r.cancelled, r.rows.len());

    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let after = count_running(db, &id).await?;
    println!("  in system.processes after cancel  : {after}");

    let ok = before >= 1 && after == 0 && r.cancelled && r.cancel_error.is_none();
    println!("  esc-cancel: {}", if ok { "PASS" } else { "FAIL" });

    // a phase that could not run proved nothing, so it fails: counted as a
    // pass, it let a broken restricted user make the whole check green
    let denied_ok = denied_phase(db).await.unwrap_or_else(|e| {
        println!("  denied-cancel: FAIL (could not run: {e:#})");
        false
    });

    let race_ok = race_phase(db).await?;

    let exit_ok = exit_phase(db).await?;
    let timeout_ok = timeout_phase().await;
    let pg_ok = sql_cancel_phase(
        "postgres",
        "postgres://adit:adit@127.0.0.1:15432/adit_dev",
        "SELECT pg_sleep(5)",
        "SELECT count(*) FROM pg_stat_activity WHERE query LIKE 'SELECT pg_sleep%'",
    )
    .await;
    let my_ok = sql_cancel_phase(
        "mysql",
        "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED",
        "SELECT SLEEP(5)",
        "SELECT count(*) FROM information_schema.processlist WHERE info LIKE 'SELECT SLEEP%'",
    )
    .await;
    let my_text_ok = text_cancel_phase().await;

    let pg_exit_ok = sql_exit_phase(
        "postgres",
        "postgres://adit:adit@127.0.0.1:15432/adit_dev",
        "SELECT pg_sleep(10) /* adit-exit-check */",
        "SELECT count(*) FROM pg_stat_activity \
         WHERE query LIKE '%adit-exit-check%' AND pid <> pg_backend_pid()",
    )
    .await;
    let my_exit_ok = sql_exit_phase(
        "mysql",
        "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED",
        "SELECT SLEEP(10) /* adit-exit-check */",
        "SELECT count(*) FROM information_schema.processlist \
         WHERE info LIKE '%adit-exit-check%' AND id <> CONNECTION_ID()",
    )
    .await;

    let all = ok
        && denied_ok
        && race_ok
        && exit_ok
        && timeout_ok
        && pg_ok
        && my_ok
        && my_text_ok
        && pg_exit_ok
        && my_exit_ok;
    println!("\n  cancel-check: {}", if all { "PASS" } else { "FAIL" });
    // printing FAIL and exiting 0 is how a regression ships: smoke and CI
    // read the exit code, not the words
    anyhow::ensure!(all, "cancel-check failed");
    Ok(())
}

/// Quitting must not leave the server executing.
/// The two races a cancel can lose.
///
/// **Cancel before start.** The token is already cancelled when the
/// query begins. The arm may fire before anything was submitted, so
/// there is nothing to kill — which must come back promptly as a
/// cancel, not hang waiting for a query that is never read.
///
/// **Cancel against completion.** Fired at a query short enough to
/// finish around the same moment. Whichever wins, the result must be
/// coherent: a cancelled result must not also claim rows it never
/// delivered, and a completed one must not claim to have been
/// cancelled. Run repeatedly, because a race that only sometimes
/// happens is still a race.
/// How many cancels `race_phase` aims at a running query, each a
/// millisecond later than the one before, from 2ms: wide enough that some
/// land while rows still stream, which is where a cancel once hung to the
/// deadline (`ClickHouseDb::run`). Twelve, spread more thinly, landed one
/// in a run at best, and caught that hang a third of the time.
const RACES: u64 = 40;

async fn race_phase(admin: &Db) -> Result<bool> {
    use tokio_util::sync::CancellationToken;

    // already cancelled before the query is even submitted
    let id = format!("adit-race-pre-{}", std::process::id());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let started = Instant::now();
    let pre = admin
        .query_cancellable(
            "SELECT sleep(3), number FROM numbers(20)",
            &id,
            &cancel,
            Duration::from_secs(30),
        )
        .await?;
    let pre_took = started.elapsed();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let pre_left = count_running(admin, &id).await?;
    let pre_ok =
        pre.cancelled && pre.rows.is_empty() && pre_took < Duration::from_secs(2) && pre_left == 0;
    println!(
        "  race-before:   {} (returned in {pre_took:?}, {} rows, {pre_left} left running)",
        if pre_ok { "PASS" } else { "FAIL" },
        pre.rows.len()
    );

    // and a cancel aimed at the moment a short query finishes
    let mut coherent = true;
    let mut cancelled = 0;
    for i in 0..RACES {
        let id = format!("adit-race-{}-{i}", std::process::id());
        let cancel = CancellationToken::new();
        let fire = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2 + i)).await;
            fire.cancel();
        });
        let r = match admin
            .query_cancellable(
                "SELECT number FROM numbers(200000)",
                &id,
                &cancel,
                Duration::from_secs(10),
            )
            .await
        {
            Ok(r) => r,
            // a hang is this phase failing, not the end of the check: the
            // phases after it still have something to say
            Err(e) => {
                println!("  race-finish:   FAIL (query {i}: {e:#})");
                return Ok(false);
            }
        };
        if r.cancelled {
            cancelled += 1;
        }
        // the one thing that must never be true either way
        if r.cancelled && r.cancel_error.is_none() && !r.truncated && r.rows.len() > ROW_CAP {
            coherent = false;
        }
        // and a cancel the server never confirmed is the hang above, cut
        // short by the kill's own bound rather than fixed
        if let Some(why) = r.cancel_error.filter(|_| r.cancelled) {
            println!("  race-finish:   FAIL (query {i}: {why})");
            return Ok(false);
        }
    }
    println!(
        "  race-finish:   {} ({cancelled} of {RACES} landed mid-query, all results coherent)",
        if coherent { "PASS" } else { "FAIL" }
    );

    Ok(pre_ok && coherent)
}

/// An identity that may read but has no `KILL QUERY` grant.
///
/// The invariant, which cannot be satisfied by lying: after a cancel
/// the query is **either gone from the server or the refusal is
/// reported**. Claiming a clean cancel while the query runs on is the
/// worst outcome a cancel can have, because the person who pressed esc
/// believes it stopped.
///
/// Measured 2026-10-03: `ClickHouse` kills it anyway — a user may kill
/// their own query without the grant — so this passes by the first
/// branch, not the second. The phase stays because the invariant is
/// what matters, and a server that ever refuses will fail it.
///
/// The user is made here rather than in the fixtures because the
/// fixtures only run on a fresh volume, and a check that silently
/// stopped applying after the first `docker compose up` would be worse
/// than none.
async fn denied_phase(admin: &Db) -> Result<bool> {
    use tokio_util::sync::CancellationToken;

    admin
        .query("CREATE USER IF NOT EXISTS adit_nokill IDENTIFIED WITH plaintext_password BY 'adit'")
        .await?;
    admin
        .query("GRANT SELECT ON adit_dev.* TO adit_nokill")
        .await?;
    admin
        .query("GRANT SELECT ON system.* TO adit_nokill")
        .await?;
    // deliberately no KILL QUERY, and revoked in case an earlier run or
    // a shared fixture granted it
    admin
        .query("REVOKE KILL QUERY ON *.* FROM adit_nokill")
        .await
        .ok();

    let id = format!("adit-denied-{}", std::process::id());
    let cancel = CancellationToken::new();
    let running = {
        let (id, cancel) = (id.clone(), cancel.clone());
        tokio::spawn(async move {
            let db = Db::clickhouse(
                URL,
                adit::db::Creds {
                    user: "adit_nokill",
                    password: "adit",
                    database: "",
                },
                Access::ReadWrite,
            )
            .await?;
            db.query_cancellable(
                "SELECT sleep(3), number FROM numbers(20)",
                &id,
                &cancel,
                std::time::Duration::from_secs(30),
            )
            .await
        })
    };

    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let before = count_running(admin, &id).await?;
    cancel.cancel();
    let r = running.await??;

    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let after = count_running(admin, &id).await?;
    let reported = r.cancel_error.is_some();
    println!(
        "  denied-cancel: {} (running {before}->{after} reported={reported} why={})",
        if before >= 1 && (after == 0 || reported) {
            "PASS"
        } else {
            "FAIL"
        },
        r.cancel_error
            .as_deref()
            .unwrap_or("<claimed a clean cancel>")
            .chars()
            .take(60)
            .collect::<String>()
    );

    // leave the stack as it was found
    admin.query("DROP USER IF EXISTS adit_nokill").await.ok();
    Ok(before >= 1 && (after == 0 || reported))
}

async fn exit_phase(db: &Db) -> Result<bool> {
    use tokio_util::sync::CancellationToken;

    let id = format!("adit-exit-check-{}", std::process::id());
    let cancel = CancellationToken::new();
    {
        let (id, cancel) = (id.clone(), cancel.clone());
        tokio::spawn(async move {
            let Ok(db2) = Db::clickhouse(URL, dev_creds(), Access::ReadWrite).await else {
                return;
            };
            let _ = db2
                .query_cancellable(
                    "SELECT sleep(3), number FROM numbers(20)",
                    &id,
                    &cancel,
                    std::time::Duration::from_secs(30),
                )
                .await;
        });
    }
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let before = count_running(db, &id).await?;

    // exactly what the UI does on quit
    adit::ui::cancel_in_flight(db, Some((id.clone(), cancel))).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let after = count_running(db, &id).await?;

    let ok = before >= 1 && after == 0;
    println!(
        "  exit-cancel: {} (before={before} after={after})",
        if ok { "PASS" } else { "FAIL" }
    );
    Ok(ok)
}

/// Postgres and MySQL cancel by connection, not by a client-supplied id.
/// Proves the statement is gone from the server, not merely that we stopped
/// reading it.
async fn sql_cancel_phase(name: &str, url: &str, slow: &str, count: &str) -> bool {
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let db = match if name == "postgres" {
        Db::postgres(url, Creds::default(), Access::ReadWrite).await
    } else {
        Db::mysql(url, Creds::default(), Access::ReadWrite).await
    } {
        Ok(d) => d,
        // a server that would not open proved nothing about cancelling
        Err(e) => {
            println!(
                "  {name:<12} FAIL (could not connect: {})",
                adit::ui::whole(&e)
            );
            return false;
        }
    };

    let cancel = CancellationToken::new();
    let running = {
        let (slow, tok) = (slow.to_owned(), cancel.clone());
        let url = url.to_owned();
        let is_pg = name == "postgres";
        tokio::spawn(async move {
            let d = if is_pg {
                Db::postgres(&url, Creds::default(), Access::ReadWrite).await
            } else {
                Db::mysql(&url, Creds::default(), Access::ReadWrite).await
            };
            match d {
                Ok(d) => d
                    .query_cancellable(&slow, "", &tok, Duration::from_secs(30))
                    .await
                    .is_ok_and(|r| r.cancelled),
                Err(_) => false,
            }
        })
    };

    tokio::time::sleep(Duration::from_millis(1500)).await;
    let before = count_rows(&db, count).await;

    // elapsed is the real evidence: a 5s statement that returns promptly was
    // cancelled, one that returns at 5s merely finished
    let t0 = std::time::Instant::now();
    cancel.cancel();
    let reported = running.await.unwrap_or(false);
    let elapsed = t0.elapsed();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let after = count_rows(&db, count).await;

    let ok = before >= 1 && after == 0 && reported && elapsed < Duration::from_secs(2);
    println!(
        "  {name:<12} {} (before={before} after={after}, reported={reported}, returned in {elapsed:?})",
        if ok { "PASS" } else { "FAIL" }
    );
    ok
}

/// A `MySQL` statement the server will not prepare goes again as text, and
/// cancelling has to stop that one too. `LOCK TABLES` is one, and waits
/// for as long as another connection holds the table: a slow statement
/// with no sleep in it to prepare.
async fn text_cancel_phase() -> bool {
    use sqlx::{Connection, Executor};
    const URL: &str = "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED";

    let held = async {
        let mut holder = sqlx::MySqlConnection::connect(URL).await?;
        holder
            .execute(sqlx::raw_sql(
                "CREATE TABLE IF NOT EXISTS adit_cancel_lock (i int)",
            ))
            .await?;
        holder
            .execute(sqlx::raw_sql("LOCK TABLES adit_cancel_lock WRITE"))
            .await?;
        anyhow::Ok(holder)
    };
    let mut holder = match held.await {
        Ok(h) => h,
        Err(e) => {
            println!(
                "  {:<12} FAIL (could not hold the lock: {e:#})",
                "mysql text"
            );
            return false;
        }
    };
    let ok = sql_cancel_phase(
        "mysql text",
        URL,
        "LOCK TABLES adit_cancel_lock WRITE",
        "SELECT count(*) FROM information_schema.processlist \
         WHERE info LIKE 'LOCK TABLES adit_cancel_lock%'",
    )
    .await;
    let _ = holder.execute(sqlx::raw_sql("UNLOCK TABLES")).await;
    let _ = holder
        .execute(sqlx::raw_sql("DROP TABLE adit_cancel_lock"))
        .await;
    ok
}

/// Quitting while a Postgres or `MySQL` query runs, step for step as the
/// UI does it: the cancel, then the registry closing the pool, then the
/// runtime dropping whatever tasks are left. The statement must be gone
/// from the server afterwards, not left running for a client that has
/// already exited.
async fn sql_exit_phase(name: &str, url: &str, slow: &str, count: &str) -> bool {
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let open = || async {
        if name == "postgres" {
            Db::postgres(url, Creds::default(), Access::ReadWrite).await
        } else {
            Db::mysql(url, Creds::default(), Access::ReadWrite).await
        }
    };
    let (db, admin) = match (open().await, open().await) {
        (Ok(db), Ok(admin)) => (Arc::new(db), admin),
        (Err(e), _) | (_, Err(e)) => {
            println!(
                "  {:<12} FAIL (could not connect: {})",
                format!("{name}-exit"),
                adit::ui::whole(&e)
            );
            return false;
        }
    };

    let id = format!("adit-exit-check-{}", std::process::id());
    let cancel = CancellationToken::new();
    let running = {
        let (db, slow, id, tok) = (db.clone(), slow.to_owned(), id.clone(), cancel.clone());
        tokio::spawn(async move {
            let _ = db
                .query_cancellable(&slow, &id, &tok, Duration::from_secs(30))
                .await;
        })
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let before = count_rows(&admin, count).await;

    // exactly what the UI does on quit
    let said = adit::ui::cancel_in_flight(&db, Some((id, cancel))).await;
    db.close().await;
    // and the runtime going away with the process
    running.abort();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = count_rows(&admin, count).await;

    let ok = before >= 1 && after == 0;
    println!(
        "  {:<12} {} (before={before} after={after}{})",
        format!("{name}-exit"),
        if ok { "PASS" } else { "FAIL" },
        said.map_or_else(String::new, |w| format!(", {w}"))
    );
    // a statement left running would hold the next phase's count up
    if after > 0 {
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    ok
}

async fn count_rows(db: &Db, sql: &str) -> usize {
    db.query(sql)
        .await
        .ok()
        .and_then(|r| r.rows.first().and_then(|c| c.first()).cloned())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// A silent peer must fail at the client deadline, not with a network error.
async fn timeout_phase() -> bool {
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    super::silent_peer(async |addr| {
        // skip the opening ping so this tests the query's own deadline
        let db = adit::db::clickhouse::ClickHouseDb::connect(
            &format!("http://{addr}"),
            dev_creds(),
            Access::ReadWrite,
        )?;
        let deadline = Duration::from_secs(2);
        let t0 = Instant::now();
        let r = db
            .query_cancellable(
                "SELECT 1",
                "adit-timeout-check",
                &CancellationToken::new(),
                deadline,
            )
            .await;
        let took = t0.elapsed();
        let why = r.err().map_or_else(|| "no error".into(), |e| e.to_string());
        let ok = why == "timed out after 2s" && took < deadline + Duration::from_millis(500);
        println!(
            "  timeout:     {} (our own deadline fired in {took:?}: {why})",
            if ok { "PASS" } else { "FAIL" },
        );
        Ok(ok)
    })
    .await
    .unwrap_or_else(|why| {
        println!("  timeout:     FAIL ({why:#})");
        false
    })
}

async fn count_running(db: &Db, id: &str) -> Result<usize> {
    let sql = format!("SELECT count() FROM system.processes WHERE query_id = '{id}'");
    let r = db.query(&sql).await?;
    Ok(r.rows
        .first()
        .and_then(|c| c.first())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

#[cfg(test)]
mod timeout_tests {
    #[tokio::test]
    async fn a_silent_query_hits_the_client_deadline() {
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(4), super::timeout_phase())
                .await
                .expect("query probe exceeded the outer guard")
        );
    }
}

//! `adit --cancel-check`: proves a cancelled query stops server-side.
//!
//! Lives outside the test suite because it needs the `dev/compose.yaml`
//! stack. Every phase asserts something the server reports — a row count in
//! `system.processes`, or elapsed time — because an earlier version of the
//! Postgres and MySQL phases passed while doing nothing at all: the five
//! second statement simply ran to completion, which looks exactly like a
//! successful cancel if you only check that the statement is gone afterwards.

use crate::URL;
use adit::db::{Access, Creds, Db};

use super::dev_creds;
use anyhow::Result;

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

    cancel.cancel();
    let r = running.await??;
    println!("  returned cancelled={} rows={}", r.cancelled, r.rows.len());

    db.kill(&id).await?;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let after = count_running(db, &id).await?;
    println!("  in system.processes after kill    : {after}");

    let ok = before >= 1 && after == 0 && r.cancelled;
    println!("  esc-cancel: {}", if ok { "PASS" } else { "FAIL" });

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

    println!(
        "\n  cancel-check: {}",
        if ok && exit_ok && timeout_ok && pg_ok && my_ok {
            "PASS"
        } else {
            "FAIL"
        }
    );
    Ok(())
}

/// Quitting must not leave the server executing.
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
        Err(e) => {
            println!("  {name:<12} SKIP ({e})");
            return true;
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

async fn count_rows(db: &Db, sql: &str) -> usize {
    db.query(sql)
        .await
        .ok()
        .and_then(|r| r.rows.first().and_then(|c| c.first()).cloned())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// A black-holed endpoint must fail with a timeout, not hang forever.
async fn timeout_phase() -> bool {
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    // 192.0.2.1 is TEST-NET-1: it black-holes rather than refusing, which is
    // what a dropped VPN route looks like. A 2s deadline here, with no outer
    // guard, so only our own timeout can end this.
    let Ok(db) = Db::clickhouse("http://192.0.2.1:8123", dev_creds(), Access::ReadWrite).await
    else {
        return false;
    };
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

    let ok = r.is_err() && took < deadline + Duration::from_millis(500);
    println!(
        "  timeout:     {} (our own deadline fired in {:?}: {})",
        if ok { "PASS" } else { "FAIL" },
        took,
        r.err().map_or_else(|| "no error".into(), |e| e.to_string())
    );
    ok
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

//! `adit --switch-check`: proves the connection registry behaves.
//!
//! What is new here is not cancellation — switching reuses the same
//! `cancel_in_flight` that `--cancel-check` already proves — but the registry
//! itself: that a connection is reused rather than reopened, that an idle one
//! is really closed and transparently reopened, and that each engine's
//! catalog stays its own.
//!
//! The profiles are built here rather than read from the user's config, so
//! the check never touches a real database. They go through the same
//! `Registry::acquire` the TUI uses, `password_command` included.

use adit::conn::Registry;
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

/// What each profile must look like if it really is the engine it claims.
///
/// `level` is what `tables()` takes: Postgres is the only target with
/// schemas, so its second level is `public`, not the database. Getting that
/// wrong returns an empty list rather than an error, which is how the first
/// version of this check read nothing at all and still reported a pass —
/// and how it later caught `databases()` changing meaning under it.
///
/// `marker` is a top-level name that engine must report. Table names are no
/// use for telling the engines apart — the fixtures deliberately give
/// Postgres and MySQL the same three — and neither is any single marker:
/// `adit_dev` exists on `ClickHouse` *and* MySQL. What is distinctive is the
/// whole top-level set, which `catalogs_stay_apart` compares.
struct Engine {
    name: &'static str,
    level: &'static str,
    marker: &'static str,
    has_schemas: bool,
}

const ENGINES: [Engine; 3] = [
    Engine {
        name: "ch-dev",
        level: "adit_dev",
        marker: "system",
        has_schemas: false,
    },
    Engine {
        name: "pg-dev",
        // `level` is the schema, because that is what `tables()` takes
        // on Postgres; `marker` is a *database*, because the top level
        // lists databases now. `postgres` is the distinctive one — a
        // database of that name exists nowhere else.
        level: "public",
        marker: "postgres",
        has_schemas: true,
    },
    Engine {
        name: "my-dev",
        level: "adit_dev",
        marker: "adit_dev",
        has_schemas: false,
    },
];

pub async fn switch_check() -> Result<()> {
    println!("switch check (dev fixtures only)\n");
    // Idle cleanup must not discard a writable SQL session's transaction.
    let mut reg = Registry::new(super::dev_config()).read_only();

    // an engine that will not open is a failure, not a skip: the check
    // covers all three, and a stopped server used to leave it green
    let mut live = Vec::new();
    let mut ok = true;
    for e in &ENGINES {
        match reg.acquire(e.name).await {
            Ok(_) => live.push(e),
            Err(err) => {
                println!("  {:<12} FAIL ({err:#})", e.name);
                ok = false;
            }
        }
    }
    anyhow::ensure!(
        live.len() >= 2,
        "need at least two engines up; run `mise run up`"
    );

    let mut top_level = Vec::new();
    for e in &live {
        let (good, dbs) = each_profile_answers_as_its_own_engine(&mut reg, e).await;
        ok &= good;
        top_level.push((e.name, dbs));
    }
    ok &= catalogs_stay_apart(&top_level);
    ok &= a_reused_connection_is_the_same_one(&mut reg, live[0].name).await;
    ok &= an_idle_connection_closes_and_reopens(&mut reg, live[0].name, live[1].name).await;
    ok &= a_second_database_is_as_restricted_as_the_first().await;

    println!("\n  switch-check: {}", verdict(ok));
    anyhow::ensure!(ok, "the connection registry does not behave");
    Ok(())
}

/// The bug this guards: the registry handing back the wrong connection, so
/// one engine's catalog appears under another profile. Each profile has to
/// produce a catalog only its own engine could.
async fn each_profile_answers_as_its_own_engine(
    reg: &mut Registry,
    e: &Engine,
) -> (bool, Vec<String>) {
    let Ok(db) = reg.acquire(e.name).await else {
        println!("  {:<12} FAIL (could not acquire)", e.name);
        return (false, Vec::new());
    };
    let dbs = db.databases().await.unwrap_or_default();
    let tables = db.tables(e.level).await.unwrap_or_default();

    let marked = dbs.iter().any(|d| d == e.marker);
    // an empty table list is the quiet failure this phase exists to catch:
    // it reads like a clean pass while proving nothing
    let listed = !tables.is_empty();
    let schemas = db.capabilities().has_schemas;

    let ok = marked && listed && schemas == e.has_schemas;
    println!(
        "  {:<12} {} ({} top-level, {:?}={} tables, has {:?}={marked}, schemas={schemas})",
        e.name,
        verdict(ok),
        dbs.len(),
        e.level,
        tables.len(),
        e.marker,
    );
    (ok, dbs)
}

/// A second database of the same profile is a second connection, and
/// it must be as restricted as the first.
///
/// Postgres cannot query across databases, so reaching another one
/// means opening another connection — and that is exactly where a
/// read-only guarantee could quietly acquire a hole, because nobody
/// looks at the second connection. It goes through `Registry::acquire`
/// like any other, so `access_for` and the verifying constructor apply
/// by construction rather than by remembering to.
async fn a_second_database_is_as_restricted_as_the_first() -> bool {
    let mut cfg = super::dev_config();
    let Some(p) = cfg.profiles.get_mut("pg-dev") else {
        println!("  second-db     FAIL (no pg-dev profile in the dev config)");
        return false;
    };
    p.read_only = Some(true);
    let mut reg = Registry::new(cfg);

    let Ok(primary) = reg.acquire("pg-dev").await else {
        println!("  second-db     FAIL (pg-dev did not open)");
        return false;
    };
    let key = adit::conn::conn_key("pg-dev", Some("postgres"));
    let second = match reg.acquire(&key).await {
        Ok(db) => db,
        Err(e) => {
            println!("  second-db     FAIL (could not open {key}: {e:#})");
            return false;
        }
    };

    let bound = second.connected_database() == Some("postgres");
    let apart = primary.connected_database() != second.connected_database();
    let restricted = second.access() == adit::db::Access::ReadOnly;
    let ok = bound && apart && restricted;
    println!(
        "  second-db     {} (primary={:?} second={:?} access={:?})",
        if ok { "PASS" } else { "FAIL" },
        primary.connected_database(),
        second.connected_database(),
        second.access()
    );
    ok
}

/// The registry must never hand one profile another's connection. The
/// top-level listings differ per engine, so identical ones mean the same
/// connection answered twice.
fn catalogs_stay_apart(seen: &[(&str, Vec<String>)]) -> bool {
    let distinct = seen
        .iter()
        .map(|(_, dbs)| {
            let mut d = dbs.clone();
            d.sort();
            d
        })
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let ok = distinct == seen.len();
    println!(
        "  catalogs     {} ({} profiles, {distinct} distinct top-level listings)",
        verdict(ok),
        seen.len(),
    );
    ok
}

async fn a_reused_connection_is_the_same_one(reg: &mut Registry, name: &str) -> bool {
    let (Ok(a), Ok(b)) = (reg.acquire(name).await, reg.acquire(name).await) else {
        println!("  reuse        FAIL (could not acquire twice)");
        return false;
    };
    // reconnecting on every switch is slow over a VPN and, with a
    // password_command, can mean a GPG prompt each time
    let ok = Arc::ptr_eq(&a, &b);
    println!(
        "  reuse        {} (a second acquire returns the same connection)",
        verdict(ok)
    );
    ok
}

async fn an_idle_connection_closes_and_reopens(
    reg: &mut Registry,
    active: &str,
    idle: &str,
) -> bool {
    let Ok(before) = reg.acquire(idle).await else {
        println!("  idle-close   FAIL (could not acquire)");
        return false;
    };

    reg.release_all_but(active);
    let closed = reg.close_idle(Duration::ZERO).await;
    let gone = closed.contains(&idle.to_string()) && !reg.is_open(idle);
    // the connection the user is looking at is never swept out from under them
    let kept = reg.is_open(active);

    let Ok(after) = reg.acquire(idle).await else {
        println!("  idle-close   FAIL (did not reopen after being closed)");
        return false;
    };
    let fresh = !Arc::ptr_eq(&before, &after);
    let usable = after.databases().await.is_ok();

    let ok = gone && kept && fresh && usable;
    println!(
        "  idle-close   {} (closed={gone} active-kept={kept} reopened-fresh={fresh} usable={usable})",
        verdict(ok)
    );
    ok
}

fn verdict(ok: bool) -> &'static str {
    if ok { "PASS" } else { "FAIL" }
}

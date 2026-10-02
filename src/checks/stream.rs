//! `adit --stream-check`: what happens when a query goes wrong *after* it
//! has started answering.
//!
//! The easy failure is the one that arrives before any rows: the server
//! says no and adit says so. The one worth checking is the other shape —
//! rows arrive, look fine, and then the query fails. the execution contract's hardened
//! contract puts it plainly: rows followed by an error remain partial or
//! error, never Done.
//!
//! Measured 2026-10-03, and it was not true. `ClickHouse` writes the
//! exception into the result stream as one more row, so five thousand
//! good rows and a failure read back as a successful result of five
//! thousand and one — with the error sitting in the last row, as data.
//! Someone would have read those rows and believed them.

use super::dev_config;
use adit::conn::Registry;
use anyhow::{Result, ensure};

/// A query per engine that answers for a while and then fails.
///
/// Each one is specific to how that engine fails late, which is the
/// point: there is no portable way to write this, and a check that only
/// covered the engine where it was easy would have missed the engine
/// where it was broken.
struct Engine {
    profile: &'static str,
    /// fails partway through, after rows have been sent
    late: &'static str,
    /// what the error should mention, so a *different* failure cannot
    /// pass this check by also being an error
    says: &'static str,
}

const ENGINES: [Engine; 3] = [
    Engine {
        profile: "ch-dev",
        // small blocks, so rows are flushed before the row that throws
        late: "SELECT number, throwIf(number = 5000, 'boom') FROM numbers(10000) \
               SETTINGS max_block_size = 100",
        says: "boom",
    },
    Engine {
        profile: "pg-dev",
        late: "SELECT i, 1/(5000 - i) FROM generate_series(1, 10000) AS i",
        says: "division by zero",
    },
    Engine {
        profile: "my-dev",
        late: "SELECT id, ST_GeomFromText(IF(id = 250, 'nonsense', 'POINT(0 0)')) FROM users",
        says: "GIS",
    },
];

pub async fn stream_check() -> Result<()> {
    println!("stream-check");
    let mut reg = Registry::new(dev_config());
    let mut failures = 0;

    for e in &ENGINES {
        match one(&mut reg, e).await {
            Ok(note) => println!("  {:<12} PASS ({note})", e.profile),
            Err(why) => {
                println!("  {:<12} FAIL ({why:#})", e.profile);
                failures += 1;
            }
        }
    }

    ensure!(failures == 0, "{failures} engine(s) failed");
    println!("\n  stream-check: PASS");
    Ok(())
}

async fn one(reg: &mut Registry, e: &Engine) -> Result<&'static str> {
    let db = reg.acquire(e.profile).await?;

    // The control. Without it this check would pass against an engine
    // that had stopped answering at all, since everything would be an
    // error including the thing we want to succeed.
    let good = db.query("SELECT 1").await?;
    ensure!(
        good.rows.len() == 1,
        "the control query returned {} rows, so this engine is not well",
        good.rows.len()
    );

    let r = db.query(e.late).await;
    let Err(why) = r else {
        let ok = r.unwrap_or_default();
        return Err(anyhow::anyhow!(
            "a query that failed came back Ok with {} rows, truncated={} — \
             the last of them is probably the error, read as data: {:?}",
            ok.rows.len(),
            ok.truncated,
            ok.rows
                .last()
                .map(|r| r.join(" | ").chars().take(60).collect::<String>())
        ));
    };
    let text = format!("{why:#}");
    ensure!(
        text.contains(e.says),
        "it failed, but not for the reason expected ({}): {text}",
        e.says
    );

    // and the connection is still usable afterwards: a failed query must
    // not take the connection with it
    let after = db.query("SELECT 1").await?;
    ensure!(after.rows.len() == 1, "the connection died with the query");

    Ok("late failure reported, connection survived")
}

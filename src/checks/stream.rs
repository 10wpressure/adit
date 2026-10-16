//! `adit --stream-check`: what happens when a query goes wrong *after* it
//! has started answering.
//!
//! The easy failure is the one that arrives before any rows: the server
//! says no and adit says so. The one worth checking is the other shape —
//! rows arrive, look fine, and then the query fails. adit's contract is
//! explicit about that one: rows followed by an error remain partial or
//! error, never Done.
//!
//! Measured 2026-10-03, and it was not true. `ClickHouse` writes the
//! exception into the result stream as one more row, so five thousand
//! good rows and a failure read back as a successful result of five
//! thousand and one — with the error sitting in the last row, as data.
//! Someone would have read those rows and believed them.

use super::dev_config;
use adit::conn::Registry;
use adit::db::{CELL_CAP, Db, ROW_CAP, TOTAL_BYTES_CAP};
use anyhow::{Result, ensure};
use std::time::Instant;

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

    for (name, phase) in [
        ("flood rows", flood_rows(&mut reg).await),
        ("flood bytes", flood_bytes(&mut reg).await),
        ("multibyte", multibyte(&mut reg).await),
    ] {
        match phase {
            Ok(note) => println!("  {name:<12} PASS ({note})"),
            Err(why) => {
                println!("  {name:<12} FAIL ({why:#})");
                failures += 1;
            }
        }
    }

    ensure!(failures == 0, "{failures} engine(s) failed");
    println!("\n  stream-check: PASS");
    Ok(())
}

/// A producer far faster than anything that reads it: ten million
/// narrow rows, where the row cap is what stops it.
///
/// The caps are unit-tested against synthetic rows; this asks a real
/// server for more than adit will hold and checks the budget is what
/// actually stops it. The failure being guarded is not a wrong number —
/// it is adit reading ten million rows into memory because the cap was
/// only ever exercised by a fixture that never reached it.
async fn flood_rows(reg: &mut Registry) -> Result<String> {
    let db = reg.acquire("ch-dev").await?;
    let started = Instant::now();
    let r = db
        .query("SELECT number, toString(number) FROM numbers(10000000)")
        .await?;
    let took = started.elapsed();

    ensure!(
        r.truncated,
        "ten million rows came back as a complete result of {}",
        r.rows.len()
    );
    ensure!(
        r.rows.len() <= ROW_CAP,
        "kept {} rows against a cap of {ROW_CAP}",
        r.rows.len()
    );
    let bytes: usize = r.rows.iter().flatten().map(String::len).sum();
    ensure!(
        bytes <= TOTAL_BYTES_CAP,
        "kept {bytes} bytes against a cap of {TOTAL_BYTES_CAP}"
    );
    // it has to stop early rather than read the lot and then discard it
    ensure!(
        took < std::time::Duration::from_secs(20),
        "took {took:?}, which is long enough to suspect it read everything"
    );

    // and the connection is still usable: stopping mid-stream must not
    // leave the socket in a state the next query trips over
    let after: &Db = &db;
    ensure!(
        after.query("SELECT 1").await?.rows.len() == 1,
        "the connection did not survive"
    );

    Ok(format!(
        "stopped at {} rows / {bytes} bytes in {took:?}",
        r.rows.len()
    ))
}

/// The same flood by weight rather than by count.
///
/// `flood_rows` is stopped by the row cap long before memory is at
/// stake, which means it never exercises the cap that actually bounds
/// memory. A thousand rows of a hundred thousand characters is well
/// under the row cap and a hundred megabytes of text — so if the byte
/// budget is wrong, this is where it shows and the other phase cannot.
async fn flood_bytes(reg: &mut Registry) -> Result<String> {
    let db = reg.acquire("ch-dev").await?;
    let started = Instant::now();
    let r = db
        .query("SELECT number, repeat('x', 100000) FROM numbers(1000)")
        .await?;
    let took = started.elapsed();

    ensure!(
        r.rows.len() < ROW_CAP,
        "{} rows means the row cap stopped this, not the byte cap",
        r.rows.len()
    );
    ensure!(r.truncated, "a hundred megabytes came back as complete");

    let bytes: usize = r.rows.iter().flatten().map(String::len).sum();
    ensure!(
        bytes <= TOTAL_BYTES_CAP + CELL_CAP,
        "kept {bytes} bytes against a cap of {TOTAL_BYTES_CAP}"
    );
    // every oversized cell is cut, and says it was
    let cut = r
        .rows
        .iter()
        .flatten()
        .filter(|c| c.ends_with(adit::db::ELIDED))
        .count();
    ensure!(
        cut > 0,
        "no cell was marked as cut, so the cell cap did nothing"
    );

    Ok(format!(
        "stopped at {} rows / {bytes} bytes in {took:?}, {cut} cells marked cut",
        r.rows.len()
    ))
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

/// Text that is not ASCII, in a stream long enough to be cut into many
/// chunks.
///
/// A chunk ends wherever the network ended it, which can be inside a
/// character. Decoded chunk by chunk, both halves of it became U+FFFD:
/// the value changed, nothing said so, and where it happened depended on
/// packet boundaries, so it came and went. Every cell is compared whole.
async fn multibyte(reg: &mut Registry) -> Result<String> {
    // two-, three- and four-byte characters, so a cut can fall at every
    // offset inside one
    const PIECE: &str = "йж€😀";
    const REPEAT: usize = 300;
    const ROWS: usize = 3000;
    let db = reg.acquire("ch-dev").await?;
    let r = db
        .query(&format!(
            "SELECT number, repeat('{PIECE}', {REPEAT}) FROM numbers({ROWS})"
        ))
        .await?;
    ensure!(
        !r.truncated && r.rows.len() == ROWS,
        "{} rows, truncated: {}",
        r.rows.len(),
        r.truncated
    );
    let want = PIECE.repeat(REPEAT);
    let wrong: Vec<&String> = r
        .rows
        .iter()
        .map(|row| &row[1])
        .filter(|c| **c != want)
        .collect();
    ensure!(
        wrong.is_empty(),
        "{} of {ROWS} cells changed on the way, {} replacement characters among them",
        wrong.len(),
        wrong
            .iter()
            .map(|c| c.matches('\u{FFFD}').count())
            .sum::<usize>()
    );
    ensure!(
        adit::ui::csv::caveats(&r).is_empty(),
        "valid text was flagged: {:?}",
        adit::ui::csv::caveats(&r)
    );

    // and bytes that are not text at all, which a `String` may hold: the
    // rest of the value is kept, and a caveat says one was replaced
    let bad = db.query("SELECT unhex('61FF62') AS v").await?;
    ensure!(
        bad.rows.first().map(|r| r[0].as_str()) == Some("a\u{FFFD}b"),
        "the value around the bad byte was not kept: {:?}",
        bad.rows
    );
    let said = adit::ui::csv::caveats(&bad).join("; ");
    ensure!(
        said.contains("1 value of v (String) holds bytes that are not UTF-8"),
        "a replaced byte was not reported: {said:?}"
    );

    let bytes = ROWS * want.len();
    Ok(format!(
        "{ROWS} rows / {bytes} bytes of multibyte text, every cell intact; a byte that is not UTF-8 is reported"
    ))
}

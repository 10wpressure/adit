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

use super::{dev_config, dev_creds};
use adit::conn::Registry;
use adit::db::{Access, CELL_CAP, Db, ROW_CAP, TOTAL_BYTES_CAP};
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

    for engine in FLOODED {
        for access in [Access::ReadOnly, Access::ReadWrite] {
            let name = format!("{engine} {} mem", short(access));
            match flood_memory(engine, access).await {
                Ok(note) => println!("  {name:<12} PASS ({note})"),
                Err(why) => {
                    println!("  {name:<12} FAIL ({why:#})");
                    failures += 1;
                }
            }
        }
    }
    for engine in FLOODED {
        let name = format!("{engine} cap+1");
        match just_over(engine).await {
            Ok(note) => println!("  {name:<12} PASS ({note})"),
            Err(why) => {
                println!("  {name:<12} FAIL ({why:#})");
                failures += 1;
            }
        }
    }
    for engine in ["pg-dev", "sqlite"] {
        let name = format!("{engine} returning");
        match returning_writes_all(engine).await {
            Ok(note) => println!("  {name:<12} PASS ({note})"),
            Err(why) => {
                println!("  {name:<12} FAIL ({why:#})");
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

/// The engines whose rows are read through sqlx, each flooded by
/// [`flood_memory`]. `ClickHouse` streams by its own client, and
/// `flood_rows` covers it.
const FLOODED: [&str; 3] = ["pg-dev", "my-dev", "sqlite"];

/// A result `rows` long of hundred-character rows, on each engine.
fn flood_sql(engine: &str, rows: usize) -> String {
    match engine {
        "pg-dev" => format!("SELECT i, repeat('x', 100) FROM generate_series(1, {rows}) AS i"),
        // no series generator, and a recursive CTE stops at a thousand
        // levels unless the session says otherwise: six tens of digits
        // multiplied out instead
        "my-dev" => {
            let digits = "(SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 \
                          UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 \
                          UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)";
            format!(
                "SELECT a.d + 10 * b.d + 100 * c.d + 1000 * e.d + 10000 * f.d + 100000 * g.d, \
                 REPEAT('x', 100) FROM {digits} a, {digits} b, {digits} c, {digits} e, \
                 {digits} f, {digits} g LIMIT {rows}"
            )
        }
        _ => format!(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < {rows}) \
             SELECT i, substr(hex(zeroblob(50)), 1, 100) FROM s"
        ),
    }
}

fn short(access: Access) -> &'static str {
    if access.is_read_only() { "ro" } else { "rw" }
}

/// A connection to one of the flooded engines, at `access`. SQLite is a
/// database in memory: nothing on disk to leave behind.
async fn open(engine: &str, access: Access) -> Result<Db> {
    Ok(match engine {
        "pg-dev" => Db::postgres(super::PG_URL, dev_creds(), access).await?,
        "my-dev" => Db::mysql(super::MY_URL, dev_creds(), access).await?,
        _ => Db::sqlite("sqlite::memory:", access).await?,
    })
}

/// `adit --flood-one <engine> <rows> <ro|rw>`: run one flood and say what
/// was kept, in a process of its own, so [`flood_memory`] can read that
/// process's peak memory and nothing else's.
pub async fn flood_one(engine: &str, rows: usize, access: &str) -> Result<()> {
    let access = if access == "rw" {
        Access::ReadWrite
    } else {
        Access::ReadOnly
    };
    let db = open(engine, access).await?;
    let r = db.query(&flood_sql(engine, rows)).await?;
    // and the connection is still usable: a statement stopped part-way,
    // or a cancel landing after it had already finished, must not take
    // the next ones with it
    for _ in 0..3 {
        let one = db.query("SELECT 1").await?;
        ensure!(one.rows.len() == 1, "the connection did not survive");
    }
    println!("{} {}", r.rows.len(), r.truncated);
    Ok(())
}

/// A write that returns more rows than the result keeps is still the
/// whole write.
///
/// On Postgres a plain `INSERT … RETURNING` has finished before its first
/// row is sent, but a write in a `WITH` commits only when the statement
/// ends: stopping it at the cap, as a read-only statement is stopped,
/// rolled the whole write back while the grid showed rows of it. A
/// million rows, so the statement is still sending when the cap is
/// reached. SQLite makes every change of a `RETURNING` statement on its
/// first step, so there it is evidence rather than a guard. Writes only
/// to a table it makes and drops, on the dev stack.
async fn returning_writes_all(engine: &str) -> Result<String> {
    const ROWS: usize = 100 * ROW_CAP;
    let db = open(engine, Access::ReadWrite).await?;
    db.query("DROP TABLE IF EXISTS adit_flood_check").await?;
    db.query("CREATE TABLE adit_flood_check (i INTEGER)")
        .await?;
    let insert = if engine == "pg-dev" {
        format!(
            "WITH w AS (INSERT INTO adit_flood_check \
             SELECT generate_series(1, {ROWS}) RETURNING i) SELECT i FROM w"
        )
    } else {
        format!(
            "INSERT INTO adit_flood_check \
             WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < {ROWS}) \
             SELECT i FROM s RETURNING i"
        )
    };
    let r = db.query(&insert).await;
    let count = db
        .query("SELECT count(*) FROM adit_flood_check")
        .await
        .map(|c| {
            c.rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or_default()
        });
    db.query("DROP TABLE adit_flood_check").await?;
    let r = r?;
    let count = count?;
    ensure!(
        r.truncated && r.rows.len() == ROW_CAP,
        "{} rows back, truncated: {}",
        r.rows.len(),
        r.truncated
    );
    ensure!(
        count == ROWS.to_string(),
        "{count} of {ROWS} rows written: the cap stopped the write"
    );
    Ok(format!(
        "{ROWS} rows written, {} shown, truncated",
        r.rows.len()
    ))
}

/// The row cap bounds what a result keeps; this checks it bounds memory.
///
/// Measured 2026-10-23 on the sqlx engines, it did not: they read the
/// whole result and cut it afterwards, so a hundred times the cap held a
/// hundred times the rows in memory before nine-tenths of a percent of
/// them were kept. Counting kept rows could never show that, so this
/// compares the peak resident memory of a process given twice the cap
/// with one given a hundred times it. Read from `/usr/bin/time`, since
/// the peak of one child is not something std can ask for.
async fn flood_memory(engine: &str, access: Access) -> Result<String> {
    const SMALL: usize = 2 * ROW_CAP;
    const LARGE: usize = 100 * ROW_CAP;
    // the budget, and room for the allocator not giving pages back
    const SLACK: u64 = 32 * 1024 * 1024;

    let (small, _) = peak_of(engine, SMALL, access).await?;
    let started = Instant::now();
    let (large, kept) = peak_of(engine, LARGE, access).await?;
    let took = started.elapsed();
    ensure!(
        kept == format!("{ROW_CAP} true"),
        "{LARGE} rows kept as {kept:?}, not {ROW_CAP} and truncated"
    );
    ensure!(
        large <= small + SLACK,
        "peak memory grew from {} MiB to {} MiB with the size of the result",
        small >> 20,
        large >> 20
    );
    Ok(format!(
        "peak {} MiB for {SMALL} rows, {} MiB for {LARGE}; stopped in {took:?}",
        small >> 20,
        large >> 20
    ))
}

/// One row over the cap, read-only, several times. The statement is
/// stopped when it may already have finished, and a cancel that outlived
/// it must not kill the next one: `MySQL` would answer that with 1317,
/// "Query execution was interrupted". `--flood-one` runs three more
/// statements on the connection and fails if any of them does.
async fn just_over(engine: &str) -> Result<String> {
    const TIMES: usize = 5;
    for _ in 0..TIMES {
        let (_, kept) = peak_of(engine, ROW_CAP + 1, Access::ReadOnly).await?;
        ensure!(
            kept == format!("{ROW_CAP} true"),
            "{} rows kept as {kept:?}",
            ROW_CAP + 1
        );
    }
    Ok(format!("{TIMES} runs, the connection answered after each"))
}

/// Peak resident bytes of `adit --flood-one`, and what it printed.
async fn peak_of(engine: &str, rows: usize, access: Access) -> Result<(u64, String)> {
    let exe = std::env::current_exe()?;
    // BSD time reports bytes with -l; GNU time reports kilobytes with -v
    let (flag, unit) = if cfg!(target_os = "macos") {
        ("-l", 1)
    } else {
        ("-v", 1024)
    };
    let args = [
        "--flood-one".to_owned(),
        engine.to_owned(),
        rows.to_string(),
        short(access).to_owned(),
    ];
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("/usr/bin/time")
            .arg(flag)
            .arg(&exe)
            .args(&args)
            .output()
    })
    .await??;
    let said = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let timed = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "the flood failed: {said} {timed}");
    let peak = timed
        .lines()
        .find(|l| l.to_lowercase().contains("maximum resident set size"))
        .and_then(|l| l.split_whitespace().find_map(|w| w.parse::<u64>().ok()))
        .ok_or_else(|| anyhow::anyhow!("no peak memory in: {timed}"))?;
    Ok((peak * unit, said))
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

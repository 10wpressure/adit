//! `adit --structure-check`: the structure view against all three engines.
//!
//! The claim this verifies is that one UI reads three catalogs. Each engine
//! is asked about the same fixture table and must answer with the same five
//! columns, in the same order, describing the same schema. A view that is
//! right on `ClickHouse` and subtly wrong on `MySQL` is worse than no view: it
//! reads as authoritative either way.
//!
//! Every assertion here has a negative control built in. Asserting only
//! that rows came back would pass against a table of the wrong shape, and
//! asserting only that a key was found would pass if every column claimed
//! to be one — so each engine is checked for the column that *is* a key and
//! a column that is not, a column that is nullable and one that is not.

use super::{dev_config, dev_creds};
use adit::conn::Registry;
use anyhow::{Result, bail, ensure};

/// `types_mixed` exists on all three engines, which is why it is the
/// target. `id` is the primary key and not null; `maybe` is neither.
///
/// `maybe` rather than `name` for the nullable half of the pair, because
/// `ClickHouse` columns are NOT NULL unless the type says otherwise — `name
/// String` is not nullable there while `name text` is in Postgres. The
/// view must report what each engine says rather than normalising it, and
/// the check has to be written against the same truth.
struct Engine {
    profile: &'static str,
    /// what `structure()` takes as its first argument — Postgres names a
    /// schema here, the others a database
    database: &'static str,
    /// how this engine spells `id`'s type. They genuinely differ — and
    /// the differences are the point of showing the type at all — so a
    /// check that accepted any string would not notice a column of empty
    /// ones.
    id_type: &'static str,
    /// and what it puts in the key column for a primary key
    id_key: &'static str,
}

const ENGINES: [Engine; 3] = [
    Engine {
        profile: "ch-dev",
        database: "adit_dev",
        id_type: "UInt32",
        id_key: "PK",
    },
    Engine {
        profile: "pg-dev",
        database: "public",
        id_type: "integer",
        id_key: "PK",
    },
    Engine {
        profile: "my-dev",
        database: "adit_dev",
        id_type: "int unsigned",
        id_key: "PRI",
    },
];

const HEADERS: [&str; 5] = ["name", "type", "nullable", "key", "default"];

pub async fn structure_check() -> Result<()> {
    println!("structure-check");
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
    println!("\n  structure-check: PASS");
    Ok(())
}

async fn one(reg: &mut Registry, e: &Engine) -> Result<String> {
    let db = reg.acquire(e.profile).await?;
    let r = db.structure(e.database, "types_mixed").await?;

    let got: Vec<&str> = r.columns.iter().map(|(n, _)| n.as_str()).collect();
    ensure!(
        got == HEADERS,
        "columns are {got:?}, expected {HEADERS:?} — the UI reads these by \
         position and shows the names as given"
    );

    let find =
        |want: &str| -> Option<Vec<String>> { r.rows.iter().find(|row| row[0] == want).cloned() };
    let Some(id) = find("id") else {
        bail!("no `id` column in {} rows", r.rows.len());
    };
    let Some(maybe) = find("maybe") else {
        bail!("no `maybe` column");
    };

    ensure!(
        id[1] == e.id_type,
        "id's type is {:?}, expected {:?}",
        id[1],
        e.id_type
    );
    // the pair that makes the nullable column mean something: a column
    // that is and one that is not
    ensure!(id[2] == "NO", "id claims nullable={:?}", id[2]);
    ensure!(maybe[2] == "YES", "maybe claims nullable={:?}", maybe[2]);
    // and the pair that makes the key column mean something
    ensure!(id[3] == e.id_key, "id's key is {:?}", id[3]);
    ensure!(maybe[3].is_empty(), "maybe claims key={:?}", maybe[3]);

    // order is declaration order, not alphabetical: `id` is first
    ensure!(
        r.rows.first().is_some_and(|row| row[0] == "id"),
        "columns are not in declaration order: {:?}",
        r.rows.first().map(|row| &row[0])
    );

    // The fixture the decimal regression check reads. `--dump` guards that
    // check with `if the table exists`, because --dump also runs against
    // real databases that have no such table — which means a fixture that
    // failed to load would make the check silently not run, and --dump
    // would still exit 0. MySQL's healthcheck is `mysqladmin ping`, which
    // answers before /docker-entrypoint-initdb.d has finished, so that is
    // a real race on a cold stack and not a hypothetical one. Asserting it
    // here turns a silent skip into a loud failure.
    let precision = db.structure(e.database, "types_precision").await?;
    ensure!(
        precision.rows.iter().any(|row| row[0] == "money"),
        "types_precision has no `money` column ({} rows) — fixtures did not \
         load, and the decimal regression check would have skipped in silence",
        precision.rows.len()
    );

    // a table that does not exist must come back empty, not error and not
    // silently return another table's columns
    let missing = db.structure(e.database, "no_such_table_here").await?;
    ensure!(
        missing.rows.is_empty(),
        "a missing table returned {} rows",
        missing.rows.len()
    );

    let _ = dev_creds();
    Ok(format!(
        "{} columns, id {} {}, precision fixture present, missing table empty",
        r.rows.len(),
        e.id_type,
        e.id_key
    ))
}

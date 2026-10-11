//! `adit --index-check`: the picker's one-shot table index, on all three.
//!
//! The claim this verifies is that one query per connection returns every
//! table the tree would eventually find lazily — which is what lets the
//! picker rank tables in databases nobody has expanded. An index that is
//! right on `ClickHouse` and short on `MySQL` is worse than none: the picker
//! would silently not offer what you are looking for, and look like it
//! had searched.
//!
//! Negative controls throughout. "Rows came back" would pass against an
//! index of one table, and "the fixture is present" would pass against an
//! index that returned the whole server including the catalogs we exclude.
//! So each engine is checked for a table that must be there, a system
//! table that must not, and agreement with the lazy path the tree uses.

use super::{PG_URL, dev_config};
use adit::conn::Registry;
use adit::db::Relation;
use adit::db::{Access, Creds, Db};
use anyhow::{Result, ensure};

struct Engine {
    profile: &'static str,
    /// where the fixtures live, as this engine's `all_tables` reports it
    database: &'static str,
    /// Postgres reports a schema here and its own database separately
    qualifier: &'static str,
    /// a catalog schema the index must exclude, spelled this engine's way.
    /// Without this the check passes against an index that filters nothing
    /// and buries every real table under a thousand system ones.
    excluded: &'static str,
}

const ENGINES: [Engine; 3] = [
    Engine {
        profile: "ch-dev",
        database: "adit_dev",
        qualifier: "adit_dev",
        excluded: "system",
    },
    Engine {
        profile: "pg-dev",
        database: "adit_dev",
        qualifier: "public",
        excluded: "pg_catalog",
    },
    Engine {
        profile: "my-dev",
        database: "adit_dev",
        qualifier: "adit_dev",
        excluded: "information_schema",
    },
];

/// Fixtures every engine has, from `mise run seed`.
const MUST_HAVE: [&str; 3] = ["orders", "users", "types_mixed"];

pub async fn index_check() -> Result<()> {
    println!("index-check");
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

    match privileges().await {
        Ok(note) => println!("  {:<12} PASS ({note})", "privileges"),
        Err(why) => {
            println!("  {:<12} FAIL ({why:#})", "privileges");
            failures += 1;
        }
    }

    ensure!(failures == 0, "{failures} check(s) failed");
    println!("\n  index-check: PASS");
    Ok(())
}

async fn one(reg: &mut Registry, e: &Engine) -> Result<String> {
    let db = reg.acquire(e.profile).await?;
    let (index, truncated) = db.all_tables().await?;
    ensure!(!index.is_empty(), "the index is empty");
    // the fixtures are a handful of tables, so a cap hit here would mean
    // the cap is far lower than anything this check could reason about
    ensure!(!truncated, "the index hit the row cap on the dev stack");

    for want in MUST_HAVE {
        ensure!(
            index
                .iter()
                .any(|(d, q, r)| d == e.database && q == e.qualifier && r.name == want),
            "{want} is missing from an index of {} tables; the picker would \
             not offer it",
            index.len()
        );
    }

    // the control: an index that excluded nothing would also contain these
    ensure!(
        !index.iter().any(|(_, q, _)| q == e.excluded),
        "the index includes {}, so it is not filtering catalogs",
        e.excluded
    );

    // and the claim that makes the index worth having: it agrees with the
    // lazy per-schema path the tree uses, rather than being a second
    // answer to the same question
    // Names *and* kinds: the tag beside a name is part of the answer, and
    // a view the tree marks and the picker does not is the same drift.
    let mut from_tree = db.tables(e.qualifier).await?;
    let mut from_index: Vec<Relation> = index
        .iter()
        .filter(|(_, q, _)| q == e.qualifier)
        .map(|(_, _, r)| r.clone())
        .collect();
    from_index.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    from_tree.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    ensure!(
        from_index == from_tree,
        "the index and the tree disagree about {}: index has {:?}, \
         the tree has {:?}",
        e.qualifier,
        from_index,
        from_tree
    );

    // every row is fully qualified, or the picker cannot open what it ranks
    ensure!(
        index
            .iter()
            .all(|(d, q, r)| !d.is_empty() && !q.is_empty() && !r.name.is_empty()),
        "some rows have an empty part"
    );

    Ok(format!(
        "{} tables, {} in {}, no {}",
        index.len(),
        from_index.len(),
        e.qualifier,
        e.excluded
    ))
}

/// A restricted Postgres role sees a schema it has no `USAGE` on and a
/// table it has no `SELECT` on listed like any other — Postgres lists
/// names regardless — so the listing has to say which are closed to it.
///
/// The objects are made here, idempotently, by the owner, rather than in
/// the init fixtures: fixtures only run on a fresh volume, and a check
/// that needs `mise run reset` first is a check nobody runs.
async fn privileges() -> Result<String> {
    const RO: &str = "postgres://adit_ro:adit@127.0.0.1:15432/adit_dev";
    let owner = Db::postgres(PG_URL, Creds::default(), Access::ReadWrite).await?;
    for stmt in [
        "CREATE SCHEMA IF NOT EXISTS adit_closed",
        "REVOKE ALL ON SCHEMA adit_closed FROM adit_ro",
        "CREATE TABLE IF NOT EXISTS public.adit_closed_t (id integer)",
        "REVOKE ALL ON public.adit_closed_t FROM adit_ro",
    ] {
        owner.query(stmt).await?;
    }

    let ro = Db::postgres(RO, Creds::default(), Access::ReadOnly).await?;
    let schemas = ro.schemas().await?;
    let usage = |name: &str| schemas.iter().find(|s| s.name == name).map(|s| s.readable);
    ensure!(
        usage("adit_closed") == Some(false),
        "a schema without USAGE is not marked: {:?}",
        usage("adit_closed")
    );
    ensure!(usage("public") == Some(true), "public is marked closed");

    let tables = ro.tables("public").await?;
    let select = |name: &str| tables.iter().find(|t| t.name == name).map(|t| t.readable);
    ensure!(
        select("adit_closed_t") == Some(false),
        "a table without SELECT is not marked: {:?}",
        select("adit_closed_t")
    );
    // a fixture table, granted in the init script. Not a seeded one: the
    // seed drops and recreates its tables, which takes their grants with
    // them, and the listing is right to mark those closed
    ensure!(
        select("types_mixed") == Some(true),
        "a granted table is marked closed"
    );

    // the control: the same table, read by its owner, is open. Without it
    // a listing that marked everything closed would pass.
    let mine = owner.tables("public").await?;
    ensure!(
        mine.iter().any(|t| t.name == "adit_closed_t" && t.readable),
        "the owner's own table is marked closed"
    );
    ro.close().await;
    owner.close().await;
    Ok("adit_ro: closed schema and table marked, granted ones open, owner sees its own".into())
}

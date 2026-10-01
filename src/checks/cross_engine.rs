//! `adit --cross-engine-check`: the same value, read from three engines.
//!
//! A multi-engine client's core risk is that one logical value renders
//! differently depending on which server answered — a decimal that lost
//! digits in one driver, a timestamp with an offset only one engine
//! supplies, an empty string that became NULL. Nothing in adit was
//! checking that, because until now the seeder only populated
//! `ClickHouse`, so there was nothing to compare it against.
//!
//! This reads the same seeded rows from all three and demands they be
//! byte-identical. The data is generated from a fixed seed, so the rows
//! are the same by construction, and any difference is adit's.
//!
//! The negative control is built in: the engines' *declared types* must
//! differ while their *values* agree. A comparison that found three
//! identical answers because it accidentally asked one engine three times
//! would fail that, and so would one that was quietly comparing nothing.

use super::dev_config;
use adit::conn::Registry;
use adit::db::Db;
use anyhow::{Result, bail, ensure};

struct Engine {
    profile: &'static str,
    /// `ClickHouse` is not connected to a database, so its tables need
    /// qualifying; the other two are.
    prefix: &'static str,
    /// what `structure()` takes — a schema for Postgres, a database for
    /// the others. Passing the database to Postgres returns nothing and
    /// reads as a table with no columns.
    schema: &'static str,
}

const ENGINES: [Engine; 3] = [
    Engine {
        profile: "ch-dev",
        prefix: "adit_dev.",
        schema: "adit_dev",
    },
    Engine {
        profile: "pg-dev",
        prefix: "",
        schema: "public",
    },
    Engine {
        profile: "my-dev",
        prefix: "",
        schema: "adit_dev",
    },
];

/// Exercises a decimal, a NULL, text and a timestamp in one row.
const ORDER_COLUMNS: &str = "id, user_id, amount, currency, status, note, created_at";

pub async fn cross_engine_check() -> Result<()> {
    println!("cross-engine-check");
    let mut reg = Registry::new(dev_config());

    let mut dbs = Vec::new();
    for e in &ENGINES {
        dbs.push((e, reg.acquire(e.profile).await?));
    }

    let mut ok = true;
    ok &= compare(&dbs, "orders 1-20", |p| {
        format!("SELECT {ORDER_COLUMNS} FROM {p}orders WHERE id <= 20 ORDER BY id")
    })
    .await?;
    ok &= compare(&dbs, "torture", |p| {
        format!("SELECT name, value FROM {p}torture ORDER BY name")
    })
    .await?;
    ok &= types_still_differ(&dbs).await?;

    println!(
        "\n  cross-engine-check: {}",
        if ok { "PASS" } else { "FAIL" }
    );
    ensure!(ok, "the engines do not agree");
    Ok(())
}

/// Read the same query from every engine and demand identical cells.
async fn compare<F>(dbs: &[(&Engine, std::sync::Arc<Db>)], what: &str, sql: F) -> Result<bool>
where
    F: Fn(&str) -> String,
{
    let mut results = Vec::new();
    for (e, db) in dbs {
        let r = db.query(&sql(e.prefix)).await?;
        results.push((e.profile, r));
    }

    let (first_name, first) = &results[0];
    ensure!(
        !first.rows.is_empty(),
        "{what}: {first_name} returned no rows — run `mise run seed`"
    );

    for (name, r) in &results[1..] {
        if r.rows.len() != first.rows.len() {
            println!(
                "  {what:<14} FAIL ({first_name} has {} rows, {name} has {})",
                first.rows.len(),
                r.rows.len()
            );
            return Ok(false);
        }
        for (i, (a, b)) in first.rows.iter().zip(&r.rows).enumerate() {
            for (col, (x, y)) in a.iter().zip(b).enumerate() {
                if significant(x) != significant(y) {
                    let label = first.columns.get(col).map_or("?", |(n, _)| n.as_str());
                    println!(
                        "  {what:<14} FAIL (row {i}, column {label:?}: \
                         {first_name}={} {name}={})",
                        short(x),
                        short(y)
                    );
                    return Ok(false);
                }
            }
        }
    }

    println!(
        "  {what:<14} PASS ({} rows × {} cols identical on all three)",
        first.rows.len(),
        first.columns.len()
    );
    Ok(true)
}

/// The control. If this passes trivially, so could everything above.
async fn types_still_differ(dbs: &[(&Engine, std::sync::Arc<Db>)]) -> Result<bool> {
    let mut seen = Vec::new();
    for (e, db) in dbs {
        let s = db.structure(e.schema, "orders").await?;
        let Some(row) = s.rows.iter().find(|r| r[0] == "amount") else {
            bail!("{}: orders has no `amount` column", e.profile);
        };
        seen.push((e.profile, row[1].clone()));
    }

    let distinct: std::collections::BTreeSet<&str> = seen.iter().map(|(_, t)| t.as_str()).collect();
    let ok = distinct.len() == seen.len();
    println!(
        "  {:<14} {} (control: {})",
        "declared types",
        if ok { "PASS" } else { "FAIL" },
        seen.iter()
            .map(|(p, t)| format!("{p}={t}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    if !ok {
        println!("    identical type names mean this is not reading three engines");
    }
    Ok(ok)
}

/// A decimal with its trailing zeros removed, and anything else
/// untouched.
///
/// Measured 2026-10-01: the same `Decimal(38,18)` reaches adit as
/// `72217.03` from `ClickHouse` and `72217.030000000000000000` from
/// Postgres and `MySQL`. `ClickHouse` trims to significant digits, the
/// other two pad to the declared scale — including in the quoted-string
/// form adit asks for with `output_format_json_quote_decimals`. That is
/// the engines' presentation differing, not a value differing, and adit
/// shows what the server sent rather than reformatting it.
///
/// So this compares the number and not the padding. It is deliberately
/// not a loophole: digits that were *lost* survive the trim and still
/// compare unequal, which `trimming_does_not_hide_lost_digits` pins.
fn significant(s: &str) -> &str {
    if !s.contains('.')
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return s;
    }
    let t = s.trim_end_matches('0');
    t.strip_suffix('.').unwrap_or(t)
}

/// Enough of a value to identify it, with control characters made visible
/// so a newline in a cell cannot rearrange the report.
fn short(s: &str) -> String {
    let escaped: String = s
        .chars()
        .take(40)
        .map(|c| match c {
            '\n' => "\\n".to_string(),
            '\r' => "\\r".to_string(),
            '\t' => "\\t".to_string(),
            c if c.is_control() => format!("\\x{:02x}", c as u32),
            c => c.to_string(),
        })
        .collect();
    if s.chars().count() > 40 {
        format!("{escaped:?}… ({} chars)", s.chars().count())
    } else {
        format!("{escaped:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::significant;

    #[test]
    fn padding_is_ignored() {
        assert_eq!(significant("72217.030000000000000000"), "72217.03");
        assert_eq!(significant("72217.03"), "72217.03");
        assert_eq!(significant("100.000"), "100");
    }

    /// The reason this is safe. An f64 round-trip loses digits rather than
    /// adding zeros, so the trim cannot disguise it.
    #[test]
    fn trimming_does_not_hide_lost_digits() {
        let exact = "123456789.123456789012345678";
        let through_f64 = "123456789.1234568";
        assert_ne!(significant(exact), significant(through_f64));
    }

    #[test]
    fn non_decimals_are_untouched() {
        for s in ["2026-01-02 03:04:05", "NULL", "", "abc.def", "1000"] {
            assert_eq!(significant(s), s);
        }
    }
}

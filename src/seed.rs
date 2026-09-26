//! Deterministic fake data for the dev databases.
//!
//! One logical dataset, shaped per engine. The RNG seed is fixed so every
//! run on every machine produces identical rows, which is what lets a test
//! compare the same value rendered by `ClickHouse`, Postgres and `MySQL`.

use fake::Fake;
use fake::faker::company::en::CompanyName;
use fake::faker::internet::en::SafeEmail;
use fake::faker::name::en::Name;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

/// Changing this changes every row; tests compare against generated data,
/// not hardcoded values, so it is safe to change deliberately.
pub const SEED: u64 = 0x_AD17_5EED;

const CURRENCIES: [&str; 5] = ["USD", "EUR", "BTC", "ETH", "USDT"];
const STATUSES: [&str; 4] = ["pending", "settled", "failed", "refunded"];

pub struct User {
    pub id: u32,
    pub name: String,
    pub email: String,
    pub company: String,
    pub created_at: String,
}

pub struct Order {
    pub id: u32,
    pub user_id: u32,
    /// exact decimal text; never round-tripped through f64
    pub amount: String,
    pub currency: &'static str,
    pub status: &'static str,
    /// absent for a quarter of rows, so NULL rendering is exercised
    pub note: Option<String>,
    pub created_at: String,
}

pub struct Event {
    pub id: u32,
    pub user_id: u32,
    pub kind: &'static str,
    pub ts: String,
}

pub struct Dataset {
    pub users: Vec<User>,
    pub orders: Vec<Order>,
    pub events: Vec<Event>,
}

/// Values chosen to break naive cell handling: precision limits, empty
/// string against NULL, unicode, and a string wider than any terminal.
pub fn torture_rows() -> Vec<(&'static str, String)> {
    vec![
        ("decimal_max", "123456789.123456789012345678".into()),
        ("i64_max", i64::MAX.to_string()),
        ("u64_max", u64::MAX.to_string()),
        ("empty_string", String::new()),
        ("unicode", "Ünïcödé — 日本語 — عربى".into()),
        ("emoji", "🙂🧪🚀".into()),
        ("very_long", "x".repeat(5000)),
        ("quotes", "it's \"quoted\" and \\escaped\\".into()),
        ("newlines", "line1\nline2\tline3".into()),
    ]
}

fn timestamp(rng: &mut StdRng, day_span: u32) -> String {
    // spread over roughly a year so ordering and date filters are meaningful
    let day = rng.random_range(0..day_span);
    let (h, m, s) = (
        rng.random_range(0..24),
        rng.random_range(0..60),
        rng.random_range(0..60),
    );
    let month = 1 + day / 28;
    let dom = 1 + day % 28;
    format!("2026-{month:02}-{dom:02} {h:02}:{m:02}:{s:02}")
}

pub fn generate(users: usize, orders: usize, events: usize) -> Dataset {
    let mut rng = StdRng::seed_from_u64(SEED);

    let users: Vec<User> = (0..users)
        .map(|i| User {
            id: u32::try_from(i).unwrap_or(u32::MAX) + 1,
            name: Name().fake_with_rng(&mut rng),
            email: SafeEmail().fake_with_rng(&mut rng),
            company: CompanyName().fake_with_rng(&mut rng),
            created_at: timestamp(&mut rng, 330),
        })
        .collect();

    let user_count = u32::try_from(users.len().max(1)).unwrap_or(u32::MAX);
    let orders: Vec<Order> = (0..orders)
        .map(|i| {
            let units: u64 = rng.random_range(1..9_999_999);
            Order {
                id: u32::try_from(i).unwrap_or(u32::MAX) + 1,
                user_id: rng.random_range(1..=user_count),
                // built as text so the exact decimal survives to the database
                amount: format!("{}.{:06}", units / 100, (units % 100) * 10_000),
                currency: CURRENCIES[rng.random_range(0..CURRENCIES.len())],
                status: STATUSES[rng.random_range(0..STATUSES.len())],
                note: (rng.random_range(0..4) != 0).then(|| CompanyName().fake_with_rng(&mut rng)),
                created_at: timestamp(&mut rng, 330),
            }
        })
        .collect();

    let kinds = ["login", "view", "order", "refund", "logout"];
    let events: Vec<Event> = (0..events)
        .map(|i| Event {
            id: u32::try_from(i).unwrap_or(u32::MAX) + 1,
            user_id: rng.random_range(1..=user_count),
            kind: kinds[rng.random_range(0..kinds.len())],
            ts: timestamp(&mut rng, 330),
        })
        .collect();

    Dataset {
        users,
        orders,
        events,
    }
}

fn sq(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

impl Dataset {
    pub fn clickhouse_sql(&self) -> String {
        let mut out = String::from(
            "CREATE DATABASE IF NOT EXISTS adit_dev;\n\
             DROP TABLE IF EXISTS adit_dev.users;\n\
             DROP TABLE IF EXISTS adit_dev.orders;\n\
             DROP TABLE IF EXISTS adit_dev.events;\n\
             DROP TABLE IF EXISTS adit_dev.torture;\n\
             CREATE TABLE adit_dev.users (id UInt32, name String, email String, \
             company String, created_at DateTime) ENGINE=MergeTree ORDER BY id;\n\
             CREATE TABLE adit_dev.orders (id UInt32, user_id UInt32, \
             amount Decimal(38,18), currency LowCardinality(String), \
             status LowCardinality(String), note Nullable(String), \
             created_at DateTime) ENGINE=MergeTree ORDER BY id;\n\
             CREATE TABLE adit_dev.events (id UInt32, user_id UInt32, \
             kind LowCardinality(String), ts DateTime) ENGINE=MergeTree ORDER BY id;\n\
             CREATE TABLE adit_dev.torture (name String, value String) \
             ENGINE=MergeTree ORDER BY name;\n",
        );
        for c in self.users.chunks(2000) {
            out.push_str("INSERT INTO adit_dev.users VALUES ");
            let vals: Vec<String> = c
                .iter()
                .map(|u| {
                    format!(
                        "({},'{}','{}','{}','{}')",
                        u.id,
                        sq(&u.name),
                        sq(&u.email),
                        sq(&u.company),
                        u.created_at
                    )
                })
                .collect();
            out.push_str(&vals.join(","));
            out.push_str(";\n");
        }
        for c in self.orders.chunks(2000) {
            out.push_str("INSERT INTO adit_dev.orders VALUES ");
            let vals: Vec<String> = c
                .iter()
                .map(|o| {
                    let note = match &o.note {
                        Some(n) => format!("'{}'", sq(n)),
                        None => "NULL".into(),
                    };
                    format!(
                        "({},{},{},'{}','{}',{},'{}')",
                        o.id, o.user_id, o.amount, o.currency, o.status, note, o.created_at
                    )
                })
                .collect();
            out.push_str(&vals.join(","));
            out.push_str(";\n");
        }
        for c in self.events.chunks(5000) {
            out.push_str("INSERT INTO adit_dev.events VALUES ");
            let vals: Vec<String> = c
                .iter()
                .map(|e| format!("({},{},'{}','{}')", e.id, e.user_id, e.kind, e.ts))
                .collect();
            out.push_str(&vals.join(","));
            out.push_str(";\n");
        }
        out.push_str("INSERT INTO adit_dev.torture VALUES ");
        let vals: Vec<String> = torture_rows()
            .iter()
            .map(|(k, v)| format!("('{k}','{}')", sq(v)))
            .collect();
        out.push_str(&vals.join(","));
        out.push_str(";\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The point of the fixed seed: a test can compare the same value
    /// rendered by three engines only if every run generates it identically.
    #[test]
    fn generation_is_deterministic() {
        let a = generate(50, 100, 100);
        let b = generate(50, 100, 100);
        assert_eq!(a.users.len(), b.users.len());
        for (x, y) in a.users.iter().zip(&b.users) {
            assert_eq!((x.id, &x.name, &x.email), (y.id, &y.name, &y.email));
        }
        for (x, y) in a.orders.iter().zip(&b.orders) {
            assert_eq!(
                (&x.amount, x.currency, x.status),
                (&y.amount, y.currency, y.status)
            );
        }
    }

    #[test]
    fn orders_have_nulls_and_exact_decimals() {
        let d = generate(20, 500, 0);
        let nulls = d.orders.iter().filter(|o| o.note.is_none()).count();
        assert!(
            nulls > 50 && nulls < 250,
            "expected roughly a quarter, got {nulls}"
        );
        // amounts are text so they never pass through f64
        assert!(d.orders.iter().all(|o| o.amount.contains('.')));
        assert!(d.orders.iter().all(|o| o.amount.parse::<f64>().is_ok()));
    }

    #[test]
    fn torture_covers_the_cases_that_break_cell_rendering() {
        let t = torture_rows();
        let names: Vec<&str> = t.iter().map(|(n, _)| *n).collect();
        for want in [
            "decimal_max",
            "empty_string",
            "unicode",
            "emoji",
            "very_long",
            "quotes",
        ] {
            assert!(names.contains(&want), "missing {want}");
        }
        let empty = t.iter().find(|(n, _)| *n == "empty_string").unwrap();
        assert!(
            empty.1.is_empty(),
            "empty string must stay distinct from NULL"
        );
        let long = t.iter().find(|(n, _)| *n == "very_long").unwrap();
        assert!(long.1.len() >= 1000, "must exceed any terminal width");
    }

    #[test]
    fn users_are_referenced_by_orders_and_events() {
        let d = generate(30, 200, 200);
        let max = u32::try_from(d.users.len()).unwrap();
        assert!(d.orders.iter().all(|o| o.user_id >= 1 && o.user_id <= max));
        assert!(d.events.iter().all(|e| e.user_id >= 1 && e.user_id <= max));
    }

    #[test]
    fn sql_escaping_survives_quotes_and_backslashes() {
        assert_eq!(sq(r"it's"), r"it\'s");
        assert_eq!(sq(r"a\b"), r"a\\b");
    }
}

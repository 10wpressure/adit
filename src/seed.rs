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

/// Quote for `ClickHouse` and `MySQL`, which both treat a backslash as an
/// escape inside a string literal.
fn sq(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Quote for Postgres, which does **not**. With
/// `standard_conforming_strings` on — the default since 9.1 — a backslash
/// is an ordinary character and a quote is escaped by doubling it.
/// Using `sq` here would store `it\\'s` as five characters instead of four
/// and silently break the cross-engine comparison, which is exactly the
/// class of bug that comparison exists to catch.
fn pq(s: &str) -> String {
    s.replace('\'', "''")
}

impl Dataset {
    /// Normalised, with keys and indexes: the shape Postgres actually has.
    /// `numeric(38,18)` and plain `timestamp` deliberately match
    /// `ClickHouse`'s `Decimal(38,18)` and `DateTime`, because the point of
    /// one dataset over three engines is that the same value renders the
    /// same. `timestamptz` would render an offset and only Postgres would
    /// have one.
    pub fn postgres_sql(&self) -> String {
        let mut out = String::from(
            "DROP VIEW IF EXISTS recent_orders;\n\
             DROP MATERIALIZED VIEW IF EXISTS order_counts;\n\
             DROP TABLE IF EXISTS events_by_month CASCADE;\n\
             DROP TABLE IF EXISTS events CASCADE;\n\
             DROP TABLE IF EXISTS orders CASCADE;\n\
             DROP TABLE IF EXISTS users CASCADE;\n\
             DROP TABLE IF EXISTS torture CASCADE;\n\
             CREATE TABLE users (id integer PRIMARY KEY, name text NOT NULL, \
             email text NOT NULL, company text NOT NULL, \
             created_at timestamp NOT NULL);\n\
             CREATE TABLE orders (id integer PRIMARY KEY, \
             user_id integer NOT NULL REFERENCES users(id), \
             amount numeric(38,18) NOT NULL, currency text NOT NULL, \
             status text NOT NULL, note text, created_at timestamp NOT NULL);\n\
             CREATE INDEX orders_user_id_idx ON orders (user_id);\n\
             CREATE TABLE events (id integer PRIMARY KEY, \
             user_id integer NOT NULL REFERENCES users(id), \
             kind text NOT NULL, ts timestamp NOT NULL);\n\
             CREATE INDEX events_user_id_idx ON events (user_id);\n\
             CREATE TABLE torture (name text PRIMARY KEY, value text NOT NULL);\n",
        );
        for c in self.users.chunks(1000) {
            out.push_str("INSERT INTO users VALUES ");
            let vals: Vec<String> = c
                .iter()
                .map(|u| {
                    format!(
                        "({},'{}','{}','{}','{}')",
                        u.id,
                        pq(&u.name),
                        pq(&u.email),
                        pq(&u.company),
                        u.created_at
                    )
                })
                .collect();
            out.push_str(&vals.join(","));
            out.push_str(";\n");
        }
        for c in self.orders.chunks(1000) {
            out.push_str("INSERT INTO orders VALUES ");
            let vals: Vec<String> = c
                .iter()
                .map(|o| {
                    let note = match &o.note {
                        Some(n) => format!("'{}'", pq(n)),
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
        for c in self.events.chunks(2000) {
            out.push_str("INSERT INTO events VALUES ");
            let vals: Vec<String> = c
                .iter()
                .map(|e| format!("({},{},'{}','{}')", e.id, e.user_id, e.kind, e.ts))
                .collect();
            out.push_str(&vals.join(","));
            out.push_str(";\n");
        }
        out.push_str("INSERT INTO torture VALUES ");
        let vals: Vec<String> = torture_rows()
            .iter()
            .map(|(k, v)| format!("('{k}','{}')", pq(v)))
            .collect();
        out.push_str(&vals.join(","));
        out.push_str(";\n");
        out.push_str(
            "CREATE VIEW recent_orders AS SELECT id, user_id, amount FROM orders;\n\
             CREATE MATERIALIZED VIEW order_counts AS \
             SELECT user_id, count(*) AS orders FROM orders GROUP BY user_id;\n\
             CREATE TABLE events_by_month (id integer NOT NULL, ts timestamp NOT NULL) \
             PARTITION BY RANGE (ts);\n\
             CREATE TABLE events_by_month_2026_01 PARTITION OF events_by_month \
             FOR VALUES FROM ('2026-01-01') TO ('2026-02-01');\n\
             CREATE TABLE events_by_month_2026_02 PARTITION OF events_by_month \
             FOR VALUES FROM ('2026-02-01') TO ('2026-03-01');\n",
        );
        out
    }

    /// Same logical data, MySQL's shape. `TEXT` rather than `VARCHAR` for
    /// `value`, because one torture row is 5000 characters and utf8mb4
    /// charges four bytes each against the row limit.
    pub fn mysql_sql(&self) -> String {
        let mut out = String::from(
            "DROP VIEW IF EXISTS recent_orders;\n\
             DROP TABLE IF EXISTS events;\n\
             DROP TABLE IF EXISTS orders;\n\
             DROP TABLE IF EXISTS users;\n\
             DROP TABLE IF EXISTS torture;\n\
             CREATE TABLE users (id INT UNSIGNED PRIMARY KEY, \
             name VARCHAR(128) NOT NULL, email VARCHAR(128) NOT NULL, \
             company VARCHAR(128) NOT NULL, created_at DATETIME NOT NULL);\n\
             CREATE TABLE orders (id INT UNSIGNED PRIMARY KEY, \
             user_id INT UNSIGNED NOT NULL, amount DECIMAL(38,18) NOT NULL, \
             currency VARCHAR(8) NOT NULL, status VARCHAR(16) NOT NULL, \
             note VARCHAR(128) NULL, created_at DATETIME NOT NULL, \
             KEY orders_user_id_idx (user_id), \
             CONSTRAINT orders_user_fk FOREIGN KEY (user_id) REFERENCES users(id));\n\
             CREATE TABLE events (id INT UNSIGNED PRIMARY KEY, \
             user_id INT UNSIGNED NOT NULL, kind VARCHAR(16) NOT NULL, \
             ts DATETIME NOT NULL, KEY events_user_id_idx (user_id), \
             CONSTRAINT events_user_fk FOREIGN KEY (user_id) REFERENCES users(id));\n\
             CREATE TABLE torture (name VARCHAR(64) PRIMARY KEY, value TEXT NOT NULL);\n",
        );
        for c in self.users.chunks(1000) {
            out.push_str("INSERT INTO users VALUES ");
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
        for c in self.orders.chunks(1000) {
            out.push_str("INSERT INTO orders VALUES ");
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
        for c in self.events.chunks(2000) {
            out.push_str("INSERT INTO events VALUES ");
            let vals: Vec<String> = c
                .iter()
                .map(|e| format!("({},{},'{}','{}')", e.id, e.user_id, e.kind, e.ts))
                .collect();
            out.push_str(&vals.join(","));
            out.push_str(";\n");
        }
        out.push_str("INSERT INTO torture VALUES ");
        let vals: Vec<String> = torture_rows()
            .iter()
            .map(|(k, v)| format!("('{k}','{}')", sq(v)))
            .collect();
        out.push_str(&vals.join(","));
        out.push_str(";\n");
        out.push_str("CREATE VIEW recent_orders AS SELECT id, user_id, amount FROM orders;\n");
        out
    }

    pub fn clickhouse_sql(&self) -> String {
        let mut out = String::from(
            "CREATE DATABASE IF NOT EXISTS adit_dev;\n\
             DROP VIEW IF EXISTS adit_dev.recent_orders;\n\
             DROP TABLE IF EXISTS adit_dev.order_counts;\n\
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
        out.push_str(
            "CREATE VIEW adit_dev.recent_orders AS \
             SELECT id, user_id, amount FROM adit_dev.orders;\n\
             CREATE MATERIALIZED VIEW adit_dev.order_counts \
             ENGINE = SummingMergeTree ORDER BY user_id POPULATE AS \
             SELECT user_id, count() AS orders FROM adit_dev.orders GROUP BY user_id;\n",
        );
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

    /// The dialects disagree, and getting it wrong stores a different
    /// string in one engine — which looks like a cell-model bug rather
    /// than a seeding bug, and is much harder to find from that end.
    #[test]
    fn postgres_quotes_differently_from_the_other_two() {
        // a quote doubles rather than taking a backslash
        assert_eq!(pq(r"it's"), r"it''s");
        // and a backslash is an ordinary character, left alone
        assert_eq!(pq(r"a\b"), r"a\b");
        assert_ne!(pq(r"it's"), sq(r"it's"));
    }

    /// Every engine must be given the same logical rows, and the one
    /// value that most easily diverges is the decimal.
    #[test]
    fn all_three_dialects_write_the_same_values() {
        let d = generate(5, 5, 5);
        let sqls = [d.clickhouse_sql(), d.postgres_sql(), d.mysql_sql()];
        for o in &d.orders {
            for (engine, sql) in ["clickhouse", "postgres", "mysql"].iter().zip(&sqls) {
                assert!(
                    sql.contains(&o.amount),
                    "{engine} is missing the exact amount {}",
                    o.amount
                );
            }
        }
        // and the same scale, so the three render identically
        for sql in &sqls {
            assert!(
                sql.contains("(38,18)"),
                "a differing decimal scale would make the engines disagree"
            );
        }
    }
}

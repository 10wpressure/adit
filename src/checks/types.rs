//! Every common type, read back as the server writes it.
//!
//! Cells used to come out as the text `<unsupported>` for `int2`, `real`,
//! `oid`, arrays, `bytea`, `interval`, `inet`, `time` and `money` on
//! Postgres and for `TIME` and `GEOMETRY` on MySQL: a string that reads as
//! data. The catalog's own columns are `int2` and `oid`, which is how it
//! was found.
//!
//! The oracle is the server: each value is selected next to its own text
//! form (`::text`, `CAST(… AS CHAR)`), so an expected string written by
//! hand cannot be wrong the same way the decoder is. Where adit writes a
//! value differently on purpose — bytes as `0x…`, arrays as JSON, a
//! timestamp as it always has — the expectation is the exact string, and
//! the reason is beside it.

use super::dev_config;
use crate::query::{self, Args, Format, Source};
use anyhow::{Result, ensure};

enum Expect {
    /// what the server's text cast of the same expression says
    Server,
    /// this exact string
    Is(&'static str),
    /// a type adit cannot read: JSON null, and a caveat naming it
    Unreadable,
}
use Expect::{Is, Server, Unreadable};

const PG: &[(&str, Expect)] = &[
    ("1::int2", Server),
    ("(-32768)::int2", Server),
    ("1.1::float4", Server),
    ("'NaN'::float4", Server),
    ("'-Infinity'::float8", Server),
    ("1e20::float8", Server),
    ("0.00001::float8", Server),
    ("'pg_class'::regclass::oid", Server),
    // a reg* type is its oid: the name needs a catalog lookup per value
    ("'pg_class'::regclass", Is("1259")),
    ("1::int4", Server),
    ("9007199254740993::int8", Server),
    ("true", Server),
    ("'a'::\"char\"", Server),
    ("'abc'::name", Server),
    ("'x'::xml", Server),
    ("'12:34:56.789'::time", Server),
    ("'12:34:56+03'::timetz", Server),
    ("'00:00:00-05:30'::timetz", Server),
    ("'1 year 2 mons 3 days 04:05:06.5'::interval", Server),
    ("'-1 days +02:00:00'::interval", Server),
    ("'1 day -02:00:00'::interval", Server),
    ("'0'::interval", Server),
    ("'-14 mons'::interval", Server),
    ("'10.0.0.1/8'::inet", Server),
    ("'1.2.3.4/32'::cidr", Server),
    // inet's ::text always adds the prefix; its plain output, which this
    // matches, leaves a single host's off
    ("'10.0.0.1'::inet", Is("10.0.0.1")),
    ("'::1'::inet", Is("::1")),
    ("'08:00:2b:01:02:03'::macaddr", Server),
    ("B'101'::bit(3)", Server),
    ("B'1'::varbit", Server),
    ("1.50::numeric", Server),
    ("'-0.0005'::numeric", Server),
    // past the 28 digits `Decimal` held
    (
        "'1234567890123456789012345678901234567890.5'::numeric",
        Server,
    ),
    ("'NaN'::numeric", Server),
    ("'2026-01-01'::date", Server),
    // Dates span a wider range than timestamps. PostgreSQL has no year 0.
    ("'300000-01-01'::date", Server),
    ("'0044-03-15 BC'::date", Server),
    ("'infinity'::timestamp", Server),
    ("'[1,5)'::int4range", Server),
    ("'empty'::int4range", Server),
    ("'(,3]'::int4range", Server),
    ("'[2026-01-01,2026-02-01)'::tsrange", Server),
    ("'(1,2)'::point", Server),
    ("'0/16B3748'::pg_lsn", Server),
    ("'00000000-0000-0000-0000-000000000001'::uuid", Server),
    // bytes as MySQL writes them, not as \x
    ("'\\xdead'::bytea", Is("0xDEAD")),
    // the server writes its locale's currency sign; the value has none
    ("12.5::money", Is("12.50")),
    ("'-0.05'::money", Is("-0.05")),
    // arrays are JSON, as ClickHouse's are: numbers bare up to 32 bits,
    // 64-bit integers and decimals as strings, NULL as null
    ("ARRAY[1,NULL,3]::int4[]", Is("[1,null,3]")),
    ("ARRAY[]::int4[]", Is("[]")),
    ("ARRAY[[1,2],[3,4]]", Is("[[1,2],[3,4]]")),
    ("ARRAY['a',NULL,'x\"y']", Is(r#"["a",null,"x\"y"]"#)),
    ("ARRAY[10000000000]::int8[]", Is(r#"["10000000000"]"#)),
    ("ARRAY[1.5,NULL]::numeric[]", Is(r#"["1.5",null]"#)),
    ("ARRAY[true,false]", Is("[true,false]")),
    ("ARRAY[1.5::float8, 'NaN']", Is(r#"[1.5,"NaN"]"#)),
    ("ARRAY['2026-01-01'::date]", Is(r#"["2026-01-01"]"#)),
    // what adit wrote before this check existed, kept on purpose: a
    // timestamp's fraction in groups of three digits, timestamptz as RFC 3339 in
    // UTC, json compacted with its keys in order
    (
        "'2026-01-01 12:00:00.5'::timestamp",
        Is("2026-01-01 12:00:00.500"),
    ),
    (
        "'1999-12-31 23:59:59.999999'::timestamp",
        Is("1999-12-31 23:59:59.999999"),
    ),
    ("'262142-12-31'::timestamp", Is("+262142-12-31 00:00:00")),
    ("'262143-01-01'::timestamp", Unreadable),
    ("'-infinity'::timestamptz", Server),
    (
        "'2000-01-01 00:00:00.000010+00'::timestamptz",
        Is("2000-01-01T00:00:00.000010+00:00"),
    ),
    (
        "'2026-01-01 12:00:00+03'::timestamptz",
        Is("2026-01-01T09:00:00+00:00"),
    ),
    ("'{\"b\":1,\"a\":[1,2]}'::jsonb", Is(r#"{"a":[1,2],"b":1}"#)),
    ("'{\"b\":1,\"a\":2}'::json", Is(r#"{"a":2,"b":1}"#)),
    ("ARRAY['a','b']", Is(r#"["a","b"]"#)),
    ("'a b'::tsvector", Unreadable),
    ("ROW(1, 'a')", Unreadable),
];

const MY: &[(&str, Expect)] = &[
    ("CAST('12:34:56' AS TIME)", Server),
    ("CAST('-838:59:59' AS TIME)", Server),
    ("CAST('100:00:00' AS TIME)", Server),
    ("CAST('01:02:03' AS TIME)", Server),
    ("CAST('-00:00:01' AS TIME)", Server),
    // the column's precision is not in the metadata sqlx gives, so the
    // fraction is written without its trailing zeros, as Postgres's is
    ("CAST('12:34:56.5' AS TIME(3))", Is("12:34:56.5")),
    // the server's own bytes: a 4-byte SRID, then WKB
    (
        "ST_GeomFromText('POINT(1 2)')",
        Is("0x000000000101000000000000000000F03F0000000000000040"),
    ),
    ("x'DEAD'", Is("0xDEAD")),
    ("CAST(2026 AS YEAR)", Server),
    ("CAST(1.5 AS FLOAT)", Server),
    ("CAST(1.25 AS DECIMAL(5,2))", Server),
    // past the 28 digits `rust_decimal` holds, which rounded them: the
    // widest MySQL has, and the shapes rounding gets wrong
    (
        "CAST('12345678901234567890.123456789012345678' AS DECIMAL(38,18))",
        Server,
    ),
    (
        "CAST('-12345678901234567890123456789012345.123456789012345678901234567891' AS DECIMAL(65,30))",
        Server,
    ),
    (
        "CAST('0.000000000000000000000000000001' AS DECIMAL(65,30))",
        Server,
    ),
    // money is summed: the server types an aggregate itself, not a cast
    (
        "(SELECT SUM(x) FROM (SELECT CAST('12345678901234567890123456789012345.123456789012345678901234567891' AS DECIMAL(65,30)) AS x) AS t)",
        Server,
    ),
    (
        "(SELECT AVG(x) FROM (SELECT 1 AS x UNION ALL SELECT 2) AS t)",
        Server,
    ),
    ("CAST(18446744073709551615 AS UNSIGNED)", Server),
    ("CAST('2026-01-01' AS DATE)", Server),
    ("CAST('2026-01-01 12:00:00' AS DATETIME)", Server),
    (
        "CAST('2026-01-01 01:02:03.5' AS DATETIME(6))",
        Is("2026-01-01 01:02:03.500"),
    ),
    ("CAST('2026-01-01 01:02:03.000010' AS DATETIME(6))", Server),
    // compacted, as it always has been and as Postgres's is
    ("JSON_OBJECT('a', 1)", Is(r#"{"a":1}"#)),
    ("'text'", Server),
];

/// Surveyed rather than fixed: `ClickHouse` sends text, so it had no gap.
/// Kept here so a change to how it is read is caught all the same.
const CH: &[(&str, Expect)] = &[
    ("toInt16(1)", Is("1")),
    ("toFloat32(1.5)", Is("1.5")),
    ("[1, 2]", Is("[1,2]")),
    ("[NULL, 'a']", Is(r#"[null,"a"]"#)),
    ("toIPv4('1.2.3.4')", Is("1.2.3.4")),
    ("toIPv6('::1')", Is("::1")),
    ("(1, 'a')", Is(r#"[1,"a"]"#)),
    ("map('k', 1)", Is(r#"{"k":1}"#)),
    ("toDecimal64(1.25, 2)", Is("1.25")),
    (
        "toDecimal128('-1234567890123456789.1234567890123456789', 19)",
        Is("-1234567890123456789.1234567890123456789"),
    ),
    (
        "toDecimal256('1234567890123456789012345678901234567890.123456789012345678901234567891', 30)",
        Is("1234567890123456789012345678901234567890.123456789012345678901234567891"),
    ),
    ("toUInt64(18446744073709551615)", Is("18446744073709551615")),
    (
        "toDateTime64('2026-01-01 00:00:00.123', 3)",
        Is("2026-01-01 00:00:00.123"),
    ),
    ("toFixedString('ab', 2)", Is("ab")),
];

fn sql(engine: &str, cases: &[(&str, Expect)]) -> String {
    let cols: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(i, (e, _))| match engine {
            "pg-dev" => format!("{e} AS v{i}, ({e})::text AS t{i}"),
            "my-dev" => format!("{e} AS v{i}, CAST({e} AS CHAR) AS t{i}"),
            _ => format!("{e} AS v{i}, '' AS t{i}"),
        })
        .collect();
    format!("SELECT {}", cols.join(", "))
}

fn run(profile: &str, sql: String, allow_writes: bool) -> Args {
    Args {
        demo: false,
        profile: Some(profile.into()),
        database: None,
        timeout: adit::db::QUERY_TIMEOUT,
        format: Format::Json,
        sql: Source::Literal(sql),
        allow_writes,
        groups: Vec::new(),
        mode: crate::query::Mode::Single,
    }
}

/// One value that cannot be read does not take the readable ones in its
/// column with it: a timestamp outside the supported range, beside one inside it.
async fn mixed() -> Result<()> {
    let sql = "SELECT t FROM (VALUES ('2026-01-01'::timestamp), ('290000-01-01'::timestamp)) v(t)";
    let out = query::execute(dev_config(), run("pg-dev", sql.into(), false)).await;
    let v: serde_json::Value = serde_json::from_str(&out.data)?;
    ensure!(
        v["rows"][0][0] == "2026-01-01 00:00:00" && v["rows"][1][0].is_null(),
        "a column with one unreadable value read as {}",
        v["rows"]
    );
    let caveats = v["caveats"].to_string();
    ensure!(
        caveats.contains("1 value of t"),
        "the unreadable value is not named: {caveats}"
    );
    Ok(())
}

/// The kinds a built-in type never has: an enum, which is its label, and
/// a domain, which is its base type — and arrays of each, which are read
/// by the element's kind rather than the header's OID. Made on the dev
/// stack for the check, and dropped again.
async fn custom() -> Result<()> {
    let ddl = [
        "DROP TYPE IF EXISTS adit_mood",
        "DROP DOMAIN IF EXISTS adit_pos",
        "CREATE TYPE adit_mood AS ENUM ('ok', 'sad')",
        "CREATE DOMAIN adit_pos AS int CHECK (VALUE > 0)",
    ];
    for sql in ddl {
        let out = query::execute(dev_config(), run("pg-dev", sql.into(), true)).await;
        ensure!(
            out.code == query::OK,
            "{sql}: exited {}: {}",
            out.code,
            out.data
        );
    }
    let sql = "SELECT 'ok'::adit_mood, ARRAY['ok', 'sad']::adit_mood[], 5::adit_pos, ARRAY[5]::adit_pos[]";
    let out = query::execute(dev_config(), run("pg-dev", sql.into(), false)).await;
    for sql in ["DROP TYPE adit_mood", "DROP DOMAIN adit_pos"] {
        let _ = query::execute(dev_config(), run("pg-dev", sql.into(), true)).await;
    }
    let v: serde_json::Value = serde_json::from_str(&out.data)?;
    ensure!(
        v["rows"][0] == serde_json::json!(["ok", r#"["ok","sad"]"#, "5", "[5]"]),
        "an enum, its array, a domain and its array read as {}",
        v["rows"][0]
    );
    Ok(())
}

pub async fn types() -> Result<String> {
    mixed().await?;
    custom().await?;
    let mut seen = 0;
    for (profile, cases) in [("pg-dev", PG), ("my-dev", MY), ("ch-dev", CH)] {
        let out = query::execute(dev_config(), run(profile, sql(profile, cases), false)).await;
        ensure!(
            out.code == query::OK,
            "{profile}: exited {}: {}",
            out.code,
            out.data
        );
        let v: serde_json::Value = serde_json::from_str(&out.data)?;
        let row = &v["rows"][0];
        let caveats = v["caveats"].to_string();
        let mut wrong = Vec::new();
        for (i, (expr, expect)) in cases.iter().enumerate() {
            let got = &row[2 * i];
            let ok = match expect {
                Server => got == &row[2 * i + 1],
                Is(s) => got == s,
                Unreadable => got.is_null() && caveats.contains(&format!("v{i} (")),
            };
            if !ok {
                let want = match expect {
                    Server => row[2 * i + 1].to_string(),
                    Is(s) => format!("{s:?}"),
                    Unreadable => "null and a caveat".into(),
                };
                wrong.push(format!("{expr}: {got} where {want}"));
            }
            seen += 1;
        }
        // the readable ones must not be reported as unreadable too
        let expected_caveats = cases
            .iter()
            .filter(|(_, e)| matches!(e, Unreadable))
            .count();
        let got_caveats = v["caveats"].as_array().map_or(0, Vec::len);
        if got_caveats != expected_caveats {
            wrong.push(format!(
                "{got_caveats} caveats for {expected_caveats} unreadable columns: {caveats}"
            ));
        }
        ensure!(wrong.is_empty(), "{profile}:\n    {}", wrong.join("\n    "));
    }
    Ok(format!(
        "{seen} values on three engines read as the server writes them, or as documented; enums, domains and their arrays; an unreadable value is null and named, and only it"
    ))
}

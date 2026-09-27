-- Type coverage for adapter/cell-model testing.
CREATE DATABASE IF NOT EXISTS adit_dev;

CREATE TABLE IF NOT EXISTS adit_dev.types_mixed (
    id      UInt32,
    name    String,
    ratio   Float64,
    amount  Decimal(18, 4),
    ts      DateTime,
    d       Date,
    flag    Bool,
    tags    Array(String),
    maybe   Nullable(Int64),
    uid     UUID,
    m       Map(String, UInt8),
    t       Tuple(UInt8, String)
) ENGINE = MergeTree ORDER BY id;

INSERT INTO adit_dev.types_mixed VALUES
 (1,'alpha', 1.5, 123.4567,  '2026-01-02 03:04:05','2026-01-02', true,  ['a','b'], NULL, generateUUIDv4(), map('k',1), tuple(1,'x')),
 (2,'beta', -0.25, 9999.0001,'2026-02-03 04:05:06','2026-02-03', false, [],        42,   generateUUIDv4(), map(),      tuple(2,'y'));

-- Precision boundaries. A client that parses these through f64 loses data;
-- see docs/ARCHITECTURE.md on output_format_json_quote_decimals.
CREATE TABLE IF NOT EXISTS adit_dev.types_precision (
    big   Int64,
    huge  UInt64,
    money Decimal(38, 18),
    f     Float64
) ENGINE = MergeTree ORDER BY big;

INSERT INTO adit_dev.types_precision VALUES
 (9223372036854775807, 18446744073709551615, 123456789.123456789012345678, 0.1);

-- Enough rows to exercise paging and virtualised rendering.
CREATE TABLE IF NOT EXISTS adit_dev.wide_rows ENGINE = MergeTree ORDER BY n AS
SELECT number AS n, toString(number) AS s, number / 7 AS ratio
FROM numbers(200000);

-- Disposable target for the write-refusal probes in `adit --readonly-check`.
-- One unconstrained column, so an INSERT can only fail for the reason under
-- test, and TRUNCATE is a safe reset.
CREATE TABLE IF NOT EXISTS adit_dev.write_probe (id Int64) ENGINE = MergeTree ORDER BY id;

-- Least-privilege identity. The read-only checks run as `adit` (which can
-- write) to prove the client-side guard refuses; they run as `adit_ro` to
-- prove a restricted identity can still cancel its own query.
CREATE USER IF NOT EXISTS adit_ro IDENTIFIED WITH plaintext_password BY 'adit';
GRANT SELECT ON adit_dev.* TO adit_ro;
GRANT SELECT ON system.* TO adit_ro;
GRANT KILL QUERY ON *.* TO adit_ro;

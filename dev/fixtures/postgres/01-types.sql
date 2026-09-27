-- Type coverage for adapter/cell-model testing.
CREATE TABLE types_mixed (
    id      integer PRIMARY KEY,
    name    text,
    ratio   double precision,
    amount  numeric(18, 4),
    ts      timestamptz,
    d       date,
    flag    boolean,
    tags    text[],
    payload jsonb,
    maybe   bigint,
    uid     uuid DEFAULT gen_random_uuid()
);

INSERT INTO types_mixed (id,name,ratio,amount,ts,d,flag,tags,payload,maybe) VALUES
 (1,'alpha', 1.5, 123.4567,  '2026-01-02 03:04:05+00','2026-01-02', true,  ARRAY['a','b'], '{"k":1}', NULL),
 (2,'beta', -0.25, 9999.0001,'2026-02-03 04:05:06+00','2026-02-03', false, ARRAY[]::text[], '[]',     42);

CREATE TABLE types_precision (
    big   bigint,
    huge  numeric(20,0),
    money numeric(38, 18),
    f     double precision
);

INSERT INTO types_precision VALUES
 (9223372036854775807, 18446744073709551615, 123456789.123456789012345678, 0.1);

-- Postgres is the only target with schemas; exercise the 3-level catalog.
CREATE SCHEMA reporting;
CREATE TABLE reporting.daily AS SELECT g AS n, g * 1.5 AS v FROM generate_series(1, 1000) g;

-- Disposable target for the write-refusal probes in `adit --readonly-check`.
-- No primary key, so an INSERT can only fail for the reason under test.
CREATE TABLE write_probe (id BIGINT);

CREATE ROLE adit_ro LOGIN PASSWORD 'adit';
GRANT CONNECT ON DATABASE adit_dev TO adit_ro;
GRANT USAGE ON SCHEMA public, reporting TO adit_ro;
GRANT SELECT ON ALL TABLES IN SCHEMA public, reporting TO adit_ro;

-- Type coverage for adapter/cell-model testing.
USE adit_dev;

CREATE TABLE types_mixed (
    id      INT UNSIGNED PRIMARY KEY,
    name    VARCHAR(64),
    ratio   DOUBLE,
    amount  DECIMAL(18, 4),
    ts      DATETIME,
    d       DATE,
    flag    BOOLEAN,
    payload JSON,
    maybe   BIGINT NULL,
    blob_c  VARBINARY(16)
);

INSERT INTO types_mixed VALUES
 (1,'alpha', 1.5, 123.4567,  '2026-01-02 03:04:05','2026-01-02', TRUE,  '{"k":1}', NULL, X'DEADBEEF'),
 (2,'beta', -0.25, 9999.0001,'2026-02-03 04:05:06','2026-02-03', FALSE, '[]',      42,   X'00');

CREATE TABLE types_precision (
    big   BIGINT,
    huge  BIGINT UNSIGNED,
    money DECIMAL(38, 18),
    f     DOUBLE
);

INSERT INTO types_precision VALUES
 (9223372036854775807, 18446744073709551615, 123456789.123456789012345678, 0.1);

-- Disposable target for the write-refusal probes in `adit --readonly-check`.
-- No primary key, so an INSERT can only fail for the reason under test.
CREATE TABLE write_probe (id BIGINT);

-- Read-only test user: proves enforcement without relying on client-side SET.
CREATE USER IF NOT EXISTS 'adit_ro'@'%' IDENTIFIED BY 'adit';
GRANT SELECT ON adit_dev.* TO 'adit_ro'@'%';
FLUSH PRIVILEGES;

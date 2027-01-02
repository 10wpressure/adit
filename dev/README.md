# Local database fixtures

Use these disposable Docker databases for development and regression
tests. Run all commands from the repository root. You need Docker Compose
and mise for the full suite.

```sh
mise run up
mise run ps
mise run run
mise run down
```

`mise run run` starts the TUI with [fixture profiles](xdg/adit/config.toml).
The profile file grants write access for tests. Keep it separate from
your personal config. To inspect the fixtures with the CLI, set
`XDG_CONFIG_HOME` for just that command.

```sh
XDG_CONFIG_HOME="$PWD/dev/xdg" cargo run -- tables -p pg-dev --schema public
XDG_CONFIG_HOME="$PWD/dev/xdg" cargo run -- query -p pg-dev 'select count(*) from reporting.daily'
```

## Services

[Compose](compose.yaml) binds the ports to `127.0.0.1`. Each service uses
the database `adit_dev`, username `adit` and password `adit`. Keep these
credentials local to the fixtures.

| Engine | Host port | Notes |
| --- | --- | --- |
| ClickHouse | 18123 | HTTP endpoint used by Adit |
| ClickHouse | 19000 | Native protocol for `clickhouse client` |
| PostgreSQL | 15432 | Includes a separate `reporting` schema |
| MySQL | 13306 | Requires encrypted transport |
| MariaDB | 13307 | Optional `mariadb` Compose profile |

MySQL uses a self-signed certificate. The fixture URL sets
`ssl-mode=REQUIRED` to exercise encryption without identity verification.
Binary logging and `log_bin_trust_function_creators` allow the routine
tests to create functions and triggers.

## Checks

**Run write probes and seed commands only against the disposable stack.**
They attempt inserts, DDL and transaction changes. The seed binary drops
and recreates generated tables. Use the mise tasks to select fixture
profiles and start the required services.

| Command | Coverage |
| --- | --- |
| `mise run check` | Formatting, Clippy and tests without database servers |
| `mise run smoke` | Start the main stack, seed data and run the database checks |
| `mise run mariadb-check` | Start MariaDB and run the ignored `mariadb_` tests |
| `mise run redis-check` | Run the Redis ACL test in its own container |
| `mise run full-check` | Run all four in sequence |
| `mise run readonly-check` | Exercise write refusals and positive controls on the main stack |
| `mise run dump` | Print a sample catalog and query using the ClickHouse profile |

The smoke suite checks precision (`--dump --expect-precision`), cancellation
(`--cancel-check`), write guards (`--readonly-check`), connection reuse
(`--switch-check`), bounded results (`--stream-check`), metadata
(`--structure-check`, `--index-check`), CLI behavior (`--query-check`),
SQLite file access (`--sqlite-check`) and value conversion
(`--cross-engine-check`). See [mise.toml](../mise.toml) for the exact commands.

MariaDB coverage includes deadlines, compound statement splitting,
read-only preflight, writable transactions and foreign keys. Stop the
optional service separately after testing.

```sh
docker compose -f dev/compose.yaml --profile mariadb stop mariadb
```

Run `mise run redis-check` to exercise
both Redis commands with synthetic data and a restricted ACL. This test
starts its own Redis 7.4 container on a random loopback port, checks
server refusals with redis-cli and removes the container on exit.

## Data and reset

The main services load [fixtures](fixtures/) when their data directories
are empty. `types_mixed` covers types and nulls, `types_precision` covers
large integers and decimals, and `wide_rows` and `reporting.daily` exercise
rendering. The write checks use `write_probe`, a separate `adit_ro`
identity and writable controls.

An interrupted probe can leave `adit_ro_probe` behind. If the next check
reports `stray-tables`, or after editing initialization SQL, use
`mise run reset`. **This removes the main stack's containers and volumes
and starts fresh databases.**

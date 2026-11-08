# dev

Throwaway local databases for development. Not deployment — `adit` is a
client, there is nothing to deploy. These exist so spikes and tests have
something real to talk to.

```sh
cd dev
docker compose up -d          # start
docker compose ps             # health
docker compose down -v        # stop and delete data
```

## Endpoints

Host ports are offset into the 1xxxx range so they can never collide with a
real local install or a tunnelled production port.

| Engine | Host port | Notes |
| --- | --- | --- |
| ClickHouse | `18123` | **HTTP** — the official Rust crate speaks this |
| ClickHouse | `19000` | native TCP — `clickhouse client --port 19000` |
| MySQL | `13306` | `require_secure_transport=ON` |
| MariaDB | `13307` | optional `mariadb` Compose profile |
| PostgreSQL | `15432` | |

Credentials are `adit` / `adit`, database `adit_dev`, throughout. They are
deliberately trivial: nothing here is private, and no real credential should
ever appear in this directory.

## Why MySQL is configured awkwardly on purpose

`--require_secure_transport=ON` plus MySQL's auto-generated self-signed
certificate reproduces the production condition: TLS is mandatory, but the
certificate is rejected outright by Rust and Go TLS stacks as
non-standards-compliant. That combination is what forces the config to
express *TLS on, verification off* as a distinct option rather than a vague
`ssl = true`.

Finding that out locally is much cheaper than finding it out against a
production replica.

## MariaDB regression checks

`mise run mariadb-check` starts the optional MariaDB 11.4 container and runs
the ignored `mariadb_` tests. They cover initial and pooled deadlines,
CLI read-only refusal and allowed writes, compound escape attempts, block
splitting and ordinary transaction rollback. Default `cargo test` and
`mise run smoke` do not require this container.

The splitter test uses the native driver; the adapter tests also exercise
`adit query`. MariaDB read-only queries must pass the server's `EXPLAIN`
parser before execution, since its prepared compound commands can commit
and change the session's access mode. These checks use MariaDB 11.4.

Stop the optional container with
`docker compose -f dev/compose.yaml --profile mariadb stop mariadb` from
the repository root.

## Fixtures

Each engine seeds on first start from `fixtures/<engine>/`:

- **`types_mixed`** — decimals, timestamps, dates, booleans, arrays, JSON,
  NULLs, UUIDs, and (ClickHouse) Map and Tuple. Type-rendering coverage for
  the cell model.
- **`types_precision`** — `i64::MAX`, `u64::MAX` and `Decimal(38,18)`. These
  exist to catch precision loss: a client that routes decimals through `f64`
  turns `123456789.123456789012345678` into `123456789.1234568`.
- **`wide_rows`** / **`reporting.daily`** — enough rows to exercise paging and
  virtualised rendering.
- **`write_probe`** — one unconstrained `BIGINT` column on all three engines.
  The write-refusal probes aim here, so a refused `INSERT` can only have been
  refused for the reason under test.
- **read-only identities** (`adit_ro`) on all three engines, so read-only
  enforcement can be tested against real server-side permissions rather than
  a client-side `SET` that leaks under concurrency. The ClickHouse one also
  holds `KILL QUERY`, which is what proves a least-privilege identity can stop
  its own query without an administrator credential.

`adit --readonly-check` (or `mise run readonly-check`) exercises all of this.
It writes only to `write_probe` and cleans up after itself, but it is still a
write-refusal probe: never point it at anything but this stack. If a run is
interrupted mid-way it can leave an `adit_ro_probe` table behind, which the
next run reports as `stray-tables`; `mise run reset` clears it.

PostgreSQL also gets a `reporting` schema — it is the only target engine with
a three-level catalog, so the tree model needs it.

Fixtures only run on an empty volume. After editing them: `docker compose
down -v && docker compose up -d`.

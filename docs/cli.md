# CLI reference

Use `adit profiles` to discover connections, `tables` and `describe` to
inspect a schema, then `query` to run SQL. These commands work without
a terminal. The [profile example](getting-started.md#try-a-temporary-profile) creates a
disposable SQLite profile named `shop`. To try another query, insert it
before the closing `)`. Server examples require separate profiles.

## Built-in demo

`adit query --demo 'select count(*) from orders'` opens the same read-only
SQLite database as the interactive `adit --demo`. It builds the database
in the cache on first use and skips config and credential lookup.
The usual output, file, timeout and batch options apply. Combining
`--demo` with `-p`, `-g`, `--database` or `--allow-writes` exits with code 3.

## Profiles and access

Adit reads `$XDG_CONFIG_HOME/adit/config.toml`, normally
`~/.config/adit/config.toml`. On macOS it can also read a legacy config
under `~/Library/Application Support/adit`. See the
[profile examples](config.example.toml) for the SQL engines and [Redis inspection](#redis-inspection) for Redis.

```sh
adit profiles
adit tables -p shop
adit describe -p shop orders
adit query -p shop 'select id, total from orders order by id limit 2'
```

`profiles` reads the config locally. It lists names, groups, backends,
read-only settings and production markers. It omits connection URLs,
usernames and passwords. `tables` and `describe` require `-p`. For `query`,
`-p` overrides `default_profile`. Specify it explicitly in automation.

Use `-g NAME` to limit a run to profiles in a group. Repeat the flag to
include additional groups. An unknown group or a profile outside the scope
gives exit code 3 before connecting. For example, after assigning
`group = "dev"` to a PostgreSQL profile named `pg-dev`, run
`adit tables -g dev -p pg-dev --schema public`.

Catalog commands use read-only access. By default, `query` requests
read-only access even on a writable profile. To enable writes, both of
these conditions must hold.

1. Pass `--allow-writes` to `query`.
2. The profile must allow writes, either through `read_only = false` or
   through an inherited `default_access = "read-write"`. A read-only
   group overrides both.

If the profile still requires read-only access, Adit explains why on stderr.
`production = true` marks a connection in the UI. For agent access, use
restricted database credentials and a read-only group. See [Security](../SECURITY.md).

## Redis inspection

Redis inspection requires Adit 0.2.0+ or a build from `master`. Check
`adit redis --help` before adding a profile. Older releases, including
the desktop client, may reject the entire config if it contains
`backend = "redis"`. Use a separate `XDG_CONFIG_HOME` if you still run
an older release.

```toml
[profiles.cache]
backend = "redis"
url = "redis://127.0.0.1:6379"
user = "reader"
password_command = "gopass show -o redis/reader"
# Enable only if this identity may see all key names on the instance.
# redis_allow_scan = true
```

`adit profiles` lists Redis profiles as read-only. SQL commands and
interactive clients skip them. Use a standalone instance on loopback or
a trusted tunnel. The connection uses plain TCP without TLS. Supply
`redis://HOST:PORT` without a path, credentials or query string. Use
the usual profile secret sources and a named Redis ACL user with a password.
Omit the config `database` field. Each command requires `-p` and `--db`,
supports repeated `-g`, authenticates once and sends `SELECT` on a fresh
connection. A failed selection stops the command.

### Inspect one key

```sh
adit redis inspect -p cache --db 0 prefix:greeting
```

The JSON includes `profile`, `db`, `state`, `type`, `pttl_ms`, `length` and
`truncated`. A present key has a remaining lifetime in milliseconds
or `-1` for a persistent key. A missing key has `-2`. An empty string
has state `present`, length 0 and preview `""`. Adit rechecks type and
lifetime. If a key disappears during inspection (`expired`, including
deletion) or changes type (`changed`), it drops the preview. Changes
between reads can still go undetected.

- Strings return up to 4096 bytes in `preview`. Pass `--offset N` with
  `next_offset` for the next part, until it is null. Lengths are bytes.
- Hashes report the field count. With Redis 7.4 or newer,
  [HSCAN NOVALUES](https://redis.io/docs/latest/commands/hscan/) returns
  one page of names. Adit reads their byte lengths with `HSTRLEN`.
  Resume with `--cursor N` from `next_cursor`. If the server rejects the
  syntax, `fields_available` is false and the count is still shown.
  Adit never fetches hash values.
- Lists, sets, sorted sets and streams report their element count only.
  Other types return `unsupported: true` with a null length.
- Names and previews are strings when valid UTF-8 without NUL, otherwise
  `{"base64":"..."}`. Pass `--key-base64 DATA` instead of a positional
  key for binary names, or `--` before a key starting with a dash.

### Scan one page

Enable `redis_allow_scan = true` only after checking the [access
requirements](../SECURITY.md#redis-access). Then run

```sh
adit redis scan -p cache --db 0 --match 'prefix:*' --cursor 0
```

Adit sends one [SCAN](https://redis.io/docs/latest/commands/scan/) and
returns `keys` without reading values. Keep the same server, identity,
DB and pattern. Pass the decimal string `cursor` unchanged until it is
`"0"` and `complete` is true. An empty page can have a nonzero cursor.
Both scan modes remove duplicates within a page. Names may repeat
between pages (`possibly_duplicate`). Neither command gives a snapshot.

### Limits and failures

`--count` is a hint from 1 to 64 (default 64) for SCAN and HSCAN.
Adit caps replies at 64 KiB per invocation including protocol overhead
and limits JSON to 128 KiB. On `redis:limit`, no partial page is emitted.
Retry the **input** cursor returned in the error with `--count` set to
`count_hint`. If count 1 still overflows, stop. Some collections arrive
in one reply regardless of the hint.

`--timeout SECONDS` covers the whole operation including credential
lookup (default 30). Cancellation closes the connection without retry.
Exit 0 represents an observed state, including missing or changed keys.
Refusal, invalid responses, limits and timeout exit 1. Connection,
authentication and config errors exit 2. Usage errors exit 3. Ctrl+C
exits 130. Treat arguments, output and key names as sensitive.

## Inspecting a schema

`tables` returns a `tables` array with names, database, schema, object
kind, partition count and a `readable` hint. Engines that cannot check
permissions during listing return `true` for that hint. PostgreSQL
partitions appear as a count on the parent. Filter with `--schema` on PostgreSQL.

Check `truncated` even for filtered listings. Adit omits entries when a
name or qualifier exceeds 65,536 bytes or cannot be read intact. An identifier
of exactly 65,536 bytes fits. A literal `…[truncated]` in a name is valid.
Row and byte limits can also shorten a listing. Exactly 10,000 entries can
be complete.

Partial listings exit 0, set `truncated` to `true` in JSON and warn on
stderr in both JSON and CSV modes. A missing entry in a partial list does
not establish that the object is absent.

`describe` accepts a table name or a qualified name such as `public.orders`.
JSON includes columns and indexes. CSV includes columns only. If any requested
metadata was cut or unreadable, `describe` fails with exit 1.

`adit describe -p shop orders --foreign-keys` returns JSON with `qualifier`,
`table` and an array of outgoing `foreign_keys`. Each key has a `name`,
`source` and `referenced` relations, and `columns` in constraint order.
Each column pair has a `source` and a `referenced` name. An empty array
means no outgoing keys were visible.

- MySQL and MariaDB identify a relation by `database` and `table`.
- PostgreSQL also returns `schema`. Use `--schema` for a literal table
  name containing a dot.
- SQLite uses the file's database qualifier (usually `main`). A key name
  such as `sqlite:0` is the table's local pragma ID and can change after
  rebuilding it. An omitted target list uses parent primary key order.
  Unresolved pairs fail the command.
- ClickHouse returns `adit:unsupported`.

### Selecting a database

For PostgreSQL, MySQL, MariaDB and ClickHouse, `--database NAME` selects
a database for this invocation of `tables`, `describe` or `query`, including
a batch. Credentials and access rules still come from the profile.
Failure to open the selected database gives exit code 2.

```sh
adit query -p pg-dev --database postgres 'select current_database()'
adit describe -p pg-dev --database adit_dev --schema public types_precision
```

SQLite profiles point to existing files. For catalog commands,
`--database main` selects the main database inside the file. SQLite
`query` rejects `--database`. Use a separate profile for another file.

## Running SQL

Pass one statement as an argument, read a file with `--file PATH`, or
read stdin with `--file -`. Use stdin for SQL that should stay out of the
process list. Keep sensitive literals out of shell history.
With a valid profile, Adit rejects empty or comment-only SQL with exit
code 3 before connecting.

```sh
adit query -p shop 'select count(*) as n from orders'
printf '%s\n' 'select id, total from orders order by id' | adit query -p shop --timeout 90 -f csv --file -
```

`--timeout` sets the deadline per statement in whole seconds from 1 to
2,147,483. The default is 30 seconds. For a single query with the default
timeout, PostgreSQL and MySQL (including MariaDB) count pool checkout
and read-only setup against that same budget. Cancellation and rollback
can take additional time. A custom timeout also changes the
server limit on remote engines. MySQL applies its limit to read-only
SELECT statements outside stored programs. A client timeout can leave
the outcome of a remote operation unknown. Check the database before
retrying a write.

## Reading JSON results

The default format is JSON. For the sample count above, `rows` is
`[["2"]]` and `row_count` is `1`. Each row is an array in the order of
`columns`, whose entries have `name` and `type`. Match by position when
column names repeat.

| Field | How to interpret it |
| --- | --- |
| `row_count` | Number of retained rows |
| `truncated` | Adit omitted rows after reaching a limit |
| `truncated_cells` | Zero-based `[row, column]` positions containing shortened values |
| `unreadable_cells` | Positions where decoding failed and Adit returned `null` |
| `cancelled` | Execution stopped early |
| `cancel_error` | Diagnostic when cancellation could not be confirmed |
| `caveats` | Warnings about the result, including invalid UTF-8 |

For a single read-only JSON query, `--require-complete` rejects incomplete
results with exit 1 and an `adit:incomplete` error without rows. This includes
data loss, cancellation and unconfirmed cancellation. SQL NULL is valid.
The flag supports `--file` and `--demo` and rejects CSV, batches and
`--allow-writes`. Limits stay unchanged. No query is retried.

```sh
adit query --demo --require-complete 'select count(*) from orders'
```

By default a successful exit can still yield a partial result. For a single query,
a script that requires complete data can check the exit status and then
validate the result with `jq`.

```sh
result=$(adit query -p shop 'select count(*) as n from orders') &&
  printf '%s\n' "$result" | jq -e '
    .truncated == false and .cancelled == false and
    .truncated_cells == [] and .unreadable_cells == [] and
    .caveats == [] and .cancel_error == null'
```

Query results retain up to 10,000 rows. The text budgets are 16 MiB per
result, 1 MiB per row and 64 KiB per cell. The last row and truncation
markers can push the total over budget. When a query omits rows, the
warning names the row or byte limit it reached. CSV uses the same limits.
For larger reads, select fewer columns or query bounded ranges using a
stable key.

Adit writes non-null cell values as strings, including decimal and
integer values. A JSON `null` outside `unreadable_cells` means SQL NULL.
The string `"NULL"` and the empty string `""` remain distinct. Cast an
unreadable column to text to inspect it. Binary values use `0x…`.
ClickHouse strings containing invalid UTF-8 show replacement characters.
Use `hex()` to retrieve the bytes exactly.

`-f csv` writes a header and rows to stdout. SQL NULL and the string
`NULL` can look identical in CSV. Adit warns on stderr when a query
contains SQL NULL or has other caveats.

## Exporting SQLite to CSV

Use `adit export` for one read-only SQLite query to a **new** local file.
It accepts `-p`, `-g`, `--demo`, `--timeout`, SQL text and `--file PATH` or
`--file -`. There is no batch, write, overwrite or resume mode.

```sh
adit export --demo --output orders.csv 'select * from orders order by id'
```

The header is included even for zero rows. Decode CSV quoting first, then
interpret a field containing exactly `\N` as SQL NULL. Each literal backslash
in text or headers is doubled. BLOBs use `0x` followed by hex. SQLite REAL
is floating point. Keep exact decimal strings as TEXT. Treat exported
values as untrusted data when importing into spreadsheet applications.

The export streams past the normal row cap. A value over 64 KiB (after
hex formatting for BLOBs), an encoded record over 1 MiB, a file over 128 MiB
or invalid UTF-8 fails the export. These limits bound CSV processing.
SQLite can allocate additional memory while executing and decoding rows.

Adit writes a private temporary file beside the destination. The statement
timeout also covers writing and syncing. Once complete, Adit creates the
destination using a hard link. Choose a filesystem supporting hard links.
On success stdout contains a JSON `row_count` excluding the header.
Before publication, a handled failure removes the staging file. A hard kill
can leave it behind. If stdout fails or a signal arrives during publication,
check the destination before retrying. Adit never retries the query.

## Batches

```sh
adit query -p shop --batch --file - <<'SQL'
select count(*) from orders;
select id, total from orders order by id limit 2;
SQL
```

`--batch` requires JSON and at least one statement. Adit resolves credentials
once and writes a single JSON document as statements finish. Wait for the
closing object before parsing. The `statements` array contains each statement's
`sql` and either its result fields or an `error`. Treat the output as sensitive
if the input contains literals.

- After a server SQL error, Adit attempts the next statement.
- After a client timeout or lost connection, remaining statements receive
  `adit:not-run`. The `failed` count includes errors and skipped statements.
  Any failure gives exit code 1.
- Closing the output pipe can leave the batch running. Use an interrupt
  to request cancellation.

A batch has no implicit transaction. On writable PostgreSQL, MySQL,
MariaDB and SQLite profiles, explicit transactions can span statements
on the same connection. Closing it rolls back an open transaction.
ClickHouse sends separate HTTP requests.

The splitter handles quoted strings, comments, PostgreSQL dollar quoting,
SQLite triggers and MySQL/MariaDB compound statements. For ambiguous
stored program bodies, wrap the body in `BEGIN … END`. Multiple statements
without `--batch` are refused.

## Errors and exit codes

| Exit | Meaning | Example codes |
| --- | --- | --- |
| 0 | Success | Inspect result completeness separately |
| 1 | Statement, catalog operation or output failed | SQLSTATE, engine code, `adit:not-found`, `adit:unsupported`, `adit:not-run` |
| 2 | Config, credentials or connection failed | `adit:config`, `adit:gpg-blocked` |
| 3 | Invalid usage | `adit:usage` |
| 128 + signal | Interrupted | 130 for SIGINT, 143 for SIGTERM |

If stdout closes or a flush fails, Adit reports the output error on stderr
and exits with 1. The statement may already have run. Adit never retries it
on an output failure.

Adit writes diagnostics to stderr. In JSON mode, failures after argument
parsing also produce an `error` object on stdout with `code`, `message`,
`detail` and `hint`. The code, detail and hint can be null. Invalid command
lines can fail with stderr alone. Check the exit code before reading stdout.
For `adit:gpg-blocked`, check the credential helper's access to its GPG agent.

## Engine-specific SQL

- **ClickHouse** uses `JSONCompactEachRowWithNamesAndTypes` internally.
  Omit the SQL `FORMAT` clause or use that exact format. Choose the CLI
  output with `-f json` or `-f csv`. Adit reserves
  `http_write_exception_in_output_format` for error reporting. A single
  encoded record over 16 MiB fails the query before cell truncation.
  Select fewer columns or shorten large values in SQL.
- **MariaDB** uses the MySQL backend. Read-only statements must pass a
  server-side `EXPLAIN` preflight. This excludes `SHOW`, `SET`, `CALL`
  and compound commands. Use the catalog commands for inspection.
- **MySQL** can reject preparation of statements such as `HELP` and
  stored routine definitions. Adit retries error 1295 using the text
  protocol only on writable connections.

# Architecture

Adit has three entry points into the same database adapters. The CLI
executes a command and exits. The terminal UI keeps connections, query
tabs and results alive across interactions. The optional macOS GUI
keeps one worksheet set per registry connection key. A PostgreSQL profile
uses its original key for the default database and opens other databases
on demand through the same read-only registry. Each set owns its catalog,
tabs and one reusable table preview. Switching changes which set is visible.
The set that issued a request always receives its reply. A worksheet
owns its editor, including selection and undo history. [Tab](../src/bin/adit-gui/tabs.rs)
keeps the live request ID and cancellation token separate from the
displayed SQL, status and grid. Only a matching reply can update them.
Closing a tab or replacing a preview cancels its pending request and
discards any late reply.

[Desktop completion](../src/bin/adit-gui/completion.rs) uses the terminal
editor's SQL context and ranking. Tabs on one connection share a lazy
catalog and serialize metadata lookups on the worker. Reloading the catalog
or reconnecting replaces that cache, so pending requests can only populate
the old one. GPUI checks focus, caret and document revision before display.

Desktop draft retention is opt-in. [Store](../src/bin/adit-gui/drafts.rs)
holds an exclusive directory lock across atomic snapshot replacements.
Each absolute config path has its own store. After connecting, the desktop
matches profile names and fingerprints of resolved targets, including the
actual PostgreSQL database. Credential helpers run only during connection. A save merges connected sheets with unopened entries.
Only editor text and tab numbers are serialized under each key. Restoration
does not start a query. A second instance or a failed load leaves the
existing file untouched.

For a worksheet query, [Grid](../src/bin/adit-gui/grid.rs) sorts an index
of retained rows and scrolls the existing table. Selection, SQL NULL and
cell warnings use source coordinates. Copy follows the displayed order.

The desktop preview and terminal Browse share identifier quoting, server
ordering and lookahead handling in [db/page.rs](../src/db/page.rs).
The desktop requests 201 rows and displays at most 200. Only preview
headers can request a server sort. A successful fetch replaces the
grid, applied order, range and SQL together. On failure or cancellation
the previous result stays visible. If the first query fails, generated
SQL is still available to copy or edit. Desktop previews can use a declared
primary key to break ties. Neither workflow requests a total count.
PostgreSQL previews use the Browse argument encoder for an optional
cell filter. Values stay separate from generated SQL. Only genuine SQL
NULL produces IS NULL. Changing a filter resets the offset.

For terminal Browse, `Db::prepare_page` checks the read-only PostgreSQL
target, validates the two sort slots and encodes the offset and optional
equality value. SQL placeholders and the displayed bindings come from
the same argument list. `Db::fetch_page` checks the target again and
returns at most 25 rows with matching cell metadata. Forward paging
requires explicit ordering and a retained extra row. A retention limit
can leave the next page unknown.

Each Browse tab keeps its draft, cursor, submitted settings and last
successful page. The worker receives a shared, immutable `PgPage` and
returns a `PageResult` or an error. A reply must match the connection
generation, stable tab ID and current request ID. Only a successful
reply replaces the grid and its settings together. A rejected filter
reopens in the same field, even if the tab was parked.

## Code map

| Area | Responsibility |
| --- | --- |
| [main.rs](../src/main.rs) | Dispatch commands, startup options, signals and diagnostics |
| [query.rs](../src/query.rs) | Parse query arguments, run statements and serialize results |
| [catalog_cli.rs](../src/catalog_cli.rs) | Project profiles and catalog metadata into JSON or CSV |
| [output.rs](../src/output.rs) | Encode CSV and report result limits and decoding warnings across clients |
| [db/error.rs](../src/db/error.rs) | Format server errors and full error chains with resolved secrets removed |
| [batch.rs](../src/batch.rs) | Split SQL by dialect and locate statement ranges in the editor |
| [config.rs](../src/config.rs) and [config_edit.rs](../src/config_edit.rs) | Validate settings, resolve secrets and edit profiles |
| [conn.rs](../src/conn.rs) | Select access, open and reuse connections, track generations |
| [db/](../src/db/) | Dispatch through `Db`, implement adapters and manage sessions |
| [ui/](../src/ui/) | Handle terminal input, render state and route asynchronous replies |
| [adit-gui/](../src/bin/adit-gui/) | Run the macOS app and route work to the originating worksheet |
| [checks/](../src/checks/) | Exercise adapters against [disposable fixtures](../dev/README.md) |

## From a command to a result

1. The CLI loads `Config` and applies the group scope before resolving
   credentials. `profiles` can finish at this point. A query selects a
   profile and uses its backend to split the input.
2. `Registry` resolves access and chooses a connection key. PostgreSQL
   binds a connection to one database, so opening another database on
   the same profile creates a distinct entry. MySQL and MariaDB share
   an adapter.
3. The selected profile resolves its sources. A `Db` constructor opens
   the adapter and verifies the requested read-only guard. Failure to
   verify prevents the connection from entering the registry.
4. The adapter streams positional rows into a `QueryResult`. The CLI
   serializes the result or a structured error. The terminal renders
   retained rows and routes completion to the tab that started the work.

`adit query --demo` uses the [TUI demo](../src/demo.rs) directly. It skips
profile selection and uses the same SQL validation and result handling as
other SQLite queries.

`Db` is an enum over the four adapters. Adding an engine requires handling
its connection, metadata, access, cancellation and session behavior.
PostgreSQL, MySQL and SQLite use SQLx. ClickHouse uses HTTP. Keep
engine-specific quoting and type conversion inside the adapter. Treat
catalog names as untrusted input when constructing SQL.

## Read-only enforcement

`adit query` imposes a read-only default even on writable profiles.
`--allow-writes` removes that restriction while preserving the configured
access policy. In the TUI, a session choice can override a profile default.
The run-wide lock and read-only groups take precedence over that choice.

| Adapter | Mechanism | Why it matters |
| --- | --- | --- |
| PostgreSQL | Start a read-only transaction for each statement and fetch the backend PID inside it | The first query fixes transaction access before user SQL executes |
| MySQL | Reapply session read-only mode and open a transaction before every statement | DDL can commit a transaction implicitly, and pooled session settings can change |
| MariaDB | Apply the MySQL guard and prepare an `EXPLAIN` preflight | Compound statements can change transaction state internally |
| ClickHouse | Send `readonly=2` on each request and check the effective setting | HTTP requests are independent. Level 2 permits the output settings needed for decimal precision |
| SQLite | Open the existing main file read-only and set `PRAGMA query_only` on each connection | Startup reads back the pragma. The main file handle remains read-only if SQL clears the pragma |

Engine settings supplement database permissions. See the [security
policy](../SECURITY.md) for deployment guidance. The write-refusal checks
use a writable fixture identity and a positive control so that a missing
table or a permission error cannot stand in for the expected rejection.
The SQLite diagnostic clears the pragma on a disposable database to
exercise the file handle independently.

SQLx normally sends prepared statements on MySQL. For error 1295,
the writable path retries via `raw_sql` on the same connection. Read-only
execution propagates the error. A text-protocol retry could otherwise
allow transaction control that the prepared path refused.

## Session ownership

The registry shares a connection open between concurrent callers. It
creates a ticket under the lock, resolves credentials and connects outside
the lock, then checks the ticket against the current profile and access
before committing the entry. Closing an entry removes it under the lock
before awaiting shutdown.

A CLI batch owns a `Session`. The writable TUI stores a `SessionState`
behind an asynchronous mutex per SQL connection. PostgreSQL, MySQL and
SQLite pin a pool connection so explicit transactions span statements.
Catalog queries use separate connections. A dropped pinned connection is
detached and closed to avoid returning an open transaction or a table
lock to the pool.

Writable TUI sessions stay open across tab and profile switches. The
five-minute idle sweep skips them even after a commit. The UI displays
`shared session` because the client cannot reliably infer every transaction
boundary from arbitrary SQL.

A server SQL error allows the next batch statement to run. For example,
a PostgreSQL transaction may need an explicit rollback. The writable
session caches its backend PID during setup so it can issue that rollback
without a preliminary query inside the failed transaction.

Once a statement has started, loss of a reliable response invalidates the
session. The batch emits `adit:not-run` for subsequent statements. The TUI
requires a disconnect and reopen. ClickHouse uses the same decision about
continuing a batch with no pinned connection. A cancellation response
cannot tell the caller whether an earlier write committed.

## Deadlines and cancellation

Each statement gets a client deadline. In a shared session, time spent
acquiring the session lock and opening the connection consumes that budget.
Remote engines also receive a timeout.

| Backend | Deadline setting | Cancellation target |
| --- | --- | --- |
| PostgreSQL | `statement_timeout` | `pg_cancel_backend` with the registered PID |
| MySQL | `max_execution_time` for eligible reads | `KILL QUERY` by connection ID |
| MariaDB | `max_statement_time` in seconds | `KILL QUERY` by connection ID |
| ClickHouse | Per-request execution limit | `KILL QUERY … SYNC` by query ID |
| SQLite | VM progress handler | Cancellation token checked during execution |

Some poolers reject `statement_timeout` during PostgreSQL startup. Adit
sets it when reading the backend PID. For read-only queries both happen
inside the transaction, so the timeout follows the query and rolls back
with it. Writable sessions set their default once and require a stable
backend across statements.

The ClickHouse adapter closes the response before requesting a kill.
Otherwise a server blocked writing to a full socket can keep the
synchronous kill waiting. The control request has its own deadline.
SQLite lock waits or blocking I/O can delay a progress callback. The
adapter waits for the worker to release the handle and reports an
unconfirmed stop if it cannot verify completion.

On TUI exit, query cancellation and pool shutdown each get a two-second
grace period. Pools close concurrently. The terminal is restored before
reporting connections that exceeded the shutdown deadline.

## Result fidelity and memory

`QueryResult` keeps column names and types separately from rows.
Positional cells preserve duplicate names. The adapters record unreadable
and shortened cells by row and column. The [JSON contract](cli.md#reading-json-results)
exposes both sets so callers can distinguish decoding failures from SQL NULL.

`Budget::accept` checks the total retained byte count before accepting
the next row. It truncates long cells on UTF-8 boundaries and replaces
cells beyond the row budget with a marker. The final row and truncation
markers can take the total past the threshold. Driver buffers, column
metadata and serialization also consume memory.

At a limit, read-only adapters stop retaining results and attempt to stop
outstanding work. Errors in unread rows can go unseen. Writable PostgreSQL
and MySQL statements drain remaining rows so a write with `RETURNING`
can finish. The CLI streams a batch one statement at a time into a single
JSON document.

### ClickHouse transport

[clickhouse.rs](../src/db/clickhouse.rs) uses `fetch_bytes` with
`JSONCompactEachRowWithNamesAndTypes`. The first two lines give names
and types, followed by positional rows. This works for arbitrary SQL
whose return type is unknown at compile time.

A clean HTTP end terminates the last JSON record even without a newline.
An empty body is valid for commands. A result with no rows still needs
both header records. An incomplete header or invalid record fails the
statement and stops the batch. Cancellation and result limits can stop
the reader before it sees the end. Each column must have one type and
one cell per row. Width errors give counts without cell values.

ClickHouse 25.8 can encode a late exception as a one-cell JSON array,
indistinguishable from a log entry. Adit sets
`http_write_exception_in_output_format=0` and rejects overrides in
`SETTINGS`. The driver reports exceptions outside JSON. If the 25.8
marker and message arrive separately, Adit handles the frame across reads.

The reader scans each incoming chunk for LF and buffers one record at
a time. It rejects a header or row over 16 MiB of encoded bytes excluding
LF, even if the record never ends. This limit applies before JSON parsing.
Decoded values and driver buffers can still raise peak memory above it.

- Disable client compression for this text stream. Escape literal `?`
  as `??` before passing SQL through the client's placeholder parser.
- Set `output_format_json_quote_decimals=1` and request quoted 64-bit
  integers. Parsing an unquoted decimal through `f64` can round
  `123456789.123456789012345678` to `123456789.1234568`.
- For SQL containing `FORMAT`, use the server's `formatQuery` to check
  the output clause before executing the original statement. Reject an
  incompatible format so an undecodable response cannot appear empty.

## Terminal state

Catalog entries belong to a profile. Asynchronous replies carry an
origin and connection generation. A reconnect invalidates replies
from the older generation. A query also targets a stable tab identity
so reusing a tab number cannot redirect an old result.

Opening a table from the tree, picker or Browse activates its existing
connection. The registry verifies the exact pool and clears its idle timer
under one short lock. The UI then restores the connection’s current tab
and access badge. The same switch sequence orders these choices and
asynchronous opens, so a late open cannot change the active connection.

A terminal tab pairs `Content` with a `Grid`. SQL owns the editor and
the original generated text. Browse owns the applied page, draft and
pending request. Grid replacement leaves the tab ID and content intact.
Connection closure, access changes and target replacement expire both
live and parked Browse tabs. An expired tab retains its ID with no
editor, database target, rows or filter values. A profile replacement
also invalidates replies for its secondary PostgreSQL databases.

The disk cache can draw a previous catalog while a refresh runs.
Cached entries never initiate a connection. A changed target invalidates
the old listing. User favorites and hidden entries live separately.
See [local state](../SECURITY.md#local-state) for paths.

The editor uses edtui. Adit handles bracketed paste as one edit and
shares statement ranges with the CLI splitter for Alt+Enter.
[leader.rs](../src/ui/leader.rs) drives both the shortcut menu and
dispatch. The renderer computes column widths once per result and
lays out only visible columns. The [performance tests](../src/ui/tests/performance.rs)
cover wide grids and redraws after a keystroke.

## Credentials and errors

Adit embeds [config.example.toml](config.example.toml) in the binary.
The Unix loader checks ownership and write permissions before accepting
a config that can execute commands. Unknown keys fail validation. Parse
errors identify the location without echoing the line.

Each credential field has one source. Helpers run via `sh -c` with
stdin closed, a 60-second timeout and a 64 KiB stdout limit. Adit uses
stderr to recognize GPG access errors. Helper failures report the reason
or exit status without echoing the command or either stream.

URL redaction removes user information and sensitive parameters.
Connection errors are scrubbed before formatting, preserving the server
code. `KNOWN_SECRETS` retains resolved values for the process lifetime
so [ServerError](../src/db/error.rs) can scrub later errors and reconnect
failures. The free-text pass skips secrets shorter than four characters.
It cannot protect arbitrary SQL, result cells or exported files.

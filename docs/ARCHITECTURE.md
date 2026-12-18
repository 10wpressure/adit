# Architecture

Why adit is shaped the way it is, and what was measured rather than
assumed. Every claim here about a database's behaviour was checked against
a real server — the `--*-check` subcommands are those checks, and they run
in `mise run smoke`. `.github/workflows/ci.yml` lists the same ones, and a
test keeps the two lists equal, but it runs only once there is a remote:
until then smoke and the pre-commit hook are the gates that actually run.

## Scope

adit began as ClickHouse only — one active query, a lazy catalog, a modal
editor and a bounded result preview on ratatui, crossterm, edtui and Tokio —
and kept that rule for abstraction: a shared shape is extracted when a second
implementation needs it, not before. It now has four engines: ClickHouse over
its official HTTP client, PostgreSQL and MySQL through sqlx, and SQLite
through sqlx for local files. They meet in one `Db` enum rather than a trait
object or a plugin registry, so adding an engine is an enum arm and the match
arms the compiler then asks for.

## ClickHouse transport and dynamic results

Resolved by spike, 2026-09-26, against ClickHouse 26.9.2.8 with
`clickhouse` 0.15.2. Keep the official client.

**Transport is HTTP.** The official client speaks `http://host:8123`. Native
TCP 9000 is what the CLI and the Go clients use; it is not this client's
path. Config must not assume 9000 for this engine, and ClickHouse TLS is
ordinary HTTPS. Check that the server exposes an HTTPS endpoint before
connecting over TLS.

**The typed Row API is unusable here.** `Row` requires
`const COLUMN_NAMES: &'static [&'static str]`. Editor SQL has no compile-time
shape. Use `fetch_bytes("JSONCompactEachRowWithNamesAndTypes")`, which yields
line 1 = names, line 2 = declared types, then positional rows. Verified across
queries of unrelated shape through one code path.

**Compression must be None for text formats.** The client defaults to LZ4 and
`fetch_bytes` with a JSON format then fails with
`Decompression("incorrect magic number")`.

**`output_format_json_quote_decimals=1` is mandatory.** Without it `Decimal`
arrives as a bare JSON number and parses as `f64`. Measured:
`123456789.123456789012345678` returned as `123456789.1234568` — 18
significant digits silently truncated to 16. With the option it arrives as a
string and is exact. 64-bit integers are quoted by default; quote them
explicitly anyway. Consequence: `Decimal` must never round-trip through
`f64` in the cell model.

**Escape `?` before submitting.** The client parses `?` as a bind placeholder
and rejects `SELECT 'what? really?'` with `unbound query argument` before it
reaches the server. We never use the bind API, so every `?` in editor text is
literal: replace `?` with `??`, the crate's documented escape. Verified,
including user text that already contains `??`.

**Verified contract behaviour.** Empty results still emit names and types
(`rows=0`). Duplicate names cannot collide positionally — ClickHouse rejects
duplicate aliases outright and disambiguates join columns to `id`, `b.id`.
Complex types report faithfully: `Map(String, UInt8)`, `Tuple(UInt8, String)`,
`Array(UInt8)`. Trailing semicolons and leading comments are accepted.
Late errors surface as stream errors and are distinguishable from clean
completion.

**Explicit output FORMAT.** Adit asks ClickHouse's `formatQuery` to parse
statements containing the word `FORMAT`. It checks the output clause in
the formatted SQL before sending the original statement. Only
`JSONCompactEachRowWithNamesAndTypes` is compatible with the result parser.
A rejected statement was never sent, so a batch can continue.

Rejected: `klickhouse` (dynamic values, but 274k downloads against 13.7M and a
second protocol implementation to trust) and hand-rolled HTTP (no advantage
now that `fetch_bytes` covers the dynamic case).

## Backends

An `enum Db`, not `Box<dyn Adapter>`. The set of engines is closed to this
binary, so adding one will not compile until every match arm handles it —
worth more here than extensibility nobody is asking for. A trait becomes the
right answer only if out-of-tree backends ever do.

Engine differences live in `Capabilities` so no UI code branches on engine.
Postgres has schemas. All four backends support statement cancellation.
Postgres, MySQL and ClickHouse send a cancellation request to the server.
SQLite interrupts its local VM through a progress handler.

The enum earned itself on the third backend: adding `MySql` failed to
compile until every match arm handled it, and one had been missed.

Rendering must agree across engines for the same logical value. MySQL sends
`BOOLEAN` as `TINYINT(1)`, so an integer probe wins and prints `1`/`0` where
the others print `true`/`false`; the declared type name is checked first to
keep them consistent. Expect more of these as backends grow — the shared
fixture exists to surface them.

The backends are shaped very differently, which is the reason for
building two before abstracting. ClickHouse streams text over HTTP and is
parsed by hand; sqlx returns typed rows with runtime metadata and is
converted cell by cell. A trait guessed from the first would have fitted the
second badly.

Note for sqlx 0.9: `sqlx::query` accepts only `&'static str`, deliberately,
to make accidental injection hard. A SQL client is entirely dynamic SQL, so
it uses `AssertSqlSafe` with the user's own editor buffer.

## Catalog and cells

A catalog node is data: stable opaque ID, kind and label. Fetch children lazily
through the driver service, with loading/error/retry states. Do not store a
loader closure in every node. Parameterize filters and quote generated
identifiers; labels are untrusted database data.

The UI renders a tree without assuming a fixed depth. A fake tree can exercise
PostgreSQL-shaped database/schema/table levels without implementing PostgreSQL.
Later, changing a PostgreSQL database requires a new database-bound connection.

Rows are positional cells with column metadata. Prefer a display representation
of NULL, text and bytes over a universal database value enum. Preserve exact
integers, Decimal text, timestamp precision and timezone information. Distinguish
NULL from empty string. Escape arbitrary bytes and terminal controls visibly;
never interpret database content as terminal commands. Nested values need a
bounded display representation, not a new cross-engine type system.

## Responsive IO and bounded results

The event loop owns UI state; database IO, catalog requests and credential
commands run outside rendering. Tokio tasks send events through a bounded
channel. Process only a bounded event/byte budget per frame so input remains
responsive. A bounded channel alone does not limit retained rows or driver
buffers.

Initial preview defaults: 10,000 rows, 16 MiB of retained cell data and 1 MiB
per decoded row. Bound decompressed input/chunks too, and record allocations
inside the chosen driver that precede application limits. On the first limit,
stop collection and display truncation. Render only visible cells from the
retained preview. Disk spooling, unlimited result collection and automatic
OFFSET rewriting are deferred. Do not silently rerun SQL for paging or
reconnect recovery.

All four engines read rows as they arrive and stop collecting at the first
limit. The sqlx ones used to collect the whole result first, and a result a
hundred times the cap took a hundred times the memory (`--stream-check`
compares the peak memory of a process given twice the cap with one given a
hundred times it). At the cap, SQLite drops the row stream and uses the
progress handler to stop any SQLite step still running. Postgres and MySQL
request server cancellation for read-only statements, and ClickHouse closes
the response and requests a kill. The result is marked truncated, and an
error in unread rows may go unseen. Writable statements on Postgres or MySQL
are read to the end without retaining more rows. A write inside `WITH …
RETURNING` commits only when the statement ends, and abandoning it was
measured to lose the whole write.

Each run carries a unique query ID and profile generation. Discard stale query
and catalog events after reconnect/profile switching. Rows followed by an error
remain partial/error; they are not a successful result.

## Cancellation and lifecycle

For remote queries, the cancellation token can stop the client from waiting.
Confirming termination requires a response from the server.
The ClickHouse module uses independent bounded control IO and targets the exact
query ID on the same server/coordinator. Verify own-query permissions using the
same restricted identity. Do not require administrator credentials or broad
cluster-wide KILL privileges.

Expose running, cancelling, cancelled, failed and server-state-unknown states.
Coordinate submission and cancellation, including cancel-before-start and
completion races. An absent process before submission completes is not proof
that a query cannot start later. Bound confirmation attempts and retain query
identity when the outcome is unknown. Define best-effort cleanup on quit and
connection loss without promising that every network failure is cancellable.

On TUI exit, query cancellation and closing pools each get `SHUTDOWN_GRACE`
(2s). Pools close concurrently under one deadline; connections still unclosed
are named on stderr after the terminal is restored.

Postgres sessions start with `statement_timeout`, MySQL sessions with
`max_execution_time` and MariaDB sessions with `max_statement_time` equal
to `QUERY_TIMEOUT` (30s), so the server also has a
deadline when the client disappears. MySQL applies this only to read-only
`SELECT` statements outside stored programs. These are session defaults set
when each connection opens; a user's later `SET` on that connection can override
them. A custom CLI `--timeout` sets the client deadline per statement and
updates the pinned session's server default. ClickHouse receives it as a
request setting.

Test server process disappearance for confirmed cancellation, denied/timeout
cancellation, reconnect races, unreachable hosts, slow consumers and oversized
rows. PostgreSQL and MySQL cancel by connection (`pg_cancel_backend`, `KILL
QUERY`), and `--cancel-check` validates both alongside ClickHouse. Only the
query's own task learns that connection, so each running query is also
registered under its id for `kill`: on quit the pool closes before that task
runs again, its own cancel cannot get a connection, and a Postgres statement
was measured still running after adit exited. The check's exit phases cover
all three engines.

ClickHouse kills by query id with `KILL QUERY … SYNC`, which waits for the
query to stop. A query that has filled the socket of a response nobody reads
is blocked in a write and never stops, so the kill waited until the query's
own 30s deadline, and esc held the screen. Measured: the first chunk read,
the kill started, then nothing. The response is now closed before the kill,
which fails the server's write and ends the query, and the kill is also
bounded by itself (2s). Past that, the cancel reports that the kill was not
confirmed, rather than reporting a clean cancel. `race-finish` aims 40 cancels
a millisecond apart, so that some land mid-stream, and fails any cancel the
server did not confirm.

SQLite installs a progress handler on the executing connection. The handler
checks the query token and deadline inside the VM. After a cancel or timeout,
the adapter waits up to the shutdown grace period for the same worker to release
the handle. Lock waits and blocking I/O can delay that handoff.

## Keys

One grouping mechanism: **space is the leader**, normal-mode only as in vim.
`␣hjkl` (or the arrows) moves between panes over the real layout and `␣⇥`
cycles them; `␣p` opens the config, `␣r` swaps access, `␣c` cancels,
`␣[`/`␣]` step through the query history, `␣f` finds a table on any open
connection, `␣t`, `␣x` and `␣1`–`␣9` open, close and pick a query tab, `␣w`
writes the query to a file, `␣y` copies the last message and `␣q` quits.
Pressing it shows the menu in the hint bar and waits — Zellij's model, a
visible state rather than a race against a timeout. The table in
`ui/leader.rs` is the one source for the bindings and the menu.

Only two global chords are left, because each is needed where the leader
is not:
`^E` runs from any pane in any mode — leaving insert to run a query would
break the core loop — and `^C` quits from anywhere, asking first when a
buffer holds SQL that was typed and is saved nowhere; a second `^C`
answers yes. In insert mode `^N`/`^P` drive completion.

In the editor, `Alt+Enter` uses the CLI batch splitter's source ranges
to run one statement at the cursor or one complete visual selection.

Chords were the first design and were removed, not kept as aliases: **tmux
takes `^B` as its prefix and Zellij takes `^P`, `^T`, `^N`, `^S`, `^O`, `^G`
and `^B`** as mode keys, so they never reached adit inside a multiplexer.
Space is claimed by none of them, and Neovim's terminal forwards it — it
reserves only `^\^N`.

`^W` was the first proposal and would have been the worst choice available:
it is Vim's `'termwinkey'`, the literal prefix in Terminal-Job mode.

A direction with no pane there is a no-op rather than a wrap, because
wrapping turns a miss into a jump across the screen. The bindings and the
menu are generated from one table, so they cannot disagree, and a test
keeps the menu inside eighty columns — a hint bar that is cut off is not a
hint bar.

## Copying

`y` copies the cell, `Y` the row tab-separated, `y` in the catalog the
qualified name (or, on a row that would not open, the whole error), and
`␣y` the last message — an error you cannot copy is an
error you retype into a bug report by hand.

What is copied is the **stored** value, never the escaped form that is
drawn. That is the whole reason cells are sanitised at render time rather
than on the way in. If the retention budget cut the cell, the confirmation
says so, because handing over a prefix silently is the same lie as showing
one.

The native clipboard, not OSC52. OSC52 would also work over SSH but fails
silently where the terminal does not support it or strips it, and a copy
that claims success while doing nothing is worse than one that reports
failure. Worth adding as a fallback when adit is actually used over SSH.

Nothing a server returns reaches the clipboard on its own; every copy is a
keystroke.

Known gap: there is no column cursor, so the cell `y` copies is the one in
the leftmost visible column, which `h` and `l` move.

## Colour

Widgets ask for meaning — a focused border, a production badge, a writable
connection — never for a colour. `ui::theme::Palette` holds the roles and
returns `Style`, and a test refuses to compile-and-pass if `Color::` appears
anywhere in widget code, because raw colours arrive one at a time and each
is a corner no theme can reach.

The default is terminal ANSI, so adit inherits whatever scheme the terminal
is already right in, including light ones, with no configuration. A few
built-in themes can be named in `[theme]`, and each role can be overridden
there; importing base16/base24 schemes wholesale is not done. The editor's `keyword`, `string`, `number` and `comment` roles feed a small
SQL lexer in `ui::sql`, not syntect. edtui ships syntect and it was already
in the binary, but its highlighter emits `Color::Rgb`, so a syntect theme
paints fixed colours over whatever scheme the terminal is using — and the
editor should not be the one pane that ignores a light terminal. edtui
accepts arbitrary `Highlight` ranges carrying ratatui styles, so the lexer
feeds the palette directly and `syntax-highlighting` is switched off,
taking syntect and nineteen crates out of the tree.

It lexes rather than parses: it has to be right about where a string ends,
not about what the query means. A doubled quote does not end a string, a
block comment crosses lines, and a keyword inside quotes is not a keyword —
which is the lie highlighting exists to avoid.

## Startup cost

`ADIT_TIMING=1` prints two splits to stderr: `connected`, and `first frame`.
They are separate because only the second is ours — connecting is network,
and over a tunnel to a remote database it will dominate.

Release build, this Mac, against `dev/compose.yaml`, five runs per engine
(`mise run timing`):

| engine | connected | first frame | ours |
| --- | --- | --- | --- |
| ClickHouse | 3.6–5.8 ms | 4.8–7.7 ms | 1.2–1.9 ms |
| PostgreSQL | 4.1–9.2 ms | 5.6–10.8 ms | 1.5–1.7 ms |
| MySQL | 2.8–4.7 ms | 4.1–6.0 ms | 1.3–1.4 ms |

Against a 100 ms target, with about thirteen times the
budget spare. These are localhost connections; the `connected` column is the
one that will grow on a real endpoint, which is why it is reported apart.
Measured rather than inherited — no comparison against another tool's
published numbers.

## Connections and switching

Optional `[mouse] enabled = true` adds pane/tab clicks, tree selection and
double-click opening, and tree/result wheel scrolling. Rendering records the
pane and visible tab rectangles; input uses those rectangles and the list's
current viewport offset. A double-click tracks the stable row identity, and
keyboard navigation clears that pending click. Modal overlays and Shift mouse
events are ignored. Mouse capture is off by default and restored on every
terminal exit path, including the temporary hand-off to `$EDITOR`. Changes to
this setting take effect on restart, like the other startup UI settings.

Profiles are opened on first use and kept in a `conn::Registry`. Reconnecting
on every switch is the obvious design and the wrong one: over a VPN it is
slow, and with `password_command` it means a GPG prompt each time. But they
are not kept forever either — a laptop that sleeps with several pools open
wakes with several dead ones — so read-only SQL connections and ClickHouse
connections idle for five minutes are closed and transparently reopened on
next use.

Writable PostgreSQL, MySQL and SQLite TUI queries instead keep one checked-out
SQL connection in the `Db`, shared by all its tabs. PostgreSQL databases have
separate registry entries, so they have separate sessions too. The existing
`SessionState` also serves CLI batches; dropping it detaches and closes its
connection rather than returning a manual transaction or table lock to the
catalog pool. Catalog reads and cancellation still use the pool. A mutex
serializes session executions; the TUI refuses another run while one is active.

The status bar says `shared session`, not a guessed transaction state. sqlx
does not expose the server transaction state for both engines, so writable
sessions are excluded from idle cleanup even after a commit. They end on
explicit close, access/config changes or exit. Close and access changes warn
about losing uncommitted work; a config reload reports that the session ended.
Cancellation or an error without a server answer closes the session and leaves
it lost: later executions are refused until an explicit disconnect and reopen.
Writable session acquisition and execution share one deadline, including time
waiting for the session lock. Cancellation during setup sends no user SQL and
allows a fresh attempt; cancellation after execution starts loses the session.
PostgreSQL and MySQL sessions cache their backend ids during cancellable setup.
For PostgreSQL this also allows `ROLLBACK` after a statement error without first
trying a `SELECT` inside the aborted transaction. Read-only statements still
read the pid inside their guard.

The UI shares the registry behind one lock, and nothing slow happens while it
is held: a password helper may wait a minute on a pinentry, and held across
that it kept every other profile from being switched to, closed or swept. An
open takes a ticket under the lock, runs the helper and the connect outside
it, and commits under it again only if the ticket is still current and the
profile and access it snapshotted are still what the config and session say.
A second request for a connection being opened waits for that open rather
than running the helper again; closing takes the entry out under the lock and
closes it after. Switches can therefore finish out of order, so each carries a
number and only the latest moves the UI or decides what is idle.

Every spawned reply carries the `Generation` it started under, and `apply`
drops replies from a generation the user has left. Without that, a slow
catalog fetch lands in the profile switched *to*, showing one engine's
databases under another's tree — which reads as a rendering glitch rather than
the wrong server.

Catalogs are held one per profile rather than in a shared map. The map this
replaced was keyed by database name alone, and every fixture engine has an
`adit_dev`, so the first switch would have served MySQL's tables under
ClickHouse. Keying by profile makes that unrepresentable rather than something
to remember. The result grid is cleared on switch and, if it somehow outlives
one, labelled with the profile that produced it.

Access is resolved in this order: `--read-only` (or `--demo`) for the
whole run, which nothing loosens; a read-only group; then an explicit `␣r`
choice; then the
profile's own `read_only`, then `default_access`, which is **read-only**.
The wrong default there is a write to the wrong database, and the right one
costs a keystroke to undo.

An explicit `␣r` **holds for the rest of the session**. Choosing read-only
and then opening another database used to hand back a writable connection,
because each profile was resolved from config alone. The one thing a
session choice may not do is silently open a profile marked `production`
that asked to be read-only — that still takes a deliberate `␣r` on the
connection itself, with its confirmation.

`␣r` reopens the active profile at the other access level. It is a swap, not
a flag: the old connection is closed and a new one opened through the same
constructor, so a connection that says read-only is read-only because the
server confirmed it. A swap that cannot establish the guard leaves the old
connection live and says so — the badge never changes on a failed swap.
Tightening is never interrupted; making a `production` profile writable asks
first. `read_only` in config is that profile's default, not a lock.

Switching starts a server-side cancel of the in-flight query, through the
same `cancel_in_flight` used on quit, without waiting for it to finish.
Each connection keeps its own buffers and tabs, a second database
(`profile/database`) as much as a profile: a switch parks the ones you
were in with the connection you left, and takes them back under the same
key. A result that finishes after you left waits in the tab that ran it.
A connection never visited before
starts with the text that was on screen, since running the same query
against another server is something people do on purpose.

**Navigating is the interface.** Every configured connection is a row in
the left pane: move the cursor to one, press `⏎`, it opens; move to
another, press `⏎`, that one opens too, and both stay open. There is no
*switch* verb, and connecting is a side effect of opening a node rather
than a thing you ask for separately.

That shape replaced a modal picker and a pair of chords, and removed them
rather than keeping both: under a tree there is only a cursor, so `^P`,
`^B` and a `switched to X` status had nothing left to mean. The `␣f` picker
that exists now is a different thing: it finds a table on any open
connection and opens it through the tree's own path. `Generation`
is per-profile for the same reason — several connections are live at once,
so one global counter could not say which reply was stale.

`--switch-check` proves the registry end to end against the dev stack: each
profile answers with a catalog only its own engine could produce, a second
acquire returns the same connection rather than reopening, and an idle
read-only connection is closed, reopened fresh and usable. Two of its own assertions had
to be rewritten after they passed on nothing — Postgres `tables()` takes a
schema, not a database, so `adit_dev` returned an empty list that read as a
clean pass; and table names cannot tell the engines apart, because the
fixtures deliberately give Postgres and MySQL the same three.

## Read-only policy and TLS

A single connection or one-time SET is insufficient protection for arbitrary SQL.
Use server-restricted credentials/settings profiles for production and verify
effective policy across query, catalog, control and reconnect paths. Fail closed
when a read-only profile cannot establish enforcement. Client guards against
accidental writes must not be presented as database-enforced permissions.

In a disposable fixture, verify rejection of INSERT, DDL, mutations and attempts
to relax readonly through SET or per-query settings, including concurrent
requests and reconnects. Verify that the restricted identity can cancel its own
query. Never run write-refusal probes against real work databases.

### What is implemented

`read_only = true` in a profile becomes `db::Access::ReadOnly`, and each engine
holds it differently. The mechanisms below were chosen by measurement against
`dev/compose.yaml` — ClickHouse 25.8.33.6, PostgreSQL 17.11, MySQL 8.4.11 —
and `adit --readonly-check` re-runs those measurements.

| engine | guard | scope |
| --- | --- | --- |
| ClickHouse | `readonly=2` as a client setting | every request, including the catalog and `KILL QUERY` |
| PostgreSQL | `START TRANSACTION READ ONLY` | one transaction per statement |
| MySQL | `SET SESSION TRANSACTION READ ONLY` plus a transaction | re-sent before every statement |
| MariaDB | the MySQL guard plus server preparation of `EXPLAIN` | refuses non-explainable control/compound commands before execution |

MariaDB uses `max_statement_time` in seconds on the initial connection and
each pooled connection. The adapter tries it only when MySQL's
`max_execution_time` is specifically an unknown variable; other errors fail
the connection. Its read-only check uses `@@tx_read_only`, including on
servers predating `transaction_read_only`. The EXPLAIN preflight runs inside
the same cancellation and deadline scope as the statement.

Three findings shaped that table:

- ClickHouse `readonly=1` also refuses the *client's own* settings, so
  `output_format_json_quote_decimals` stops arriving and decimals silently lose
  precision. Level 2 accepts settings, refuses every write, and refuses to
  lower itself: `SET readonly=0` and a trailing `SETTINGS readonly=0` both come
  back as code 164. `KILL QUERY` is still permitted, so cancellation survives.
- MySQL DDL **escapes a read-only transaction**. `CREATE TABLE` inside
  `START TRANSACTION READ ONLY` succeeds, because MySQL commits the surrounding
  transaction before running DDL. The session setting is what refuses it, which
  is why MySQL needs both.
- A session setting alone is not enough either, on any engine: it lives on one
  pooled connection, is lost on reconnect, and the user's own SQL can undo it.
  So the session setting is re-sent immediately before every statement, and the
  transaction is opened per statement. This is the leak measured in dblab.

For PostgreSQL the backend pid is read *inside* the transaction on purpose:
once a statement has run, `SET TRANSACTION READ WRITE` is refused, so that one
read closes the last relax path.

Every `Db` constructor asks the server what it actually applied — `readonly`,
`transaction_read_only`, `@@transaction_read_only` — and refuses to return a
read-only connection the server does not confirm. This is why they are all
`async` and fallible even where connecting itself is neither.

Verification used to be a separate `Db::verify_access` that `main::open` was
trusted to call. That held for exactly as long as there was one call site. The
status bar draws its badge from `access()`, so a `Db` built anywhere else would
have claimed a protection nobody established — and the connection registry
is a second construction path, inside the UI, far from `main::open`. The invariant now lives in the constructor, where it cannot be
forgotten. The per-engine `connect` functions stay public and unverified
because `--readonly-check` builds that connection deliberately.

There is deliberately no SQL keyword filter. It would be a text match
presented as a permission, and the task this came from rules it out.

### MySQL statements the server will not prepare

sqlx sends every MySQL statement prepared, and MySQL refuses to prepare a
family of them with 1295 (`ER_UNSUPPORTED_PS`): `CREATE` and `DROP` of a
procedure, function, trigger or event, `BEGIN`, `START TRANSACTION`, `LOCK
TABLES`, `HELP`, `XA` and more. Until that was handled, adit could neither
make nor remove a stored program on MySQL. On a read-write connection such a
statement is sent again as text (`raw_sql`, COM_QUERY), with the same
connection id held for `KILL`, so cancel and timeout stop it as they stop any
other. Three things keep that from widening anything:

- **Only on 1295.** The text protocol runs several statements at once, and the
  write guard and `--batch` both depend on one statement per send. A prepare
  parses the whole text before anything else, and two statements fail that
  with 1064, a syntax error — measured on 8.4 — so a 1295 means the server read
  exactly one, a stored program's body with its `;`s included.
- **Never on a read-only connection.** There 1295 stays the answer, because
  part of what it refuses is `START TRANSACTION READ WRITE`, which as text
  would open a writable transaction inside the read-only one. The session
  setting alone still refuses the `CREATE`s; the measurement was made with the
  guard taken out.
- **No columns from a second prepare.** A result with no rows takes its
  columns from preparing the statement again, which for these would only fail
  again, so it is skipped.

`--query-check` (`routines`) makes, uses and drops all four kinds of stored
program, and asserts each of the three points above with a control;
`--cancel-check` cancels a `LOCK TABLES` that waits on another connection's
lock.

### What `--readonly-check` asserts

Writes are attempted as the *writable* fixture user with `read_only = true`, so
the guard is the only thing that can be refusing them. Each refusal must carry
the engine's own read-only error text, not merely fail: a run that had been
allowed to `DROP` the probe table would otherwise score its own damage as a
pass, because the next `INSERT` fails for a missing table. Alongside that:

- relax-then-write across two statements on one pool, which is where a guard
  applied once per connection leaks;
- eight concurrent writes, more than the pool has connections;
- the two-statement escapes (`COMMIT; INSERT`, and the MySQL variant that also
  clears the session setting), with a control proving the drivers refuse
  `SELECT 1; SELECT 2` even unguarded — otherwise "the batch was refused" only
  means the guard refused the write inside it;
- a forced reconnect: every one of the read-only pool's server-side
  connections is terminated from the read-write connection, and the next write
  must still be refused with the guard's own error. ClickHouse is exempt
  because HTTP has no session to drop, which is the reason its setting rides
  on the client;
- a stray-table sweep, and a write control on a read-write connection;
- cancellation as the restricted identity, asserted from `system.processes`,
  `pg_stat_activity` and `information_schema.processlist` read by that same
  identity. Client-side evidence is not enough here: `Db::kill` returns `Ok`
  for Postgres and MySQL whichever way it goes, and a cancelled read returns
  promptly whether or not the server stopped. Disabling the server-side kill
  turns ClickHouse red on the row count (1→1) and the other two on elapsed
  time (3.8s) — each assertion catches a case the other misses.

Removing the guard now stops the read-only connections opening at all, so the
check reports the refusal and its measured value (`readonly="0"`,
`transaction_read_only="off"`, `@@transaction_read_only="0"`) and exits
non-zero. Reachability is decided once per engine before the phases run:
inside them, a connection that will not open is a result, never a skip. An
earlier version skipped, which turned the failure this whole task is about
into a pass. All three negative controls were run, not reasoned about.

An unconfirmed cancel reaches the status bar through `QueryResult::cancel_error`
rather than `stderr`, which goes nowhere while the TUI owns the screen. A
missing cancel privilege would otherwise be indistinguishable from success.

TLS verification is the default; support custom CAs. An explicit per-profile
skip-verification option needs a visible warning and must never be an automatic
fallback. Verify compatibility against the selected endpoint and driver rather
than generalizing earlier certificate observations.

## Configuration and secrets

Config contains references, never credential values. Resolve only the selected
profile on connect; startup must not invoke secret helpers. Select at most one
source: a `_command` (`password_command = "gopass show -o db/analytics"`),
a `_env` naming a variable, or a literal for the url and user — never for the
password. Two sources for one field is an error when that profile
connects, and a failed source does not fall back to another.

A command is a string run through `sh -c`, so it may use a pipe or `$HOME`;
it is the user's own config, which is why who may write it is checked below.
It runs with stdin closed and off the UI loop, in a process group of its own.
One finite timeout covers its output as well as its exit: a child still
holding a pipe shortly after the shell exits is ended with the group, and
stdout past 64 KiB fails the command. Trailing
`\n`/`\r` are removed; other whitespace is kept, since it may be part of a
password. A command that fails reports its stderr, which is how a sandboxed
GPG is recognised (`adit:gpg-blocked`); its stdout, the secret, is never
printed.

Load command-bearing configuration only from an explicit user config location,
not automatically from the current directory. On Unix reject a config owned
by another user (root aside) or writable by group or others, and the same for
the directory it is in, unless that directory is sticky; a symlink is judged
where it leads. Readable non-secret references alone are not grounds for
rejection: a config others can read is warned about and loaded.

Unknown keys are refused — a misspelled `read_only` used to be ignored and
left a profile writable — naming the line and the key that was probably
meant, never the value. A config that will not parse is reported by line and
column, never by quoting the line, which can hold an inline password.

Redaction is described under **Secrets in errors** below. Query buffers and
history are kept in memory only: a query can hold an inlined credential, and
writing SQL down is a decision with a security shape of its own.

## Interaction and styling

Prove edtui compatibility and the keyboard workflow with fixture data early:
normal/insert/visual modes, multiline paste, Unicode, undo/redo, pane focus,
horizontal navigation and contextual hints. Execute the complete buffer with
an explicit shortcut; Enter retains editor behavior. Esc leaves editor mode;
cancellation has a separate discoverable shortcut. No Neovim-parity promise.

Use a small semantic palette and terminal ANSI defaults. A few built-in
themes ship; importing base16/base24 schemes is not supported. Restore terminal state after error, panic and
quit; handle resize/narrow terminals. Copy is a deliberate user action, never
implicit OSC52 output triggered by database values.

## Result rendering

ratatui's layout solver is superlinear in the number of constraints. Measured
at 160 columns wide with one `Constraint::Min(10)` per result column:

| columns | per frame |
| --- | --- |
| 10 | 27 ms |
| 20 | 206 ms |
| 30 | 808 ms |
| 40 | did not return |

A wide result — `INFORMATION_SCHEMA.COLUMNS` is around forty columns — froze
the application inside a single `draw()`. The event loop was healthy; it
never got back to it. Symptom is indistinguishable from a deadlock: stale
frame, dead input, no way to quit.

Two rules follow, and both are covered by `src/ui/tests/performance.rs`:

1. **Column widths are computed once per result**, not per frame, from
   header and cell content, clamped to 4..40.
2. **Only the columns that fit are laid out**, using `Constraint::Length`.
   Wider results scroll horizontally with `h`/`l` rather than being handed
   to the solver in full.

The regression test renders 10, 40 and 120 columns and fails above 150 ms.

## Local environment and tests

The dev stack, and what runs against it.

**`dev/compose.yaml` is for interactive development.** ClickHouse (HTTP
18123, native 19000), MySQL 13306, PostgreSQL 15432, seeded from
`dev/fixtures/`. Host ports are offset into the 1xxxx range so they cannot
collide with a real local install or a tunnelled production port, and are
published on loopback only, since the credentials are throwaway ones. The
mise tasks that connect read `dev/xdg`, never your own config, and `seed`,
which drops and recreates the stack's tables, is built only with
`--features dev`, so `cargo install` leaves it out. MySQL runs
`require_secure_transport=ON` on purpose, reproducing the production
condition where TLS is mandatory but the server's auto-generated certificate
is rejected by Rust and Go TLS stacks.

**Fast checks use local fixtures without database servers.** `mise run check`
runs formatting, Clippy, unit tests and process tests. The UI tests use an
offline ClickHouse client and SQLite files. Process tests use temporary
configurations, SQLite files and loopback listeners.

`mise run smoke` runs the database checks against `dev/compose.yaml`.
`mise run mariadb-check` starts the optional MariaDB service on port 13307
and runs its ignored regressions. `mise run full-check` runs the fast gates,
smoke and MariaDB checks in sequence. Fixture setup and assertion failures
fail the relevant gate.

Fixtures exist to make specific failures reproducible, not for realism:

- `types_precision` holds `i64::MAX`, `u64::MAX` and `Decimal(38,18)`. A
  client that routes decimals through `f64` turns
  `123456789.123456789012345678` into `123456789.1234568`. That is a test,
  not a footnote.
- `adit_ro` roles on MySQL and PostgreSQL allow read-only enforcement to be
  tested against real server-side permissions, rather than a client-side
  `SET` that leaks under concurrency.
- PostgreSQL's `reporting` schema exercises the three-level catalog; it is
  the only target engine that has one.

Tasks run through `mise` (`mise tasks` to list), which pins Rust 1.99 for
local development. GitHub Actions is configured for fast checks on stable,
an all-features build at the minimum supported Rust version from
`Cargo.toml`, and the Compose checks. Validation runs locally in this
checkout, which has no remote. Throwaway spikes live in the git-ignored
`.scripts/` directory.

## The headless CLI

`adit query`, `adit profiles`, `adit tables` and `adit describe` are the
same engine without a terminal, for scripts and agents. They share the
registry, the verifying constructors and the error type with the TUI, so a
connection is read-only for the same reasons in both.

- **Read-only unless `--allow-writes`**, whatever the profile says, and
  `--allow-writes` lifts only that floor: a read-only group, the profile's
  own `read_only` or `default_access` still win, and stderr says which.
  The catalog commands are always read-only.
- **stdout is data and nothing else**; notes, caveats and failures go to
  stderr. With `-f json`, every failure is also one
  `{"error": {"code", "message", "detail", "hint"}}` object on stdout (under
  `--batch`, each failed statement's entry is that object):
  the server's SQLSTATE or number, or one of adit's own codes —
  `adit:usage`, `adit:config`, `adit:not-found`, `adit:gpg-blocked`,
  `adit:not-run`. Only a
  command line that cannot be parsed is stderr alone, since until it is
  read there is no `-f` to honour.
- **Exit codes** are `0` ok, `1` the query failed, `2` could not connect or
  the config would not load, `3` usage — a bad query and a bad tunnel are
  told apart without parsing a message.
- **`--batch`** resolves the password once. `Db::session` pins a connection
  for PostgreSQL, MySQL/MariaDB and SQLite so an explicit writable transaction
  can span statements. Closing it rolls back any open transaction. ClickHouse
  uses a separate HTTP request per statement without a shared transaction.
  All engines use `SessionState` to decide whether to send the next statement.
  A server SQL error allows the batch to continue. A client timeout or lost
  response marks the session lost and closes any pinned connection. Later
  statements get `adit:not-run` without reaching the server. A ClickHouse
  exception from a cancellation request belongs to the timeout diagnostic.
  It does not establish the outcome of the original request.

  Adit splits statements
  as the engines' own clients do (`batch.rs`), so a trigger's or a
  function's body is never run as statements of its own. MySQL's stored
  programs no client splits (the `mysql` client needs `DELIMITER`), so
  adit matches each compound statement with its `END` (`batch.rs` says
  how), and refuses a program it cannot match rather than split one
  inside its body; `--query-check` (`bodies`) has the server run one of
  every kind. MariaDB's top-level `BEGIN NOT ATOMIC`, `IF`, `CASE`, `LOOP`,
  `WHILE` and `REPEAT` enter the same body counter; `BEGIN` alone remains a
  transaction. `mise run mariadb-check` tests the adapter and splitter against
  an optional MariaDB container; CI starts it explicitly and executes the same
  ignored MariaDB tests. Fixture startup or assertion failures fail the gate.
- Values are strings, SQL NULL is JSON `null`, and a value adit cannot read
  is `null` with a caveat naming its column — never a stand-in that reads
  as data.

## Groups

`[groups.<name>]` puts profiles under a heading in the tree, and may make
every member read-only or production. A group can only make its members
stricter: `read_only = false` on a member of a read-only group is warned
about and ignored, and neither `␣r` nor `--allow-writes` gets past it. `-g`
limits a run to the named groups as a hard scope — profiles outside are not
loaded at all, so a mistyped `-p` is refused rather than opening something
else. `[tree] group_order` sets the order of the headings.

## The catalog cache and what the tree remembers

Listing a server's databases, schemas and tables is the slow part of
opening one, so what was listed is written to `$XDG_CACHE_HOME/adit/catalog`
(the platform cache directory otherwise), one file per profile, and drawn
at once next time, tagged `cached`, while a fresh listing runs. It is a
cache, not a record: a file that will not parse, from another version, or
saved before the profile was pointed somewhere else is simply not used, and
loading it can never open a connection. Only names are stored — never rows,
never credentials.

A database or schema that would not open says why on its row (`✗` and the
server's message), `y` copies the whole error and `⏎` tries again. The
cache keeps only adit's own label for it and the time — never the server's
text, which names hosts and users — and a remembered failure is drawn with
its age, because a VPN that was down two days ago is no reason to believe
it is down now.

Hidden rows (`-`, shown again with `H`) and favourites (`m`) are what the
user chose, not what adit learned, so they live apart from the cache, in
`$XDG_STATE_HOME/adit/tree.toml`.

A Postgres database whose only schema is `public` draws its tables directly
under the database. Only the drawing changes: the schema node stays in the
catalog, so qualifiers, completion and every lookup are what they were, and
a second schema brings the level back.

## Secrets in errors

A connection error comes from sqlx, a server or a TLS library, and none of
them promises to leave a credential out. Three layers, from structural to
backstop:

1. **`redact_url`** hides the userinfo and secret query parameters of any url
   adit itself prints, by structure — up to the last `@`, since a password
   may hold `/`, `?` or `(`.
2. **At open**, an error that still holds a resolved secret is flattened to
   its text with the secret cut out (`db::error::Scrubbed`). The server's
   error is taken first and cut the same way, so its SQLSTATE survives, and
   the original is not kept as a `source()`, or `{:#}` would print it again.
3. **Afterwards**, every secret this process has resolved is remembered in
   `KNOWN_SECRETS`, and `ServerError::from_error` — the funnel every later
   error passes through — cuts them out. In the UI, `ui::reason` (the
   server's words and code) and `ui::whole` (the chain) are the only ways
   an error becomes text. A test reads the source and fails on `{e:#}`,
   `{e:?}`, `e.to_string()` or a raw `error::chain`; plain `{e}` is left to
   review, since a file's or a terminal's own error is worded that way.

Secrets shorter than four characters are left to the structural layer:
replacing every `ab` in a message garbles it for a password nobody should
have. A config that will not parse is the one place no secret is known yet,
which is why its errors never quote the file.

## Editing

The query buffer is edtui in vim mode. Three rules adit adds around it:

- **A paste is text, never keys.** Bracketed paste is turned on, so a paste
  arrives as one event and goes in at the cursor without opening or
  accepting a completion, and one `u` takes it back. Typed as keys, a pasted
  newline accepted the completion menu the text before it had opened.
- **A key the editor is waiting for is the editor's.** After `f` or `t` the
  next key is the character to find, so `fq` finds a `q` rather than
  quitting, and space and esc go to the editor too. edtui keeps that state
  private; adit reads it from the handler's `Debug`, and tests fail if that
  stops being possible. edtui has no `F` or `T`: the character after one is
  dropped and the status line says so.
- **Text adit wrote is adit's until it is edited.** Opening a table writes a
  `SELECT` into the buffer, and opening another may replace it — but only
  while the buffer still reads exactly what adit wrote (`App::ours` holds
  that text, not a flag every edit path would have to clear). Once it
  differs by any edit at all it is the user's, and opening a table never
  destroys it.

## Sources

- [Official client transport](https://docs.rs/clickhouse/latest/clickhouse/)
- [Raw-byte query API](https://docs.rs/clickhouse/latest/clickhouse/query/struct.Query.html)
- [Positional JSON metadata](https://clickhouse.com/docs/interfaces/formats/JSONCompactEachRowWithNamesAndTypes)
- [Query permissions](https://clickhouse.com/docs/operations/settings/permissions-for-queries)
- [KILL QUERY](https://clickhouse.com/docs/sql-reference/statements/kill)

These document capabilities; the compatibility spike must verify them against
pinned dependency and server versions. Earlier competitor timings and failure
reports remain historical notes, not reproduced evidence for this design.

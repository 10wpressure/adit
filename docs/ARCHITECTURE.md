# Architecture

Why adit is shaped the way it is, and what was measured rather than
assumed. Every claim here about a database's behaviour was checked against
a real server — the `--*-check` subcommands are those checks, and they run
in `mise run smoke` and in CI.

## First implementation

ClickHouse only, one active user query, a lazy catalog, modal editor and bounded
result preview. Use ratatui, crossterm, edtui and Tokio as candidates; resolve
and compile their exact versions/features together in the first experiment.
MySQL/PostgreSQL and sqlx are later work. Do not add dependencies for them now.

Use a concrete editor wrapper only where needed. Extract shared driver/editor
traits when a second implementation creates a real need. A plugin registry,
Adapter/Connection factory hierarchy and future capability matrix are not MVP
requirements. Adding another engine may change config and registration code.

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

**Unresolved: explicit FORMAT in editor text.** A user writing
`SELECT 1 FORMAT JSON` overrides our format and the output no longer matches
the parser. Needs a policy — detect and reject, or strip and warn. Do not
append blindly.

Rejected: `klickhouse` (dynamic values, but 274k downloads against 13.7M and a
second protocol implementation to trust) and hand-rolled HTTP (no advantage
now that `fetch_bytes` covers the dynamic case).

## Backends

An `enum Db`, not `Box<dyn Adapter>`. The set of engines is closed to this
binary, so adding one will not compile until every match arm handles it —
worth more here than extensibility nobody is asking for. A trait becomes the
right answer only if out-of-tree backends ever do.

Engine differences live in `Capabilities` so no UI code branches on engine:
Postgres has schemas, the others do not; all three servers can cancel a
statement, and SQLite cannot, because it runs in this process and there is
no handle to interrupt it.

The enum earned itself on the third backend: adding `MySql` failed to
compile until every match arm handled it, and one had been missed.

Rendering must agree across engines for the same logical value. MySQL sends
`BOOLEAN` as `TINYINT(1)`, so an integer probe wins and prints `1`/`0` where
the others print `true`/`false`; the declared type name is checked first to
keep them consistent. Expect more of these as backends grow — the shared
fixture exists to surface them.

The two backends are shaped very differently, which is the reason for
building both before abstracting. ClickHouse streams text over HTTP and is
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
stop collection, display truncation and request server cancellation. Render
only visible cells from the retained preview. Disk spooling, unlimited result
collection and automatic OFFSET rewriting are deferred. Do not silently rerun
SQL for paging or reconnect recovery.

Each run carries a unique query ID and profile generation. Discard stale query
and catalog events after reconnect/profile switching. Rows followed by an error
remain partial/error; they are not a successful result.

## Cancellation and lifecycle

A local cancellation token stops waiting; it does not prove server termination.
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

Test server process disappearance for confirmed cancellation, denied/timeout
cancellation, reconnect races, unreachable hosts, slow consumers and oversized
rows. Future PostgreSQL/MySQL cancellation mechanisms need their own validation.

## Keys

One grouping mechanism: **space is the leader**, normal-mode only as in vim.
`<space>hjkl` moves between panes over the real layout, `<space>p` profiles,
`<space>r` swaps access, `<space>b` goes back, `<space>c` cancels,
`<space>q` quits. Pressing it shows the menu in the hint bar and waits —
Zellij's model, a visible state rather than a race against a timeout.

Always available, in any mode, because leaving insert to run a query would
break the core loop: `^E` run, `^Y` copy the last message, `^C` quit.

`^P`, `^R` and `^B` remain as aliases and are no longer the documented
spelling. Two of them never worked where adit is usually run: **tmux takes
`^B` as its prefix and Zellij takes `^P`, `^T`, `^N`, `^S`, `^O`, `^G` and
`^B`** as mode keys, so neither reached us inside a multiplexer. Space is
claimed by none of them, and Neovim's terminal forwards it — it reserves
only `^\^N`.

`^W` was the first proposal and would have been the worst choice available:
it is Vim's `'termwinkey'`, the literal prefix in Terminal-Job mode.

A direction with no pane there is a no-op rather than a wrap, because
wrapping turns a miss into a jump across the screen. The bindings and the
menu are generated from one table, so they cannot disagree, and a test
keeps the menu inside eighty columns — a hint bar that is cut off is not a
hint bar.

## Copying

`y` copies the cell, `Y` the row tab-separated, `y` in the catalog the
qualified name, and `^Y` the last message — an error you cannot copy is an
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
is already right in, including light ones, with no configuration. Concrete
themes are later work: mapping base16/base24 onto this struct buys
Catppuccin, Tokyo Night and the rest wholesale, rather than hand-porting
each. The editor's `keyword`, `string`, `number` and `comment` roles feed a small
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

Profiles are opened on first use and kept in a `conn::Registry`. Reconnecting
on every switch is the obvious design and the wrong one: over a VPN it is
slow, and with `password_command` it means a GPG prompt each time. But they
are not kept forever either — a laptop that sleeps with several pools open
wakes with several dead ones — so anything idle for five minutes is closed and
transparently reopened on next use.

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

Access is resolved strictest-first: an explicit `^R` choice, then the
profile's own `read_only`, then `default_access`, which is **read-only**.
The wrong default there is a write to the wrong database, and the right one
costs a keystroke to undo.

An explicit `^R` **holds for the rest of the session**. Choosing read-only
and then opening another database used to hand back a writable connection,
because each profile was resolved from config alone. The one thing a
session choice may not do is silently open a profile marked `production`
that asked to be read-only — that still takes a deliberate `^R` on the
connection itself, with its confirmation.

`^R` reopens the active profile at the other access level. It is a swap, not
a flag: the old connection is closed and a new one opened through the same
constructor, so a connection that says read-only is read-only because the
server confirmed it. A swap that cannot establish the guard leaves the old
connection live and says so — the badge never changes on a failed swap.
Tightening is never interrupted; making a `production` profile writable asks
first. `read_only` in config is that profile's default, not a lock.

Switching cancels the in-flight query server-side first, through the same
`cancel_in_flight` used on quit. The editor buffer survives a switch: the
query you were writing is yours, not the connection's.

**Navigating is the interface.** Every configured connection is a row in
the left pane: move the cursor to one, press `⏎`, it opens; move to
another, press `⏎`, that one opens too, and both stay open. There is no
*switch* verb, and connecting is a side effect of opening a node rather
than a thing you ask for separately.

That shape replaced a modal picker and a pair of chords, and removed them
rather than keeping both: under a tree there is only a cursor, so `^P`,
`^B` and a `switched to X` status had nothing left to mean. `Generation`
is per-profile for the same reason — several connections are live at once,
so one global counter could not say which reply was stale.

`--switch-check` proves the registry end to end against the dev stack: each
profile answers with a catalog only its own engine could produce, a second
acquire returns the same connection rather than reopening, and an idle
connection is closed, reopened fresh and usable. Two of its own assertions had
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
source: an argv command such as `["gopass", "show", "-o", "db/analytics"]`,
an environment reference, or a prompt when no source is configured. A failed
configured source must not silently fall back to another.

Execute argv directly without an implicit shell. Apply finite timeout and output
limits, terminate/reap on cancellation, and keep helper IO off the UI loop.
Remove one trailing line ending while preserving password whitespace. Helpers
requiring a terminal must not capture raw-mode editor input.

Load command-bearing configuration only from an explicit user config location,
not automatically from the current directory. On Unix reject a config owned
by another user (root aside) or writable by group or others, and the same for
the directory it is in, unless that directory is sticky; a symlink is judged
where it leads. Readable non-secret references alone are not grounds for
rejection: a config others can read is warned about and loaded.

Redact secrets through nested errors, Debug and failed connection messages;
never print helper output or resolved DSNs. Test with synthetic canary secrets.
Do not persist query/results or credentials by default. History is later work.

## Interaction and styling

Prove edtui compatibility and the keyboard workflow with fixture data early:
normal/insert/visual modes, multiline paste, Unicode, undo/redo, pane focus,
horizontal navigation and contextual hints. Execute the complete buffer with
an explicit shortcut; Enter retains editor behavior. Esc leaves editor mode;
cancellation has a separate discoverable shortcut. No Neovim-parity promise.

Use a small semantic palette and terminal ANSI defaults. Theme import formats
and shipped themes are post-MVP. Restore terminal state after error, panic and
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

Two rules follow, and both are covered by `ui::render_perf`:

1. **Column widths are computed once per result**, not per frame, from
   header and cell content, clamped to 4..40.
2. **Only the columns that fit are laid out**, using `Constraint::Length`.
   Wider results scroll horizontally with `h`/`l` rather than being handed
   to the solver in full.

The regression test renders 10, 40 and 120 columns and fails above 150 ms.

## Local environment and tests

Two separate things, deliberately not shared.

**`dev/compose.yaml` is for interactive development.** ClickHouse (HTTP
18123, native 19000), MySQL 13306, PostgreSQL 15432, seeded from
`dev/fixtures/`. Host ports are offset into the 1xxxx range so they cannot
collide with a real local install or a tunnelled production port. MySQL runs
`require_secure_transport=ON` on purpose, reproducing the production
condition where TLS is mandatory but the server's auto-generated certificate
is rejected by Rust and Go TLS stacks.

**Integration tests own their containers.** Use `testcontainers` with
`testcontainers-modules` (`clickhouse`, `mysql`, `postgres`). Tests must not
reach for the compose stack: `cargo test` has to work on a clean checkout and
in CI, and must not fail confusingly because someone ran `docker compose
down`. The cost is slower tests; the benefit is tests that are true
statements about the code rather than about the developer's machine.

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

Tasks run through `mise` (`mise tasks` to list), which also pins the
toolchain. Throwaway spikes live in `.scripts/`, which is git-ignored;
anything worth keeping from a spike becomes a document here, not code there.

## Sources

- [Official client transport](https://docs.rs/clickhouse/latest/clickhouse/)
- [Raw-byte query API](https://docs.rs/clickhouse/latest/clickhouse/query/struct.Query.html)
- [Positional JSON metadata](https://clickhouse.com/docs/interfaces/formats/JSONCompactEachRowWithNamesAndTypes)
- [Query permissions](https://clickhouse.com/docs/operations/settings/permissions-for-queries)
- [KILL QUERY](https://clickhouse.com/docs/sql-reference/statements/kill)

These document capabilities; the compatibility spike must verify them against
pinned dependency and server versions. Earlier competitor timings and failure
reports remain historical notes, not reproduced evidence for this design.

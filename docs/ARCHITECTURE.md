# Architecture

Design phase; `src/main.rs` is still the generated scaffold. Updated by the
2026-09-26 CTO review. No runtime or database guarantees have been validated.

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

The official `clickhouse` client uses HTTP. A native TCP endpoint on port 9000
is not an HTTP endpoint. The intended target's HTTP(S) availability remains
unverified; select one transport after the compatibility spike. If native TCP
is required, validate the proposed native driver's actual API and TLS support.

The official client's typed Row API is not its only result path: `fetch_bytes`
returns bytes in a selected format. Test this before replacing the client.
Native serialization over HTTP must not be confused with native TCP transport.

Test a positional format with column names and declared types, such as
JSONCompactEachRowWithNamesAndTypes. Plain JSONEachRow alone does not meet the
metadata contract. Empty results must retain columns, and duplicate names
must remain separate positions. Preserve SQL containing literal question marks;
do not let a driver's placeholder parser rewrite arbitrary editor contents.
Explicit FORMAT, comments and trailing semicolons need a tested policy, not
blind suffix appending. Execute one complete statement; reject unsupported
scripts clearly without naive semicolon splitting.

Keep the smallest runnable Rust compatibility check, pinned versions and
fixture server details. Test late stream errors and chunk boundaries as well
as successful SELECTs. Document unsupported types explicitly.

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
not automatically from the current directory. On Unix reject another owner's
config or group/world-writable config. Readable non-secret references alone
are not grounds for rejection.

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

## Sources

- [Official client transport](https://docs.rs/clickhouse/latest/clickhouse/)
- [Raw-byte query API](https://docs.rs/clickhouse/latest/clickhouse/query/struct.Query.html)
- [Positional JSON metadata](https://clickhouse.com/docs/interfaces/formats/JSONCompactEachRowWithNamesAndTypes)
- [Query permissions](https://clickhouse.com/docs/operations/settings/permissions-for-queries)
- [KILL QUERY](https://clickhouse.com/docs/sql-reference/statements/kill)

These document capabilities; the compatibility spike must verify them against
pinned dependency and server versions. Earlier competitor timings and failure
reports remain historical notes, not reproduced evidence for this design.

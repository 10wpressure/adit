# Scope

Every predecessor in this space died of scope creep. This file exists to be
re-read whenever a feature feels obviously worth adding.

## MVP — one engine, end to end

**ClickHouse only.** Connect from config, browse the catalog, run a query,
see results, cancel it. Prove the feel before adding breadth.

Breadth-before-depth is the specific failure mode to avoid: three
half-working adapters are worth less than one that feels right.

### Required for v1

The three obvious panes — catalog tree, query editor, results view — are not
sufficient. These are usability floors, not niceties:

- **Query cancellation from the UI.** Without it, one bad query against
  production ends the session.
- **Result paging / virtualised rendering.** A million-row result must not be
  loaded or drawn eagerly.
- **Per-connection read-only mode, enforced at connection establishment.**
  Not by issuing `SET` against a connection pool — that is what dblab does,
  and it measurably leaks: under 8 concurrent inserts, 6–7 succeeded despite
  read-only being on, because the setting applied to one pooled connection.
  Enforce at DSN/session-open level, or pin the pool to a single connection.
- **Visible connection identity** in the status bar: which profile, which
  database, and an unmistakable marker when it is production.
- **Errors surfaced and copyable.** Never swallowed, never silently empty.

### Acceptance criteria

- Opens from config, catalog populates lazily, query runs, results render
- A long query cancels cleanly and the server-side query is verifiably gone
- A read-only profile refuses writes **under concurrent load**
- Startup under 100 ms (reference: harlequin ~400 ms, Go equivalents 33–63 ms)
- No credentials in config files or logs

## Deferred — wanted, not yet

- **Completion** for tables and columns. This is the single most-missed
  feature and the reason harlequin was preferred despite its flaws. It is
  also large. Design the catalog so it can feed completion later; build it
  after the skeleton stands.
- Query history, saved queries
- Result export (CSV / JSON)
- Multiple result tabs and concurrent queries — the async design supports it;
  the UI need not, yet
- MySQL and PostgreSQL adapters
- Connection setup wizard — optional by definition. If built, it must write
  the same config format a human would hand-write, never a separate format.
- Shipped theme files

## Hard non-goals

Not "later" — not at all:

- Data grid editing
- Schema diff / comparison
- Query plan visualisation
- Migrations
- Being a "database management tool"

DataGrip exists, is licensed and installed, and is better at all of these.
This project is for reading data quickly without leaving the terminal.

## The honest framing

`lazysql` already works, covers all three engines natively, and is actively
maintained. This project is justified by wanting better keybindings and a
better interface — not by a capability gap.

That is a legitimate reason to build something. But it means there is no
external pressure forcing discipline, and "just one more feature" is exactly
how gobang, dbee and the half-finished ClickHouse adapters all ended.

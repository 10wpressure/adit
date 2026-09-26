# Architecture

Design decisions and their reasoning. Written before implementation; update it
when reality disagrees.

## Stack

| Crate | Version | Role |
| --- | --- | --- |
| `ratatui` | 0.30 | TUI framework |
| `crossterm` | 0.29 | terminal backend |
| `edtui` | 0.11 | vim-modal editor widget |
| `sqlx` | 0.9 | MySQL + PostgreSQL |
| `clickhouse` *(provisional)* | 0.15 | ClickHouse — **see open question below** |
| `tokio` | 1.x | async runtime |

`edtui` should sit behind our own small `Editor` trait. It is a 0.x crate with
one maintainer; if it turns out limiting, we swap the implementation rather
than rewrite every call site.

### Open question: dynamic rows on ClickHouse

The official `clickhouse` crate is **serde/derive oriented** —
`fetch_all::<T>()`, `#[derive(Row)]`. It deserializes into types known at
compile time. An ad-hoc SQL client cannot know result shape at compile time.

`sqlx` has no such problem: `Row`, `Column` and `TypeInfo` give runtime column
metadata, so MySQL and PostgreSQL are fine.

Options, in preference order, to be settled by spike before adapter work:

1. `clickhouse` crate deserializing into `serde_json::Value` rows
2. `klickhouse` — native protocol, has a dynamic `Value` type, far lower adoption
3. HTTP interface with `FORMAT JSONEachRow` — always works, loses native
   protocol performance; the guaranteed fallback

This is the single highest-risk unknown in the design. Resolve it first.

## Adapter layer

### The catalog is a tree, not a fixed hierarchy

The engines do not share a shape:

| Engine | Hierarchy |
| --- | --- |
| PostgreSQL | database → **schema** → table |
| MySQL | database → table |
| ClickHouse | database → table |

Hardcoding `database/schema/table` makes ClickHouse a bolt-on. harlequin's own
source calls its workaround "a small hack to overcome the fact that clickhouse
doesn't have the concept of schemas" — we avoid needing one.

So: **a lazily-expanded tree of `CatalogNode`**, where each node carries a kind
(`Database` / `Schema` / `Table` / `Column`), a label, and a child loader. The
adapter decides the depth; the UI renders whatever it is given and never
branches on engine.

### Trait shape

Small and object-safe, so adapters live behind `Box<dyn Adapter>`:

```text
Adapter::connect(&ConnectionConfig)      -> Result<Box<dyn Connection>>
Connection::catalog_root()               -> Vec<CatalogNode>
Connection::children(&NodeId)            -> Vec<CatalogNode>     // lazy
Connection::execute(sql, CancelToken)    -> QueryStream
Connection::capabilities()               -> Capabilities
```

`Capabilities` is how engine differences stay out of the UI: whether schemas
exist, whether read-only can be enforced, how server-side cancellation works,
whether TLS verification can be disabled.

Adding a fourth engine must mean adding one module and touching nothing else.
That is the acceptance test for this design.

### Types: deliberately lossy

Do **not** model each engine's type system. Convert to a small internal enum —
`Null, Bool, Int, Float, Decimal, Str, Bytes, Timestamp, Json, Array` — and
carry the engine's declared type name alongside as a display string.

Faithful type round-tripping is a scope trap with no payoff for a
read-oriented client.

### TLS

Per-connection, and it must be possible to **enable TLS while disabling
certificate verification**. This is not hypothetical laxity: MySQL servers
commonly present auto-generated self-signed certificates that Rust and Go TLS
stacks reject outright as non-standards-compliant, while the server itself
requires `require_secure_transport=ON`. Encryption is achievable; verification
is not. The config must express that distinction explicitly rather than having
a vague `ssl = true`.

## Async model

Tokio, but the justification is not "concurrent queries later" — it is that
**the render loop must never block on IO**.

The failure mode is concrete: editor plugins that run a DB client
synchronously freeze the whole UI when a host is unreachable. A 27-second
freeze with no redraw and no way to quit is the thing this design exists to
prevent.

```text
main thread            tokio runtime
┌───────────────┐      ┌──────────────────────┐
│  render loop  │◄─────┤ query task (per tab) │
│  draws state  │ mpsc │ streams QueryEvent   │
│  never awaits │      └──────────────────────┘
└───────┬───────┘
        │ input events (EventStream)
        ▼
    app state
```

- Query tasks emit `QueryEvent::{Started, Columns, Rows(chunk), Done, Error}`
- The UI drains the channel each tick; **chunked streaming**, not one final
  `Vec`, is what keeps large results from stalling rendering
- Input arrives on the same loop via `crossterm::event::EventStream`
- Concurrency falls out for free later: tasks keyed by tab id, no redesign

### Cancellation is two problems, not one

Dropping a future or firing a `CancellationToken` stops **the client
waiting**. It does not stop **the server executing**. A real cancel needs
engine cooperation:

| Engine | Mechanism |
| --- | --- |
| PostgreSQL | `pg_cancel_backend(pid)` on a second connection |
| ClickHouse | `KILL QUERY WHERE query_id = …` — so set an explicit `query_id` when submitting |
| MySQL | `KILL QUERY <id>` |

Hence cancellation lives in `Capabilities`. Acceptance is verified by checking
`system.processes` / `pg_stat_activity` after a cancel, not by observing that
the UI came back.

## Configuration and secrets

**The config file never contains a secret.** It contains references.

Per field, in precedence order:

1. `password_command = "…"` — shell out, take stdout, trim. Mirrors git's
   `credential.helper` and PostgreSQL's `passfile`; integrates with any secret
   store (gopass, pass, 1Password CLI, keychain) without us implementing one.
2. `password_env = "VAR"` / `${env:VAR}` interpolation — for CI and throwaway use
3. Interactive prompt at connect time

### Resolve lazily

Secrets resolve **when a connection is opened**, never at config load. Four
configured profiles must not mean four GPG prompts at startup. This single
decision is the difference between usable and infuriating with a GPG-backed
store.

### Secrets must not be printable

Wrap in a redacting newtype (`secrecy::SecretString` or equivalent) whose
`Debug` renders `[redacted]`. Error types must not embed resolved
credentials — DSN-in-error-message is a common and entirely avoidable leak.
There is a test for this.

## Theming

Two rules, both cheap now and expensive later:

1. **A semantic palette struct**, not raw colours in widgets — `bg`, `fg`,
   `accent`, `selection`, `error`, `warning`, plus syntax roles (keyword,
   string, number, comment). Widgets read from it. Retrofitting this is
   painful; adding it up front is nearly free.
2. **Default to terminal ANSI colours**, so it looks correct in any terminal
   with zero configuration.

Themes are then a mapping onto that struct. Use **base16/base24** as the
import format — that yields Catppuccin (all variants), Tokyo Night, Gruvbox
and hundreds of others for free, rather than hand-porting each one. User
themes are a TOML file in the config directory with the same shape.

Shipping theme files is post-MVP. The struct is not.

## Prior art

`gobang` (MIT, 3.3k stars, abandoned 2023, built on the now-archived
`tui-rs`) is worth reading, not forking:

- `src/app.rs` — async query execution inside a TUI event loop, the core
  structural problem, solved with sqlx + tokio
- `src/components/table.rs` — result grid rendering, the hardest UI piece
- `database-tree/` — catalog tree model as a separate crate

Its lesson is a scope lesson: it drifted toward being a "database management
tool" rather than a query client, and stopped. Every Rust attempt in this
space has died while Go ones survive — scope, not language, looks like the
differentiator.

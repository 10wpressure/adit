# Code style

Written for someone arriving from NestJS/TypeScript. Where Rust differs from
OOP habits, the difference is stated plainly rather than softened.

Measurements below are from real third-party crates vendored in
`~/.cargo/registry`, not from our own code.

## 1. Directory structure

Rust has no `controllers/ services/ factories/` convention. Modules map to
**domain concepts**, and the depth stays shallow. Measured file counts:
tokio 373, sqlx-core 103, clickhouse 54, crossterm 47, serde_json 37.

Where adit is:

```
src/
  main.rs         entry, argument handling, the --*-check dispatch
  lib.rs          what the binaries and the tests share
  batch.rs        dialect-aware statement splitting for the CLI and TUI
  config.rs       profiles, groups, secret resolution, who may write it
  config_edit.rs  the profile form's writes, comments kept (toml_edit)
  conn.rs         the registry: open, reuse, close, access level
  seed.rs         generated rows, for bin/seed.rs
  -- in the binary only (the `mod` lines in main.rs), not in lib.rs:
  query.rs        adit query
  catalog_cli.rs  adit profiles, tables, describe
  demo.rs         the --demo database
  db/
    mod.rs        the Db enum, the shared cell model, redaction
    clickhouse.rs, postgres.rs, mysql.rs, sqlite.rs
    error.rs      ServerError: a failure in the server's words
    access.rs, dsn.rs, pg_text.rs
  ui/
    mod.rs        application state, event loop and reply dispatch
    profiles.rs   profile editing, reloads and connection lifecycle
    query.rs      query editing, execution, cancellation and result delivery
    catalog_load.rs  catalog loading, picker previews and cache updates
    export.rs     copy actions and explicit CSV/SQL exports
    keys.rs       input dispatch
    draw.rs       layout and drawing
    catalog.rs, workspace.rs, cache.rs, marks.rs   the tree
    tabs.rs, history.rs, complete.rs, paste.rs      the editor
    picker.rs, form.rs, leader.rs, theme.rs, ...
    tests/        the UI's tests, one file per behaviour
  checks/         the --*-check subcommands, against dev/compose.yaml (binary)
  bin/seed.rs     generated rows for the cross-engine check
tests/            process and CLI integration tests
```

Rules:

- A module is a **concept**, not a layer. There is no `traits/` directory,
  no `interfaces/`, no `impls/`.
- `mod.rs` holds the shared type and re-exports; siblings hold one concept
  each.
- Keep it flat. Three levels deep is already a lot.
- Binaries live in `src/bin/`. Unit tests live in a `#[cfg(test)] mod tests`
  **inside** the file they test, which surprises people from other
  languages: tests sit next to the code and can see private items. The UI is
  the exception — its tests share one fixture, so they live in
  `src/ui/tests/`, a child module that can still see `ui`'s private items.
  The top-level `tests/` directory exercises signals, batch output and
  the standalone SQLite check through the executable. Server-backed
  coverage runs through `mise run smoke` and `mise run mariadb-check`.

## 2. File length

There is no line limit, and the ecosystem does not pretend otherwise.
Measured medians and maxima:

| crate | median | max |
| --- | --- | --- |
| sqlx-core | 110 | 691 |
| tokio | 122 | 2699 |
| crossterm | 150 | 1747 |
| anyhow | 187 | 1060 |
| serde_json | 218 | 2714 |
| clickhouse | 241 | 1161 |

So: **median around 120–250 lines, with long files tolerated when cohesive.**

Split a file when it has more than one reason to change, not when it crosses
a number. A 600-line module describing one coherent thing is better than four
150-line modules that must be read together. The UI keeps application state
and dispatch in `ui/mod.rs`; profile, query, catalog-loading and export flows
live in private sibling modules. Group work by what it owns, not by whether
it runs in a background task.

## 3. Traits, enums, derives

### Derive eagerly

The API guidelines are explicit: *"all public types implement `Debug`"*, and
types should eagerly implement `Copy, Clone, Eq, PartialEq, Ord, PartialOrd,
Hash, Debug, Display, Default`" where applicable. This is not boilerplate —
it is how a type joins the ecosystem. `#[derive(Debug, Clone)]` should be the
default on new types, with `Serialize`/`Deserialize` where the type crosses a
boundary.

### Enum first, trait when the set is open

This is the decision people from OOP get wrong most often, so it deserves the
space.

**Use an `enum`** when the set of variants is known to this codebase. You get
exhaustive matching: adding a variant makes the compiler list every place
that must be updated. That is a real, mechanical safety property no interface
gives you.

```rust
match backend {
    Backend::ClickHouse(c) => c.query(sql).await,
    Backend::Postgres(p)   => p.query(sql).await,
    Backend::MySql(m)      => m.query(sql).await,
}
```

**Use a `trait`** when implementations legitimately live outside your control,
or when callers must plug in their own.

Both are common in real Rust — sqlx-core has 39 traits against 94 structs,
tokio uses `dyn` 161 times. Traits are not exotic and `dyn` is not forbidden.
The distinction that matters is **library versus application**:

- A **library** abstracts at its boundary because its consumers are unknown.
  sqlx must work with backends it has never seen, so `Database`, `Row` and
  `Executor` are traits.
- An **application** knows its set. adit has four backends and no plugin
  API, so an enum is the better fit — and can become a trait later if an
  out-of-tree backend ever appears.

### What does not transfer from NestJS

| TypeScript habit | Rust |
| --- | --- |
| Factory class | a plain function, or `Type::new()` |
| Singleton / DI container | pass `Arc<T>` explicitly; no container, no hidden graph |
| Interface on every class | a trait only where behaviour genuinely varies |
| Strategy pattern | an enum when closed, a trait when open |
| Inheritance | composition; traits share behaviour, they do not share fields |
| Decorators | derives and attribute macros, but sparingly |

**Polymorphism usually makes Rust harder to read, not easier.** A `match`
shows every case in one place; a trait scatters them across `impl` blocks and
hides which one runs. Rust's readability comes from explicitness. Reach for
indirection when it removes duplication that actually exists, not in
anticipation.

The safety goals OOP pursues with encapsulation are met differently here:

- **Newtypes** over raw primitives — `struct QueryId(String)`, not `String`.
  The guidelines call this out: *"newtypes encapsulate implementation
  details"*, *"structs have private fields"*.
- **Make illegal states unrepresentable.** If a connection cannot be both
  read-only and writable, that is two variants, not a boolean.
- **`#[non_exhaustive]`** on public enums that may grow.

### Macros

Use derives freely. Write `macro_rules!` rarely, and procedural macros
almost never in an application — they cost compile time and make code
harder to read and step through. If a macro would save fewer than about
three repetitions, write the repetitions.

## 4. Comments

- **Explain why, never what.** If a comment could be deduced by reading the
  line below it, delete it.
- **Lowercase, no trailing period, one line.** Wrap to two only when the
  thought genuinely needs it.
- **No task or ticket references.** Tracker ids are private and go stale;
  the reason belongs in the comment, the history belongs in git.
- **No pointers to other documents** in inline comments. If the reasoning is
  long enough to need a document, state the one-line conclusion here.
- **No `TODO`/`FIXME`/`HACK`.** Either fix it or file it.
- Good subjects: ordering constraints, invariants, why an obvious
  alternative was rejected, and measured facts (`40 constraints never
  completed a single frame`).

Rust adds one thing TypeScript has no equivalent for: **`///` rustdoc on
public items**, which the API guidelines expect. Keep those to one or two
lines and write them for a caller, not a maintainer. `//!` module headers
say what the module is for in a sentence.

Inline `//` density should sit near 1%. Rustdoc is separate and may be
higher.

## 5. Errors

`anyhow` for the application, with `.context()` at every boundary — the
pattern throughout `db/`. A library would use `thiserror` and a typed error
enum instead, because callers need to match on failures; adit has the few
places where it does carry a type, `db::error::ServerError` (the SQLSTATE a
script branches on) and `config::GpgBlocked`, and found by downcasting.

`unwrap`, `expect` and `panic!` are **denied by lint**. A TUI must not die on
an unexpected row; surface the error in the status bar instead.

Tests are exempt, via one crate-level attribute rather than scattered
`#[allow]`s:

```rust
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
```

An `unwrap` in production code is a defect even when it looks unreachable —
`profiles.keys().next().unwrap()` after a length check is still worth
rewriting as a `match`, because the check and the unwrap can drift apart.

## 6. What the linter enforces

Encoded in `Cargo.toml`, so it is checked rather than remembered:

```toml
[lints.rust]
unsafe_code = "forbid"

[lints.clippy]
pedantic = { level = "warn", priority = -1 }
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
missing_errors_doc = "allow"   # internal lib, not a published API
missing_panics_doc = "allow"
must_use_candidate = "allow"
```

Everything above that a linter *cannot* check — module boundaries, when a
trait earns its keep, when a file should split — is the reason this document
exists.

Three pedantic lints are switched off wholesale, with the reason in
`Cargo.toml`: `missing_errors_doc`, `missing_panics_doc` and
`must_use_candidate` exist for published APIs. Our `lib` exists so the
binaries and the tests can share code, not for outside consumers.

Suppressions must carry a reason:

```rust
#[allow(clippy::too_many_lines)] // one screen of layout reads better whole
```

A bare `#[allow]` is not acceptable in review.

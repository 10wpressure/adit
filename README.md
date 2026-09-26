# adit

A terminal SQL client with modal (vim-style) keybindings, for MySQL,
PostgreSQL and ClickHouse.

> *adit* — a horizontal entrance to a mine. The way into the data.

**Status: design phase.** Nothing works yet. See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design and
[docs/SCOPE.md](docs/SCOPE.md) for what is deliberately not being built.

## Why

Existing terminal SQL clients each miss something:

| Tool | Gap |
| --- | --- |
| harlequin (Python) | best UI and completion; ClickHouse only via a single-author adapter; ~400 ms startup |
| lazysql (Go) | covers all three engines, works well; crude UI |
| dblab (Go) | ClickHouse unmerged; read-only demonstrably leaks under concurrency |
| dbee (nvim) | dormant 14 months, self-described alpha |
| gobang (Rust) | abandoned 2023, built on the archived `tui-rs` |

None combine **all three engines** with **good UI** and **modal keys**.

This is an itch-scratching project, not a capability gap — `lazysql` already
works. That framing matters: scope discipline is the whole game here, and
scope creep is what killed every predecessor.

## Goals

- MySQL, PostgreSQL and ClickHouse as first-class engines
- Modal editing with nvim muscle memory
- A discoverable hint bar (Helix / Zellij style)
- No credentials on disk
- Fast enough that startup is imperceptible

## Non-goals

Data grid editing, schema diff, query plan visualisation, migrations.
DataGrip exists and is better at those; this is not trying to replace it.

## Licence

MIT

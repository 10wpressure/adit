# adit

A planned terminal SQL client with modal (vim-style) keybindings.
ClickHouse first; MySQL and PostgreSQL later.

> *adit* — a horizontal entrance to a mine. The way into the data.

**Status: design phase.** The executable is still a Hello World scaffold.
See [architecture](docs/ARCHITECTURE.md) and [scope](docs/SCOPE.md).

## Why

A personal project for comfortable SQL inspection without leaving the terminal:
modal editing, discoverable hints and a responsive result grid. The first
milestone must prove that workflow with ClickHouse before adding more engines.

## Keys

| | |
| --- | --- |
| `⇥` | cycle pane: catalog → query → results |
| `^E` | run the query — works from any pane, in any mode |
| `^C` | quit |
| `q` | quit (outside the query pane) |

**Catalog** — `j`/`k` move, `g`/`G` jump, `⏎` toggles a database open or closed, or loads a
table into the editor and runs it. Tables are cached, so reopening a
database costs nothing.
**Query** — modal, vim keys via [edtui](https://github.com/preiter93/edtui):
`i` insert, `esc` normal, `hjkl` move.
**Results** — `j`/`k` move by row, `h`/`l` scroll columns, `0` returns to the
first column.

## Development

Tasks run through [mise](https://mise.jdx.dev), which also pins the toolchain.
`mise tasks` lists everything.

```sh
mise run up          # start local databases, wait for health
mise run run         # start databases, then run adit
mise run test        # tests manage their own containers, no setup needed
mise run check       # fmt + lint + test, as CI would
mise run reset       # destroy volumes and re-seed fixtures
mise run seed        # fill the dev databases with deterministic fake data
mise run spike NAME  # run a throwaway spike from .scripts/
mise run hooks       # install the pre-commit hook (one-off)
```

Local databases live in [`dev/`](dev/README.md). Integration tests do **not**
use them — they spin up their own containers via `testcontainers`, so
`cargo test` works on a clean checkout and in CI.

## Goals

- Modal editing and contextual hints
- Lazy catalog, bounded results and real query cancellation
- Verified read-only protection and visible connection identity
- Lazy secret resolution without credentials in config or logs
- Fast first interactive frame, with connection IO running separately

## Non-goals

Grid editing, schema diff, query plan visualization and migrations.
DataGrip remains the tool for heavier database work.

## Licence

MIT

# Adit

[![CI](https://github.com/10wpressure/adit/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/10wpressure/adit/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/adit-db)](https://crates.io/crates/adit-db)
[![Homebrew](https://img.shields.io/badge/Homebrew-adit-FBB040?logo=homebrew&logoColor=white)](https://github.com/10wpressure/homebrew-tap)
[![Crate downloads](https://img.shields.io/crates/d/adit-db)](https://crates.io/crates/adit-db)
[![License](https://img.shields.io/crates/l/adit-db)](https://github.com/10wpressure/adit#project)

Adit is a SQL client for PostgreSQL, MySQL, MariaDB, ClickHouse and SQLite.
Browse tables in a Vim-style terminal UI or use the CLI to return
JSON or CSV to scripts and AI agents. The CLI also supports read-only
Redis inspection.

Run `adit --demo` to explore sample data without a server or configuration.

![Adit showing a SQLite query and seven orders in the terminal](https://github.com/10wpressure/adit/blob/master/docs/demo.png?raw=true)

## Install

| Method | Command |
| --- | --- |
| [Homebrew](https://github.com/10wpressure/homebrew-tap) | `brew install 10wpressure/tap/adit` |
| [mise](https://mise.jdx.dev/dev-tools/backends/github.html) | `mise use -g github:10wpressure/adit@latest` |
| [Cargo](https://crates.io/crates/adit-db) (Rust 1.98+) | `cargo install adit-db --locked` |

Homebrew and mise install prebuilt binaries for Apple Silicon Macs and
x86-64 Linux. For a manual install, download the archive from
[GitHub Releases](https://github.com/10wpressure/adit/releases) and verify it against `SHA256SUMS` before extracting.

<details>
<summary>Build from source</summary>

For the latest development version, build from GitHub.

```sh
git clone https://github.com/10wpressure/adit.git
cd adit
cargo install --path . --locked --bin adit
```

</details>

## Quick start

Run `adit --demo`, expand `main` and press Enter on `orders` to preview the
table. Press Space in Normal mode for shortcuts.

The CLI demo and Redis commands below require Adit 0.2.0+ or a build
from `master`.

### Try the CLI

Query the sample data without a profile or a running server.
On older releases, use the
[temporary SQLite profile](https://github.com/10wpressure/adit/blob/master/docs/getting-started.md#try-a-temporary-profile).

```sh
adit query --demo 'select id, total from orders order by id limit 2'
```

The JSON result includes `"rows": [["1", "19.99"], ["2", "4.50"]]`.
For scripts that require every row, add `--require-complete` if listed in
`adit query --help`.
For CSV, add `-f csv` before the SQL.

For complete SQLite CSV exports on builds with `adit export`, choose a new
file. See [limits and escaping](docs/cli.md#exporting-sqlite-to-csv).

```sh
adit export --demo --output orders.csv 'select * from orders order by id'
```

### Connect to a database

[Add a profile](https://github.com/10wpressure/adit/blob/master/docs/getting-started.md#connect-to-a-database)
to `~/.config/adit/config.toml`. Open it with `adit -p shop`, replacing
`shop` with your profile name. CLI queries are read-only by default.

### Inspect Redis from the CLI

[Configure a standalone Redis profile](https://github.com/10wpressure/adit/blob/master/docs/cli.md#redis-inspection).
Inspect a known key or, with explicit permission to see every key name,
scan one page of names.

```sh
adit redis inspect -p cache --db 0 prefix:greeting
adit redis scan -p cache --db 0 --match 'prefix:*' --cursor 0
```

## AI agents

[Install the Adit skill](https://github.com/10wpressure/adit/blob/master/docs/getting-started.md#agent-skill)
for Codex or Claude Code to inspect schemas, run queries and check for
incomplete results. Give the agent a profile name and use a restricted
database role. Keep credentials out of prompts.

## Desktop client for macOS

```sh
cargo install adit-db --locked --features gui --bin adit-gui
adit-gui
```

For a Finder and Dock icon, run `mise run install-macos` from a source
checkout to install or update `~/Applications/Adit.app`.

[Browse tables and run SQL in worksheets](https://github.com/10wpressure/adit/blob/master/docs/getting-started.md#desktop-client-for-macos).
Each profile opens read-only.

## Project

[CLI reference](https://github.com/10wpressure/adit/blob/master/docs/cli.md) · [Terminal guide](https://github.com/10wpressure/adit/blob/master/docs/tui.md) · [Example config](https://github.com/10wpressure/adit/blob/master/docs/config.example.toml)

[Contributing](https://github.com/10wpressure/adit/blob/master/CONTRIBUTING.md) · [Architecture](https://github.com/10wpressure/adit/blob/master/docs/ARCHITECTURE.md) · [Security](https://github.com/10wpressure/adit/blob/master/SECURITY.md)

Licensed under [MIT](https://github.com/10wpressure/adit/blob/master/LICENSE-MIT) or [Apache-2.0](https://github.com/10wpressure/adit/blob/master/LICENSE-APACHE), at your option.

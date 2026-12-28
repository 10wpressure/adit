# Adit

[![CI](https://github.com/10wpressure/adit/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/10wpressure/adit/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/adit-db)](https://crates.io/crates/adit-db)
[![Homebrew](https://img.shields.io/badge/Homebrew-adit-FBB040?logo=homebrew&logoColor=white)](https://github.com/10wpressure/homebrew-tap)
[![Crate downloads](https://img.shields.io/crates/d/adit-db)](https://crates.io/crates/adit-db)
[![License](https://img.shields.io/crates/l/adit-db)](https://github.com/10wpressure/adit#project)

Adit is a SQL client for scripts, AI agents and the terminal. It supports
PostgreSQL, MySQL, MariaDB, ClickHouse and SQLite.

Run a query against a configured profile and get JSON on stdout.

```sh
adit query -p shop 'select id, total from orders order by id limit 2'
```

With the sample data below, the result includes `"rows": [["1", "19.99"], ["2", "4.50"]]`.
Adit uses strings to preserve decimal precision and large integers.
Scripts can [check for missing rows, shortened cells and decoding
errors](https://github.com/10wpressure/adit/blob/master/docs/cli.md#reading-json-results) before using a result.
Empty or comment-only SQL exits with code 3 before connecting.

## Install

On macOS with Apple Silicon or x86-64 Linux, choose one of the following
options to install the prebuilt CLI and TUI.

**[Homebrew](https://github.com/10wpressure/homebrew-tap)**

```sh
brew install 10wpressure/tap/adit
```

**[mise](https://mise.jdx.dev/dev-tools/backends/github.html)**

```sh
mise use -g github:10wpressure/adit@latest
```

If mise's minimum release age hides a new release, you can pin a specific
version, for example `mise use -g github:10wpressure/adit@0.1.0`.

**Manual download**

Download the archive for your platform from [GitHub Releases](https://github.com/10wpressure/adit/releases).
Verify it against `SHA256SUMS` before extracting it into a new directory.

### Build from source

With Rust 1.98 or later, install the `adit-db` package to get the `adit` command.

```sh
cargo install adit-db --locked
adit --version
```

For the latest development version, build from GitHub.

```sh
git clone https://github.com/10wpressure/adit.git
cd adit
cargo install --path . --locked --bin adit
```

## Agent skill

The [Adit skill](https://github.com/10wpressure/adit/tree/master/skills/adit)
helps agents inspect schemas, run read-only queries and spot incomplete results.
Install it separately from the CLI. Skip this step if you already have a
personal skill named `adit`.

Run these commands from the repository root for Codex. For Claude Code,
replace `.agents` with `.claude` in the first line.

```sh
skills="$HOME/.agents/skills"
mkdir -p "$skills" && mkdir "$skills/adit" &&
  cp skills/adit/SKILL.md "$skills/adit/"
```

Start a new session and try a prompt with a profile you have configured.

> Use the Adit skill on the shop profile. Check the orders schema and show the
> first two order totals by ID. Tell me if any data was cut off.

## Try the CLI

Run this example in a POSIX shell with `sqlite3` installed. It creates a
temporary database and profile. Your usual config stays unchanged.

```sh
(
  set -e
  umask 077
  sample=$(mktemp -d)
  trap 'rm -f "$sample/shop.db" "$sample/adit/config.toml"; rmdir "$sample/adit" "$sample"' EXIT
  export XDG_CONFIG_HOME="$sample"
  mkdir "$sample/adit"
  sqlite3 "$sample/shop.db" <<'SQL'
CREATE TABLE orders (id INTEGER PRIMARY KEY, total TEXT);
INSERT INTO orders VALUES (1, '19.99'), (2, '4.50');
SQL
  cat > "$sample/adit/config.toml" <<EOF
[profiles.shop]
backend = "sqlite"
group = "sample"
url = "$sample/shop.db"
EOF
  adit profiles
  adit tables -p shop
  adit describe -p shop orders
  adit query -p shop -f csv 'select id, total from orders order by id limit 2'
)
```

The last command prints the first two orders.

```csv
id,total
1,19.99
2,4.50
```

## Connect to a database

Add a profile to `~/.config/adit/config.toml` or
`$XDG_CONFIG_HOME/adit/config.toml`. For agents, use `password_command`
with [gopass](https://www.gopass.pw/) or [pass](https://www.passwordstore.org/).
Store the password yourself under `db/shop`. Give the agent the profile
name and keep the password out of prompts and the agent's environment.

```toml
[groups.agents]
read_only = true

[profiles.shop]
group = "agents"
backend = "postgres"
url = "postgres://127.0.0.1:5432/shop"
user = "reader"
password_command = "gopass show -o db/shop"
```

For pass, replace the last line with `password_command = "pass show db/shop"`.
Use an entry containing only the password. Adit reads the entire output.

`adit query` defaults to read-only. This group stays read-only even with
`--allow-writes`.
Use a restricted database role. An agent with shell access as your user
may still be able to [read the store directly](https://github.com/10wpressure/adit/blob/master/SECURITY.md#agent-credentials).

See the [example config](https://github.com/10wpressure/adit/blob/master/docs/config.example.toml) for password commands,
groups and other engines. The [CLI reference](https://github.com/10wpressure/adit/blob/master/docs/cli.md) covers batches,
timeouts, output limits and exit codes.

## Explore tables interactively

Run `adit --demo` to open the sample data without a profile or server.
Expand `main` and press Enter on `orders` to preview the table.

![Adit showing a SQLite query and seven orders in the terminal](https://github.com/10wpressure/adit/blob/master/docs/demo.png?raw=true)

Use `adit -p shop` to open a configured profile. Press Space in Normal
mode for shortcuts. See the [terminal guide](https://github.com/10wpressure/adit/blob/master/docs/tui.md) for editing,
sessions and exports.

### Desktop client for macOS

The optional desktop client ships in the same crate.

```sh
cargo install adit-db --locked --features gui --bin adit-gui
adit-gui
```

Each profile opens read-only. Use **+** or ⌘T in a worksheet to open another
draft. Press ⌘Enter to run the selection or the entire worksheet. Each tab
keeps its draft and results together until you close it or quit Adit.

Click a table to open a reusable preview. **Previous** and **Next** move
through 200 rows at a time. Click a preview header to cycle through
ascending, descending and default order. Each change sorts the full table
on the server and returns to the first page. Adit uses a declared primary
key when available. Ties and live changes can shift rows between pages.

**Copy SQL** copies the statement that produced the grid, including the
extra row requested to detect another page. **Edit in worksheet** opens
that SQL in a new draft without running it. Drag across cells and press
⌘C to copy them.

## Project

[Contributing](https://github.com/10wpressure/adit/blob/master/CONTRIBUTING.md) · [Architecture](https://github.com/10wpressure/adit/blob/master/docs/ARCHITECTURE.md) · [Security](https://github.com/10wpressure/adit/blob/master/SECURITY.md)

Licensed under [MIT](https://github.com/10wpressure/adit/blob/master/LICENSE-MIT) or [Apache-2.0](https://github.com/10wpressure/adit/blob/master/LICENSE-APACHE), at your option.

# Adit

[![CI](https://github.com/10wpressure/adit/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/10wpressure/adit/actions/workflows/ci.yml)

Adit is a SQL client for scripts, AI agents and the terminal. It supports
PostgreSQL, MySQL, MariaDB, ClickHouse and SQLite.

Run a query against a configured profile and get JSON on stdout.

```sh
adit query -p shop 'select id, total from orders order by id limit 2'
```

With the sample data below, the result includes `"rows": [["1", "19.99"], ["2", "4.50"]]`.
Adit uses strings to preserve decimal precision and large integers.
Scripts can [check for missing rows, shortened cells and decoding
errors](docs/cli.md#reading-json-results) before using a result.
Empty or comment-only SQL exits with code 3 before connecting.

## Install

Build from source with Rust 1.98 or later.

```sh
git clone https://github.com/10wpressure/adit.git
cd adit
cargo install --path . --locked --bin adit
```

## Try the CLI

From the repository root, run this example in a POSIX shell with `sqlite3`
installed. It creates a temporary database and profile. Your usual config
stays unchanged.

```sh
(
  set -e
  umask 077
  sample=$(mktemp -d)
  trap 'rm -f "$sample/shop.db" "$sample/adit/config.toml"; rmdir "$sample/adit" "$sample"' EXIT
  export XDG_CONFIG_HOME="$sample"
  mkdir "$sample/adit"
  sqlite3 "$sample/shop.db" < assets/demo.sql
  cat > "$sample/adit/config.toml" <<EOF
[profiles.shop]
backend = "sqlite"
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
`$XDG_CONFIG_HOME/adit/config.toml`. This PostgreSQL example reads the
password from the `SHOP_PASSWORD` environment variable.

```toml
[profiles.shop]
backend = "postgres"
url = "postgres://127.0.0.1:5432/shop"
user = "reader"
password_env = "SHOP_PASSWORD"
```

`adit query` runs read-only by default. Writes require both `--allow-writes`
and a writable profile. Use a database account with restricted privileges
for production access.

See the [example config](docs/config.example.toml) for password commands,
groups and other engines. The [CLI reference](docs/cli.md) covers batches,
timeouts, output limits and exit codes.

## Explore tables interactively

Run `adit --demo` to open the sample data without a profile or server.
Expand `main` and press Enter on `orders` to preview the table.

![Adit showing a SQLite query and seven orders in the terminal](docs/demo.png)

Use `adit -p shop` to open a configured profile. Press Space in Normal
mode for shortcuts. See the [terminal guide](docs/tui.md) for editing,
sessions and exports.

### Desktop client for macOS

```sh
cargo install --path . --locked --features gui --bin adit-gui
adit-gui
```

Each profile has a read-only worksheet. Click a table for a 200-row preview.
Press ⌘Enter to run the selection or the entire worksheet. Drag across cells
and press ⌘C to copy them.

## Project

[Contributing](CONTRIBUTING.md) · [Architecture](docs/ARCHITECTURE.md) · [Security](SECURITY.md)

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

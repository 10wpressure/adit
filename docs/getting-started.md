# Getting started with Adit

[Install Adit](https://github.com/10wpressure/adit#install) to get the `adit` command.
If mise's minimum release age hides a new release, you can pin a specific
version with `mise use -g github:10wpressure/adit@VERSION`. Replace
`VERSION` with a published version number.

## Try the CLI

With Adit 0.2.0+ or a build from `master`, query the read-only SQLite demo
without a profile, `sqlite3` or a prior terminal UI session. On older releases,
use the [temporary profile](#try-a-temporary-profile) below.

```sh
adit query --demo 'select id, total from orders order by id limit 2'
```

Add `-f csv` before the SQL for CSV. Use `adit --demo` to browse the same
data interactively.

## Try a temporary profile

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
  adit query -p shop 'select id, total from orders order by id limit 2'
  adit query -p shop -f csv 'select id, total from orders order by id limit 2'
)
```

The two queries return the same orders, first as [JSON](cli.md#reading-json-results)
and then as CSV.

```csv
id,total
1,19.99
2,4.50
```

To try another query, add it before the closing `)`. The shell removes
the temporary profile and database when the example finishes.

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

When launched from Finder with the default macOS search path, Adit adds
`/opt/homebrew/bin` and `/usr/local/bin` after the system directories for
credential commands. Custom paths stay unchanged. If a command exits
with status 127, check that the helper and its dependencies are on that
path. You can use the helper's absolute path in the profile.

`adit query` defaults to read-only. This group stays read-only even with
`--allow-writes`.
Use a restricted database role. An agent with shell access as your user
may still be able to [read the store directly](https://github.com/10wpressure/adit/blob/master/SECURITY.md#agent-credentials).

See the [example config](config.example.toml) for password commands,
groups and other engines. The [CLI reference](cli.md) covers batches,
timeouts, output limits and exit codes.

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

## Desktop client for macOS

[Install the optional desktop client](https://github.com/10wpressure/adit#desktop-client-for-macos)
and run `adit-gui` to open a configured profile.

To build the app bundle from a checkout, quit Adit and run
`mise run install-macos`. This installs a locally signed
`~/Applications/Adit.app` and links `~/.local/bin/adit-gui` to it.
Run the same command after pulling changes. If you also installed the
standalone binary with Cargo, put `~/.local/bin` first on your `PATH`
to launch the bundle from a terminal.

Each profile opens read-only. Use **+** or ⌘T in a worksheet to open another
draft. Press ⌘Enter to run one complete selected statement or the statement at
the cursor. At a semicolon Adit chooses the preceding statement. Between
statements it chooses the next one, and at the end it chooses the last.
Incomplete selections and ambiguous boundaries leave the prior result in
place. Check the SQL above the grid to see what ran.

Type after `FROM` or `JOIN` to see readable tables. In
`select * from orders o where o.`, the dot suggests columns from `orders`.
Press Ctrl+N to request suggestions or retry a failed lookup. Use ↑ and ↓
to choose, Enter to replace the current word and Esc to dismiss.
Use **Reload catalog** after a schema change.

By default drafts live only in memory. If any worksheet contains SQL,
quitting or closing the window asks for confirmation across all profiles.

Choose **Remember drafts…** in the sidebar to save editable tabs locally.
This stores SQL as **plain text**, including any secrets you type. Adit saves
after a second of inactivity, when you close a worksheet and on exit.
Reopen a profile or PostgreSQL database to restore its tabs in order.
Adit never runs restored SQL automatically. Results and table previews
stay in memory.

After upgrading from 0.2.0, enable saving again for each config path.
The old `gui-drafts/worksheets.json` remains untouched. To recover old SQL,
review that file locally and copy each draft into the intended worksheet.
Changing the target of a profile leaves its earlier drafts under the old target.

Use **Turn off and erase drafts…** to remove saved drafts for this configuration
and keep the current tabs open in memory. If another instance holds the
draft file, the second instance works in memory only. If saving fails,
choose **Cancel** on exit, resolve the error and quit again. See
[local storage](../SECURITY.md#local-state) for the file location.

For PostgreSQL, click the database name under **Catalog** to see databases
available to your role. Choose one to open its schemas and tables. Each
database keeps its own tabs, drafts, results and preview. Click the profile
in **Connections** to return to its default database.

Press ⌘P in a worksheet or click **Find table**. Type part of a qualified
name, then use ↑, ↓ and Enter to preview it. Esc returns to the draft.
PostgreSQL search covers readable schemas of the current database. For
MySQL and ClickHouse select a database in the catalog first.

**Partial table list** means Adit could not list every table. The catalog
only shows readable tables, so even an empty list can be partial.

In worksheet results, click a column header to cycle through ascending,
descending and original order. Adit sorts all retained rows locally. Scroll
or jump 200 rows with **−200** and **+200**. Neither action reruns the SQL.
The range shows which rows are visible. If Adit reached the row or byte
limit, the status shows where it stopped. Use SQL `ORDER BY` when you need
the database to sort all matches before applying limits.

Selected cells stay with their rows when you sort. Copying follows the
displayed order. Italic `NULL` means SQL NULL. Hover over a warning symbol
to see why a value is incomplete.

Click a table to open a reusable preview. **Previous** and **Next** move
through 200 rows at a time. Click a preview header to cycle through
ascending, descending and default order. Each change sorts the full table
on the server and returns to the first page. Adit uses a declared primary
key when available. Ties and live changes can shift rows between pages.

In a PostgreSQL preview select one intact cell and choose **Filter by cell**.
Adit applies equality on the server for text, varchar, integers, booleans
and UUIDs. SQL NULL uses `IS NULL`. Sorting and paging retain the filter.
**Clear filter** returns to the first unfiltered page. For bound values
the toolbar shows the parameter separately, Copy SQL keeps its placeholder
and editing is disabled. Filter values stay in memory.

**Copy SQL** copies the statement that produced the grid, including the
extra row requested to detect another page. **Edit in worksheet** opens
that SQL in a new draft without running it. Drag across cells and press
⌘C to copy them.

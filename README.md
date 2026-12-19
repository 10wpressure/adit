# adit

A terminal SQL client for ClickHouse, PostgreSQL, MySQL and SQLite, with vim
keys and read-only that the server enforces.

> *adit* — a horizontal entrance to a mine. The way into the data.

**Status, December 2026.** Adit is in regular CLI and TUI use. Local
tests cover the terminal and command-line workflows, and database checks
exercise the adapters against fixtures.

## Why this, next to lazysql and harlequin

Those are good tools and this does not replace them. It exists because of
one thing they get wrong and one thing they do not do.

**Read-only that is actually enforced.** Most clients implement it as a
`SET` on a pooled connection, or as a client-side check on the statement
text. Both leak. In an evaluation of dblab, six or seven of eight
concurrent inserts got through with `--readonly` on. adit asks the server
to refuse, and then *verifies the server agreed* before the connection is
handed over — `readonly=2` on ClickHouse, `START TRANSACTION READ ONLY` on
PostgreSQL, a read-only session and transaction on MySQL. For SQLite, adit
opens the main file read-only and checks `PRAGMA query_only` at startup.
A profile that asked for read-only and did not get it fails to open. Read-only is also
the default, because the wrong default here is a write to the wrong
database.

**Four engines, one binary, no CLI shelling out.** In-process drivers, so
there is no `clickhouse-client`, `psql` or `sqlite3` to install and nothing
blocking the UI while it runs.

Then the ordinary things: a query buffer per connection, so switching
databases does not eat what you were writing; bounded retention, so a
`SELECT *` on a wide table cannot take the process out; and non-Latin
keyboard layouts that do not silently break every binding.

Cancellation can stop work in the database engine. On SQLite, the VM
checks for cancellation and timeouts while it executes SQL. Lock waits
and blocking I/O can delay those checks. Adit reports when it cannot
confirm that the SQLite worker stopped.

On writable PostgreSQL, MySQL and SQLite profiles, TUI executions share one
SQL session per open connection (per database on PostgreSQL). Tabs share that
session: `BEGIN` in one tab, a write in another, then `ROLLBACK` rolls the write
back. Only one user query runs on that connection at a time; catalog reads use
separate connections. The status bar says `shared session`.

These writable sessions stay open across switches and are never closed by the
idle sweep, even after `COMMIT`: finish transactions yourself and close unused
connections with `x` in the tree. Disconnecting, changing access or connection
settings, and exiting end the session and lose uncommitted work. Cancellation,
a client timeout or a broken connection can lose the session too; the bar then
says `session lost · reconnect`, and further statements are refused until you
disconnect and reopen. Read-only profiles keep their per-statement guards;
ClickHouse keeps its HTTP request model.

## Install

Not published yet — the name is reserved on crates.io and nothing is
under it. For now:

```sh
git clone <this repository> && cd adit
cargo install --path .
```

Requires Rust 1.98 or newer. Once published, `cargo install adit`.

## Desktop GUI (macOS)

Build and install the standalone graphical client from this checkout:

```sh
cargo install --path . --locked --features gui --bin adit-gui
adit-gui
```

For development, use `cargo run --features gui --bin adit-gui`. The ordinary
`adit` command still runs the TUI and its headless subcommands.

The GUI starts in dark mode. The theme button at the bottom of the connections
sidebar switches between light and dark and remembers your choice.

Choose a profile to connect. Each profile has its own read-only worksheet.
The sidebar groups profiles by environment and marks production profiles.
Open a schema or database in the catalog and click a table for a 200-row preview.
Drag the divider between the editor and results to adjust their height. **Run** or
**⌘Enter** executes the selected SQL, or the whole editor when nothing is
selected. Switching profiles preserves the editor and routes pending results
to the worksheet that started the query. Drag across result cells or
Shift-click the opposite corner, then use **Copy cells** or **⌘C**. **Copy row**
includes every column of the selected rows. SQL NULL appears in italics and
copies as the text `NULL`.

## Configure

`~/.config/adit/config.toml`, or `$XDG_CONFIG_HOME/adit/config.toml` —
on macOS too; one an older adit wrote to `~/Library/Application Support/adit`
is still read while `~/.config` has none. Its
password and url commands run as you, so adit refuses a config that anyone
else could have changed: one writable by group or others, owned by another
user, or in a directory others can write to. `chmod 600` it; one others can
merely read is loaded with a warning. A key adit does not know is refused
too, naming it and the key it probably meant (`readonly` → `read_only`):
ignored, a typo in an access setting would have left a profile writable.
It looks like this:

```toml
default_profile = "analytics"

[profiles.analytics]
backend = "clickhouse"
url = "http://127.0.0.1:8123"
user = "reader"
password_command = "gopass show -o db/analytics"
database = "events"
```

**No password ever goes in the file.** Every field — `url`, `user`,
`password` — comes as a literal, a `_command` whose stdout is the value, or
a `_env` naming a variable. The password has no literal spelling on
purpose. Commands run at connect time, not at load, so nothing prompts for
a GPG key until you actually open that profile. A command gets no terminal:
its stdin is closed and it cannot prompt on the terminal itself, so a
passphrase has to come through an agent, such as gpg-agent's pinentry or
the keychain. It is ended after 60 seconds, or when adit exits or is
interrupted, whichever comes first.

**Groups** put connections under headings in the tree:

```toml
[groups.prod]
read_only = true        # every member, whatever it says itself
production = true

[profiles.orders-live]
group = "prod"
```

A group can only make its members stricter. `read_only = false` on a
member of a read-only group is warned about and ignored, and neither `␣r`
nor `adit query --allow-writes` gets past it. The point is the profile
added in a hurry, copied from a dev one: putting it in prod is enough. The
heading shows `ro` and `prod` even folded shut, `⏎` folds it, and the
group's name is part of what `/` and the picker match, so typing `prod`
finds everything in it. `[tree] group_order` sets the order.

`adit -g dev` limits a whole run to one group — repeat `-g` for several.
It is a limit, not a filter: profiles outside are never loaded, so no key,
no picker search and no `-p` can open one, and their password commands
never run. The status bar says `dev only` for as long as it holds, there
is no way to widen it from inside, and a config reload honours it. `-p`
outside the scope, or a group that does not exist, is refused with exit
code 3 before anything connects. `adit query -g dev` is the same boundary
for a script or an agent, in one flag.

[`docs/config.example.toml`](docs/config.example.toml) is the full
reference: production marking, per-profile access, DSN formats, keyboard
layouts.

Run `adit --help` for the options and `adit --version` for the version.
With no config at all, adit comes up connected to nothing and offers to
write one — it never guesses a host.

## Colours

```toml
[theme]
name = "catppuccin-mocha"      # or catppuccin-latte, tokyo-night,
                               # gruvbox-dark, nord
[theme.colors]
accent = "#89b4fa"             # or a terminal name: cyan, dark-gray
```

With no `[theme]` adit uses your terminal's own sixteen colours, and that
is the default on purpose. If you have spent an evening on your scheme, a
tool that paints fixed RGB over it is a tool you fight — which is why
edtui's own theme and syntect were both turned down here. Naming a theme
is how you ask for one.

`[theme.colors]` is how adit does custom themes. There are thirteen
roles — `fg bg muted accent resting success warning danger on_danger
keyword string number comment` — and setting all thirteen is a whole
theme, so a palette adit has never heard of needs no pull request. Set a
few beside `name` and they correct it instead.

Keyed by role rather than by widget, because every widget asks the
palette for a meaning rather than a colour: each one is decided in one
place, and there is no pane whose border you have to find separately. A
name adit does not know is a line on the status bar and the default,
never a refusal to start.

## Try it without a database

```
adit --demo
```

A few invented tables — customers, orders, items — in a SQLite file adit
builds in your cache directory and opens read-only. No config, no server,
no network.

## SQLite

A path is a profile:

```toml
[profiles.notes]
backend = "sqlite"
url = "~/notes/library.db"
```

A file needs no username or password. For a read-only profile, each connection
opens the main database with `SQLITE_OPEN_READONLY` and enables
`PRAGMA query_only`. At startup adit reads back the pragma. The separate
`--sqlite-check` diagnostic verifies file-level enforcement on a disposable
database by clearing the pragma and confirming that the same connection still
refuses a write.

adit never creates a SQLite file. A typo in a path is an error, not a new
empty database.

## Starting with a statement

`adit --sql 'SELECT 1'` opens the TUI with that in the editor;
`adit --sql-file q.sql` reads it from a file, which is what you want for
anything long enough to fight the shell over. Text you supply is treated
as yours: opening a table inserts the name beside it rather than
replacing it. Only text adit wrote itself — the placeholder, a table's
`SELECT *` — is replaced, and only until you change it: edit a preview
and it is yours too.

## For scripts and agents

```
adit query -p pg-dev 'SELECT count(*) FROM orders'
adit query -p pg-dev --database postgres 'SELECT current_database()'
adit query -p pg-dev --timeout 90 --file slow-report.sql
adit query -p ch-dev -f csv --file report.sql
echo 'SELECT 1' | adit query --file -
```

`--timeout SECONDS` sets the client deadline for each statement, including
in a batch. It takes positive whole seconds and defaults to 30. A custom
deadline also sets the server limit on PostgreSQL, MySQL, MariaDB and
ClickHouse. MySQL's server limit applies to read-only SELECT statements.

ClickHouse queries use `JSONCompactEachRowWithNamesAndTypes` for results.
Omit the SQL output `FORMAT` clause or specify that format. Use Adit's
`-f json` or `-f csv` to choose the CLI output.

One statement, no terminal. JSON by default, because the caller is most
likely a program; `-f csv` for a spreadsheet. **Read-only unless
`--allow-writes`**, whatever the profile says — and read-only here is not
a flag the client respects, it is the server being asked to refuse writes
and then asked whether it agreed. An agent may compose any statement it
likes and the database will not change. `--allow-writes` lifts only that
floor: a profile that is read-only by its group, its own `read_only`, or
`default_access` stays so, and stderr says which.

Values are strings, in JSON as everywhere else: a `Decimal(38, 18)` or a
`UInt64` does not survive a JSON number, and a model reasoning over a
rounded figure is the failure this project exists to prevent. The one
exception is SQL NULL, which is JSON `null` — so a NULL, the text `"NULL"`
and an empty string `""` are three different things, as they are in the
database. A value reads as the server's own text of it, with a few
deliberate exceptions so the engines agree: bytes are `0x…`, a Postgres
array is JSON as a ClickHouse one is, `money` has no currency sign and a
`reg*` type is its OID. A value adit cannot read (a `tsvector`, a row
value, a timestamp past what it can represent) is never shown as a
stand-in string: it is `null`, and a caveat names its column and says to
cast it to text. A ClickHouse `String` may hold bytes that are not UTF-8;
the value keeps its text with `�` in their place, and a caveat names the
column and says `hex()` shows them exactly. CSV has no agreed spelling for NULL and keeps writing `NULL`;
`adit query -f csv` says so on stderr when the output contains one, and `e`/`w`
on the status line. The output
carries its own caveats — `truncated`, `cancelled` and a `caveats` array
that is always present — because an agent handed a capped result silently
will reason over it confidently.

Every successful JSON result includes `truncated_cells` and
`unreadable_cells` as arrays of zero-based `[row, column]` pairs. Use the
positions even when column names repeat. A JSON `null` at a position in
`unreadable_cells` means decoding failed. Elsewhere it represents SQL
NULL. Positions in `truncated_cells` contain text cut by a size limit.
These fields also appear on successful statements in `--batch`.
Before relying on a result, check that both arrays and `caveats` are empty
and that `truncated` and `cancelled` are false. The `truncated` flag
indicates omitted rows.

stdout is data and nothing else. Exit codes are `0` ok, `1` the query
failed, `2` could not connect or the config would not load, `3` usage —
so a caller can tell a bad query from a bad tunnel without parsing a
message. Interrupted, adit ends any secret command it started and exits
`128` plus the signal, as a shell would report it: `130` for `^C`, `143`
for SIGTERM, `129` for a hangup. A failure says what the server said, code first — `[42501]
permission denied for table t`, with Postgres's `detail:` and `hint:`
lines when it sends them — and with `-f json` it is also data: one
`{"error": {"code", "message", "detail", "hint"}}` object on stdout, so a
caller can branch on the SQLSTATE rather than on wording. adit's own
failures write the same object with codes of adit's own: `adit:usage`
(exit `3`: an unknown group, `-p` outside `-g`, two statements without
`--batch`), `adit:config` (exit `2`: a config that would not load, or
that adit refuses), `adit:not-found` (exit `1`: `describe` of a table that
is not there), `adit:not-run` (exit `1`: a `--batch` statement after one
that timed out or lost the connection). Only a command line adit cannot parse is stderr alone —
until it is read there is no `-f` to honour. One more code is
adit's own: `adit:gpg-blocked`, exit `2`, when the password command's GPG
could not reach `~/.gnupg` or its agent — which is what an agent's
sandbox does, though gpg words it as `No secret key`. The key is fine;
rerun outside the sandbox. gpg's own lines are in `detail`. There is no
`--password`: passing one would put it in your shell history and the
process table, so adit refuses it and says where it should have gone.

Use `--database NAME` to select another database on the profile's PostgreSQL,
MySQL/MariaDB, or ClickHouse server for a single query or a batch. The profile's
credentials and access rules apply. If the selected database cannot be opened,
the query exits with code `2`. With the option omitted, adit uses the profile's
default database. SQLite uses the file in the profile.

`--batch` runs several statements in order and resolves the password once.
A batch containing only comments and separators exits with `adit:usage`
(code `3`) before connecting.

```
adit query -g dev -p pg-dev --batch --file checks.sql
```

JSON only: `{"statements": [...], "failed": n}`, one entry per statement
in the shape a single result has (or its `error` object), each with its
`sql`. Adit writes results as the batch runs and closes the JSON document
at the end. After a SQL error from the server, Adit continues with the next
statement. If the client times out or loses the connection, Adit skips the
remaining statements and reports each as `adit:not-run`. Failed and skipped
statements both count toward `failed` and cause exit code `1`.

PostgreSQL, MySQL/MariaDB and SQLite use one connection for the batch.
On a writable connection an explicit transaction can span statements.
Closing the connection rolls back any open transaction. ClickHouse sends
each statement as a separate HTTP request without a shared transaction.

Statements end at a `;` outside strings, quoted names, comments and Postgres `$$` bodies, by each engine's own rules — and, as
`sqlite3` and psql count them, not inside a SQLite `CREATE TRIGGER … BEGIN
… END`, a Postgres `BEGIN ATOMIC` body, or Postgres parentheses — nor,
on MySQL, inside a stored program's body, which no client counts (mysql
itself needs `DELIMITER`): adit matches each `BEGIN`, `CASE`, `IF` and
loop with its `END`. MariaDB's top-level `BEGIN NOT ATOMIC`, `IF`, `CASE`,
`LOOP`, `WHILE` and `REPEAT` blocks use the same body tracking; a plain
`BEGIN` still starts a transaction. Where the text leaves it unclear, as with `IF (…)
THEN` as the very first thing in a body, the program is refused before
anything runs, and wrapping the body in `BEGIN … END` settles it. On MySQL
a `/*! … */` comment is code, as the server runs it — mysqldump writes
`/*!40101 SET NAMES utf8 */` and its triggers that way — and a `;` inside
one splits, as the `mysql` client splits it, unless it is in a stored
program's body, as in a dumped trigger; MariaDB's `/*M! … */` stays a
comment. Without
`--batch`, more than one statement is refused rather than half-run.

MariaDB uses the MySQL backend, with `max_statement_time` in seconds instead
of MySQL's `max_execution_time` in milliseconds. In MariaDB read-only mode,
the server must also accept `EXPLAIN` for the statement before it can run:
ordinary `SELECT` and CTE reads work, while `SHOW`, `SET`, `CALL` and compound
commands are refused. This prevents a compound command from committing the
guard transaction and switching itself to writable. Catalog inspection uses
queries that pass this check. Read-write access supports the compound commands.

On MySQL, a statement the server will not prepare — `CREATE` or `DROP` of a
procedure, function, trigger or event, or `HELP` — is sent again as plain
text when writes are allowed, as the `mysql` client sends everything. On a
read-only profile it stays refused, `HELP` included. A server with binary
logging on (the default) also wants `log_bin_trust_function_creators` or
SUPER before it lets a function or trigger be made.

The catalog has three commands of its own, so nobody has to read the
config or write `information_schema` queries, differently for each engine:

```
adit profiles -g dev                       name, group, backend, read_only, production
adit tables -g dev -p pg-dev --schema public
adit describe -g dev -p pg-dev orders      columns, then indexes
adit describe -p my-dev --database adit_dev orders --foreign-keys
```

`profiles` reads the config and prints no url, user or secret, and
connects nowhere. `tables` gives each name with its `kind` (table, view,
materialized view, foreign, partitioned with a partition count) and
whether this role can read it. `describe` is the tree's `s` and `S` — the
same calls — as JSON; `schema.table` works too. With `--database`,
`tables` and `describe` open the requested PostgreSQL, MySQL/MariaDB or
ClickHouse database directly. An unavailable target gives exit code `2`.
On MySQL, MariaDB and ClickHouse, `describe` can also use the database from
the profile's connection string.
On SQLite, `--database main` selects a qualifier within the profile's file.
`describe` defaults to `main` when the command and profile leave it unset.
Same `-g`, `-p`, `-f` and exit codes as `adit query`, and
always read-only — except that `tables` and `describe` need `-p` and do
not fall back to `default_profile`. `describe -f csv` has room for the
columns only; the indexes are in `-f json`.

When a size limit leaves out tables, `tables` sets `truncated: true`
in JSON and warns on stderr for both JSON and CSV. This also applies
when filtering by database or schema. A complete list can contain
exactly 10,000 objects.

On MySQL and MariaDB, `describe --foreign-keys` returns the outgoing
foreign keys visible to the profile in a JSON `foreign_keys` array.
Each key includes its name, source and referenced tables, and column
pairs in declared order. An empty array means no foreign keys were
visible. Other engines return `adit:unsupported`.

## Keys

Mouse support is opt-in. Add `[mouse]` with `enabled = true` to the config
and restart Adit. Click panes to focus them or a tab number to switch tabs.
Click `+` to open a query tab or `×` to close the active tab. Closing a tab
with unsaved SQL asks for confirmation. In the tree, click a group's arrow
to fold or unfold it. Click other rows once to select them or twice to open
them. The wheel scrolls the tree or result grid under the pointer.

Mouse capture takes terminal text selection away. Hold Shift to select text
in terminals that support that override; otherwise set `enabled = false`.
Mouse capture is disabled again on exit, errors, panic and while `$EDITOR`
owns the terminal. With mouse support off, Adit never enables capture.

Space is the leader — not `^B` or `^P`, which tmux and Zellij take before
they reach any program running inside them.

| | |
| --- | --- |
| `␣ h j k l`, `␣ ←↓↑→`, `␣ ⇥` | move between panes |
| `␣ p` | open the config in your editor, and reload it when you close it |
| `␣ r` | toggle read-only / read-write (not under `--read-only`) |
| `␣ c` | cancel the running query |
| `␣ [`, `␣ ]` | older and newer in the query history |
| `␣ f` | find a table on any open connection |
| `␣ t`, `␣ x`, `␣ 1`-`␣ 9` | new query tab, close it, go to one |
| `␣ w` | write the query to a `.sql` file beside you |
| `␣ y` | copy the last message, for pasting into a bug report |
| `␣ q`, `^C` | quit |
| `^E` | run the whole buffer from any pane or mode |
| `Alt+Enter` | run the current statement or one complete visual selection in the editor |

A terminating semicolon belongs to the preceding statement. Whitespace
between statements selects the next one. After the last statement, the
cursor still selects that statement. Select one complete statement in
Visual mode, with or without its terminating semicolon.
Empty, whitespace-only and comment-only selections run no SQL.

Everything global is on the leader. `^E` is the one exception, because
the leader is normal-mode only — in insert mode space is a character you
are typing — and running a query mid-sentence is the point of it. `^C`
is the terminal's convention rather than ours. Query buffers are never
written to disk, so when one holds SQL you typed `^C` asks before quitting,
over anything else on screen; `^C` again answers yes. `q` and `␣ q` quit
without asking.

**Paste** — a paste is text, never keys. In the editor it goes in at the
cursor in any mode and leaves the mode as it was, as in nvim: after the
cursor in normal mode, over the selection in visual. It never opens or
accepts a completion, and one `u` takes it back. In the connection form,
the `␣f` prompt or a `/` filter it goes into the field, on one line. In
the tree and the results it does nothing, and the status line says so.
That relies on bracketed paste, which current terminals have; one without
it still sends a paste as keystrokes.

**Find** — `␣f` opens a picker over every table on every open connection.
It asks each connection for its whole table list once, rather than
searching the part of the tree you happened to expand, so a table in a
schema you have never opened is still there. Type to rank, `⏎` opens it
exactly as the tree does, and `^N`/`^P` or `↓`/`↑` move through the list.
The connection name is part of what you match,
so `pg ord` narrows to one engine, and a space means "and".

Whatever is highlighted shows its columns, types and keys beside the
list. That is a catalog lookup, never a read of the table, and it waits
for the cursor to settle before asking — holding a movement key down
should not become one query per row against somebody's production
server. Answers are kept for the session, so walking back costs nothing,
and the pane is dropped rather than squeezed on a narrow terminal.

On ClickHouse and MySQL that covers the whole server, unopened databases
included. Postgres cannot read another database from one connection, so
there it covers every schema of the database you are in, and the picker
says how many databases it has not been given a connection to rather than
leaving you to wonder why a table is missing. Open one in the tree and it
joins the index.

This is a different verb from `/`, not a better one. `/` narrows the tree
you are standing in; `␣f` jumps you to a thing you named.

**Tabs** — up to nine query buffers per connection, so a half-written
join can wait while you go and look something up. Every tab is drawn in
the editor's title with the current one marked, rather than in a tab bar
of its own: a bar would cost a row of the editor permanently. Each tab keeps its own result, its own scroll position and the connection
it came from, so a second tab is somewhere to compare two answers rather
than somewhere to lose one. A query that finishes after you have moved on
waits in the tab that asked for it; if you closed that tab, its rows are
dropped and the status line says so, never filed into a new tab that
took its number. `x` on a connection keeps its tabs' text but lets go of
their results.

Closing a tab that has a query in it asks first, and the query it closes
joins the history ring — `␣[` brings it back for the rest of the session.
`␣w` writes the query to a `.sql` file if you want it after that. Buffers are per
connection and live in memory only, like the history: a query can hold an
inlined credential, and keeping credentials out of files is the point of
the config design.

**Connections** — every configured profile is a root, open or not, with
its state on the row: `ro`/`rw`, `prod`, `idle` for one the idle sweep
closed, and the reason when one will not open. `⏎` or `o` connects,
expands a database or loads a table; `x` lets go of a connection, the
other Postgres databases opened through it included, and asks first
only if that would cancel a query it is running. `j`/`k`
move, `g`/`G` go to the top and the bottom, `/` filters across every connection at once, `s` shows a table's
columns, types, nullability and keys, `S` shows its indexes, `y` copies
the name, `r` refetches.

A Postgres database whose only schema is `public` shows its tables
directly under it, as MySQL and ClickHouse do: that level would be one
more row and indent with nothing to say. Only the drawing changes — the
SQL still names `public`, and so do completion and the picker. A second
schema brings the level back.

`m` makes a database, schema or table a favourite: it is starred and
comes first in its level, bringing what is under it along. `-` hides one
from the tree, with everything under it — for the twenty databases on a
server you never open. `H` shows hidden rows dimmed, and `-` on one puts
it back. Hidden means hidden from the tree only: the picker and
completion still find it. Both are kept between sessions in
`$XDG_STATE_HOME/adit/tree.toml` (`~/.local/state/adit/tree.toml`),
apart from the config, because a keypress wrote them and you did not. A
change re-reads the file first, so two adit windows keep each other's
marks, and a file adit cannot read is reported and never overwritten.

The tree is kept on disk too, so it draws at once. Open a connection and
the databases it had last time are there while it connects; open a
database and its schemas or tables appear before the server has
answered. Whatever came from disk says `cached` on its row until the
fresh listing replaces it, and a connection that fails takes its cached
tree away rather than leaving it to look like a working one. Nothing is
ever opened because a cache entry exists, and an entry saved before a
profile's host, database or user changed is not used. `r` refetches and
rewrites it. It lives in `$XDG_CACHE_HOME/adit/catalog`
(`~/Library/Caches/adit/catalog` on macOS), one file per profile,
readable only by you, and holds names — never a url, a user or a secret.
Those names include a production profile's tables; delete the directory
to forget them.

A database or schema that would not open says why on its own row, `✗`
and the server's words, rather than once on the status line and then
looking empty: a Postgres database whose connection `pg_hba.conf`
refuses, or a listing this role may not read. `y` on the row copies the
whole error, `⏎` tries again, and anything that works takes the mark
away. The cache remembers it as adit's own few words and the time —
`✗ 2d ago: would not open` — never the server's message, which names
the host and the user. A remembered failure never stops a retry.

Views carry a dim `view` tag, materialized views `mview`, foreign tables
`foreign`, on every engine that has them. A Postgres partitioned table is
listed once with its count — `events  12 parts` — and its partitions are
not listed at all: on a table partitioned by month they were most of the
tree. The picker carries the same tags, so `ord view` finds views.

On Postgres a schema without `USAGE` and a table without `SELECT` are
dimmed and tagged `no access`: Postgres lists names whatever your
privileges, so otherwise the first sign is a query that fails. It is a
hint, not a guard; the row still opens. MySQL already hides what you
cannot touch, and ClickHouse cannot say in the same query, so neither
marks anything.

`S` is a second view rather than more columns on the first — index rows
are not shaped like column rows. Each engine answers with its own truth:
a btree on Postgres, an index origin on SQLite, and on ClickHouse the
sorting key, partition key and any data-skipping indexes, named as what
they are. ClickHouse has no secondary index in the sense the others mean,
and an empty pane there would read as "no indexes", which is false and
the opposite of useful. `a` adds a profile, `e` edits the selected one, and `E` —
capital, and it asks — removes it from the config.

**Profiles** — the form writes one profile back into your config and
leaves the rest of the file exactly as it was, comments included. There
is no password box, and not because it is hidden: adit's config holds a
*reference* to a credential, never the credential, so the form collects a
command to run or a variable to read. A url with a password in it is
refused against anything but loopback, for the same reason. `⇥`/`↓` and
`⇧⇥`/`↑` (or `^N`/`^P`) move between fields, and `←`/`→` or `␣` cycle a
row of choices. `⏎` tests the connection before writing; `^S` writes
without testing, for when the server is simply down.

Opening a table takes you to the query pane, since `⏎` writes a `SELECT`
and runs it and the next thing you want is to edit it; `[tree]
focus_query = false` keeps you in the tree.

`␣p` opens the config in `$VISUAL`, then `$EDITOR`, then `vi`, and
reloads when the editor exits — closing any connection whose profile
changed, so the next query cannot go to the host you just edited away
from. A windowed editor needs its wait flag (`zed --wait`, `code -w`,
`subl -w`) or it returns before you have typed anything; adit notices and
says so.

`/` narrows rather than jumping to a match, and it keeps narrowing as you
type — a space separates terms, so `ord item` wants both. Opening a table
holds the filter: the tree stays narrowed, but the keys go back to the
application, so `␣` is the leader again rather than another character in
the query. A cursor after the query in the title says which state it is
in, `/` resumes typing where you left off, and `esc` clears.

There is no switch verb: navigating the tree is the interface, and
connecting is what happens when you open a node. The one picker, `␣f`,
finds a table on the connections already open; it opens none of its own.

**`--read-only`** makes a whole run refuse writes, whatever the config
says — profile, `default_access` and `␣r` all lose to it, and the bar
says `ro locked` so the key refusing is not a mystery. There is
deliberately no `--read-write` to match: loosening stays a deliberate
keystroke on the connection in front of you, and a flag that grants
writes is a flag that ends up in a shell alias.

**Query** — modal vim editing via [edtui](https://github.com/preiter93/edtui),
with SQL highlighted from the palette so it follows your terminal's colours.
Completion appears as you type — two characters of a word, or straight
away after `alias.`, or at once with `^N`/`^P`, which also move through
it, as `↓`/`↑` do — and `⇥` or `⏎` accepts it. Tables and columns come
from the connection you are on; `esc` dismisses it without leaving
insert. After `f` or `t` the next key is the character to find — `fq`,
`f␣` and `fй` find a `q`, a space and a `й` — and `esc` gives the motion
up. edtui has no `F` or `T`: the character after one is dropped, and the
status line says so.

**Results** — `j`/`k` by row, `h`/`l` by column, `g`/`G` to the first and
last row, `0` back to the first column, `y`/`Y` copy a cell or a row (after
a failed query, `y` copies the whole error), `e` copies the whole result as
CSV, `w` writes it to a file. A row is tab separated, with a cell that
holds a tab or a line break quoted the way spreadsheets read one; a copy or
export that holds a cell cut by the size cap says so.

Switching to a writable connection on a profile marked `production = true`
asks first. Nothing else does.

## Non-goals

These are not "later", they are **no**, so that the shape of the tool stays
predictable:

- **editing data in the grid** — this is a client for reading and running
  SQL
- **schema diff, migrations, query plan visualisation** — DataGrip does
  these well and this is not competing there
- **a database management UI** — creating users, granting, tuning. The
  Rust attempt with the most stars died of exactly this drift.

## Development

```sh
mise run check   # formatting, Clippy, unit and process tests without Docker
mise run up      # the local ClickHouse/Postgres/MySQL stack
mise run smoke   # the checks that need real servers
mise run mariadb-check # start MariaDB and run its ignored regression tests
mise run full-check # check, smoke and mariadb-check in sequence (Docker required)
```

`mise run hooks` installs the pre-commit hook. `mise run install-on-commit`
adds an opt-in hook that attempts to reinstall `adit` in the background.
Check `.git/adit-install.log` if the build is still running or failed.
For a verified update from this checkout, install in the foreground and
compare the installed executable with the build:

```sh
cargo install --path . --locked --force --bin adit --target-dir target &&
  cmp target/release/adit "$(mise which adit)"
```

`mise run check` and the pre-commit hook run the same fast gates. The tests
use disposable SQLite files and loopback stubs without database servers.
The fixture checks report the results of each assertion:

| | |
| --- | --- |
| `--readonly-check` | every write path is refused, with a passing control so the check can fail |
| `--cancel-check` | the statement is gone from the server, counted server-side before and after, on quit too |
| `--switch-check` | connections are reused, idle ones closed and reopened, catalogs stay apart |
| `--structure-check` | one structure view over three catalogs |
| `--index-check` | the picker's table index: one query per connection finds what the tree finds |
| `--query-check` | `adit query` against real servers: whatever an agent writes, the database does not change |
| `--sqlite-check` | SQLite's two read-only layers, each proved on its own |
| `--cross-engine-check` | one value, read from three engines, is one value |
| `--stream-check` | a query that fails after its first rows is an error; a result far past the cap stops there, in rows and in memory |
| `--dump` | the catalog and a sample query, headless; `--expect-precision` fails without the fixture's exact decimals |
| `--key-probe` | what your terminal reports per keypress, interactively — useful in a bug report |

`mise run smoke` runs the database checks in the table. The interactive
`--key-probe` is run separately. The GitHub Actions workflow is configured
to run the same fixture checks, with stable Rust for the fast checks and
a separate build at the minimum supported Rust version (1.98).
Local development uses the 1.99 series pinned by mise. This checkout has
no remote, so validation runs locally.

The CI database job also starts the optional MariaDB fixture and runs
`cargo test --all-features mariadb_ -- --ignored`: adapter deadlines,
read-only enforcement, statement splitting and foreign-key metadata. `mise run full-check`
includes this gate locally; missing/unhealthy fixtures or failed assertions
fail validation. Ordinary `cargo test` and the pre-commit hook keep these tests
ignored so they remain usable without database servers.

Every check carries a negative control. Two of them were once found to be
incapable of failing at all, which is the same as not existing.

## Licence

MIT or Apache-2.0, at your option.

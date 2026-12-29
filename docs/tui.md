# Terminal guide

Run `adit --demo` to explore a read-only SQLite database with sample
customers, orders and items. To use your own database, start `adit` with
a [configured profile](config.example.toml).

```sh
adit -p shop --read-only
adit -p shop --sql 'select count(*) from orders'
adit -p shop --sql-file report.sql
```

`--sql` and `--sql-file` fill the editor. Press Ctrl+E to execute the buffer.
With no config, press Space then `p` to create the example file.

## First query

1. In the connections pane, move with `j` and `k`. Press Enter to open
   the profile, expand a database and preview a table.
2. In the editor, press `i` to insert text and Esc to return to Normal
   mode. Press Alt+Enter to run the statement under the cursor.
3. Press Space then `j` to move down to results. Use `h` and `l` to scroll
   columns. Press `y` to copy a cell or `Y` to copy a row.

To open a table on another connection while a query runs, wait for it
to finish or press Esc to cancel it first. Each PostgreSQL database has
its own connection.

Opening another table replaces an untouched generated preview. Once
you edit the query or supply SQL at startup, opening a table inserts
its name into your text instead.

## Global shortcuts

In Normal mode, press Space to see the available commands. The menu
stays open until you choose a command or press Esc.

| Keys | Action |
| --- | --- |
| Space then `h j k l` or an arrow | Focus the pane in that direction |
| Space then Tab | Cycle panes |
| Space then `f` | Find a table across open connections |
| Space then `p` | Edit and reload the config |
| Space then `r` | Switch between read-only and writable access |
| Space then `c` | Cancel the running query |
| Space then `[` or `]` | Move through query history and back to the draft |
| Space then `t`, `x` or `1`–`9` | Open, close or select a query tab |
| Space then `w` | Save SQL in the current directory |
| Space then `y` | Copy the last status message |
| Ctrl+E | Run the entire buffer from any pane |
| Alt+Enter | Run the current statement or one complete Visual selection |
| Ctrl+C | Quit, asking first if unsaved SQL would be lost |
| `q` in Normal mode or Space then `q` | Quit without a save prompt |

A second Ctrl+C confirms quitting. Query history and unsaved buffers
live in memory. Closing a tab with SQL asks for confirmation and adds
the query to history. Use Space then `[` to recover it during the session.

## Connections and tables

| Key | Action in the tree |
| --- | --- |
| `j`, `k`, `g`, `G` | Move down, up, to the first row or to the last row |
| Enter or `o` | Connect, expand, preview or retry a failed lookup |
| `b` | Browse a PostgreSQL table in a new read-only tab |
| `/` | Filter the tree by one or more space-separated terms |
| `s`, `S` | Inspect columns and keys, or indexes |
| `y` | Copy the qualified name or the error on a failed row |
| `r` | Refresh the listing |
| `x` | Disconnect the profile, including its open PostgreSQL databases |
| `m` | Toggle a favorite and move it to the top of its level |
| `-`, `H` | Toggle a hidden row, or show hidden rows |
| `a`, `e`, `E` | Add, edit or remove a profile |

A filter stays active after you open a table. Press `/` to resume typing
or Esc to clear it. Space then `f` searches beyond expanded branches.
For PostgreSQL, open each database you want to search. In the picker,
use Ctrl+N and Ctrl+P to move, Enter to open. The preview shows metadata.

`cached` marks a listing loaded from disk while Adit requests current
metadata. A `partial` tag on a database or schema means its table list is
incomplete. The tag stays with a cached list until a complete refresh.
The picker reports its own coverage. Press `r` in the tree to refresh
the profile and rebuild its search index the next time you open the picker.

PostgreSQL's `no access` label reflects the privileges reported
by the server. Hiding a table only changes the tree. Search and completion
can still find it. See [local state](../SECURITY.md#local-state) for storage paths.

### Browse PostgreSQL rows

Each Browse tab keeps its own filter and sort settings. Opening a SQL
preview or recalling history from Browse uses a new SQL tab. At the
nine-tab limit, close a tab first.

If the connection closes, changes access or points to a different
target, its Browse tabs discard their rows and filters. The tab stays
visible. Press `b` on the table to browse again or Space then `x` to
close the old tab. SQL buffers keep their text.

Open the database read-only and press `b` on a table. The first page is
unordered. The top pane shows the target, generated SQL, bound values and
selected cell. Enter on a table still opens the usual SQL preview.

1. Press `f`. Use Tab or ↑/↓ to move between fields and ←/→ to choose a
   column or direction. Select `—` to clear a column.
2. Choose an equality filter such as `symbol`, type `BTCUSDT` in the value
   field and order by `snapshot_time` descending. Add a second sort column
   to break ties. Enter applies the draft on page one. To switch symbols,
   press `f`, Ctrl+U, type the new symbol and press Enter. The order stays.
3. Use `[` and `]` to page, `r` to refresh and Esc to cancel. A failed or
   cancelled request keeps the previous rows. Space then `[` or `]` still
   navigates SQL history, opening a SQL tab from Browse.

Equality supports text, varchar, smallint, integer, bigint, boolean
(`true` or `false`) and UUID. Values are bound as data. Type text without
SQL quotes. Sorting and filtering run on the server before the limit.
Paging requires a sort. Ties and concurrent changes can shift page
boundaries, and deep offsets cost more because PostgreSQL skips more rows.

Each page shows up to 25 rows. Adit fetches one extra row to detect the
next page. If the retention cap prevents that check, the next page is
unknown and forward paging stops. Copy and CSV export use only the
visible page, with the usual [result caveats](#editor-and-results).

### Editing profiles

Use Tab and Shift+Tab to move between fields and the arrow keys to change
choices. Enter tests the connection before saving. Ctrl+S saves without
testing. Use an environment variable or a command for the password.

Space then `p` uses `$VISUAL`, `$EDITOR` or `vi`, in that order. Configure a
graphical editor to wait for the file to close, for example `zed --wait`.
Reloading closes connections whose settings changed.

## Editor and results

- Completion appears after two characters or after `alias.`. Ctrl+N and
  Ctrl+P open the list and move through it. Tab or Enter accepts a
  suggestion. Esc dismisses it without leaving Insert mode. Column
  suggestions use the active connection. If loading fails, press Ctrl+N
  with the list closed to retry.
- For Alt+Enter, a semicolon belongs to the preceding statement. Whitespace
  between statements selects the next one. After the last statement, the
  cursor selects that statement. A Visual selection must contain one
  complete statement. Empty and comment-only selections run nothing.
- In terminals supporting bracketed paste, pasted text is a single edit.
  Undo with `u`. Other terminals may deliver the paste as keystrokes.
- In results, `j` and `k` move between rows, `g` and `G` jump to the ends,
  and `0` returns to the first column. `y` copies the leftmost visible
  cell or a query error. `Y` copies a tab-separated row.
- Press `e` to copy the retained result as CSV or `w` to write it to a
  file. Check for [result limits](cli.md#reading-json-results) and NULL
  warnings before sharing an export.

## Access and transactions

`--read-only` locks the entire run. A read-only group also prevents
switching its members to writable access. With neither lock in effect,
Space then `r` reopens the connection at the new access level. The choice
can carry over when switching profiles. Making a production profile
writable requires confirmation. Check the profile and `ro` or `rw` indicator
before executing SQL. Use `-g NAME` to limit which profiles are available.

Each connection has up to nine tabs with separate SQL, results and
scroll positions. **Writable tabs share one SQL session** on PostgreSQL,
MySQL, MariaDB and SQLite. A transaction started in one tab can be
committed or rolled back in another. PostgreSQL uses a separate session
per database. ClickHouse sends independent HTTP requests.

Only one user query runs at a time on a shared session. Switching away
keeps the session open, even after a commit. Finish transactions explicitly.
Disconnecting, changing access or profile settings, and exiting can
discard uncommitted changes. A cancellation, timeout or transport failure
can leave the session marked `session lost · reconnect`. Disconnect with
`x` and reopen before running more SQL. Verify the outcome of any pending
write before retrying.

## Mouse and appearance

Enable `[mouse]` with `enabled = true` and restart. Click a pane or tab to
focus it, `+` or `×` to open or close a tab, and a group arrow to fold it.
Single-click a tree row to select it and double-click to open it. The
wheel scrolls the tree or results under the pointer.

Mouse capture can override terminal text selection. Hold Shift if your
terminal supports it. The [example config](config.example.toml) lists
theme roles, keyboard layouts, tree behavior and history settings.

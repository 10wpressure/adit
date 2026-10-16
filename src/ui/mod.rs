//! Three panes: catalog, editor, results. The render loop never awaits a
//! query; work is spawned and reports back over a channel.
//!
//! Every spawned reply carries the `Generation` it started under. After a
//! profile switch, replies from the connection the user left are dropped —
//! without that, a slow catalog fetch would populate the new profile's tree
//! with the old profile's databases, which looks like a glitch rather than
//! the wrong server.

mod cache;
mod catalog;
mod clip;
pub mod complete;
pub mod csv;
mod draw;
mod filter;
pub mod form;
pub mod history;
mod keys;
pub mod langmap;
mod leader;
mod marks;
mod paste;
pub mod picker;
mod restore;
mod sql;
pub mod tabs;
pub mod theme;
pub mod workspace;

use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream, KeyEventKind};
use edtui::{EditorEventHandler, EditorState, Lines};
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::conn::{Generation, IDLE_TIMEOUT, ProfileRow, Registry, SWEEP_EVERY};
use crate::db::{Access, Db, QUERY_TIMEOUT, QueryResult, SHUTDOWN_GRACE};
use catalog::Catalog;
use keys::Focus;

/// Everything a spawned task reports back.
/// Which connection a reply came from, and whether that connection is
/// still the one by that name.
///
/// The profile is how a reply finds its catalog; the epoch is how a reply
/// from a connection that has since been closed, reopened or swapped gets
/// dropped. A single global counter did both jobs while only one
/// connection could be live, and is exactly wrong once two can load their
/// catalogs at the same time — it would discard one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    profile: String,
    epoch: Generation,
}

impl Origin {
    /// For work that belongs to no connection. The preview messages carry
    /// this because they are taken before the epoch guard; it must never
    /// be used for anything the guard is meant to protect.
    fn anywhere() -> Self {
        Self {
            profile: String::new(),
            epoch: Generation::FIRST,
        }
    }
}

enum Msg {
    /// tagged with the connection it ran on
    Work(Origin, Work),
    /// the idle sweep closed these; not tied to any query
    Closed(Vec<String>),
}

/// `(database, qualifier, name)` per table, and whether the row cap cut
/// the list short.
type Index = (Vec<(String, String, crate::db::Relation)>, bool);

/// Which table a preview is of. The connection is the profile, not the
/// conn key, for the same reason candidates carry the profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Preview {
    pub connection: String,
    pub database: String,
    pub qualifier: String,
    pub name: String,
}

/// How long the selection must sit still before the preview is worth a
/// round trip.
///
/// Telescope previews a file read, which is free and local. This is a
/// query against a database, so holding `^N` down in a picker over a big
/// server would be a denial of service we wrote. A tenth of a second is
/// below the threshold where a pause is noticed and far above the rate
/// a held key repeats at.
const PREVIEW_AFTER: std::time::Duration = std::time::Duration::from_millis(120);

enum Work {
    Databases(Vec<String>),
    /// `(database, qualifier, relations)`. The database is carried
    /// because `public` names a schema in every Postgres database.
    Tables(String, String, Vec<crate::db::Relation>),
    /// a database's schemas, where the engine has them
    Schemas(String, Vec<crate::db::Schema>),
    /// columns of one table, fetched because completion asked
    Columns(String, String, Vec<String>),
    /// every table on one connection, fetched because the picker asked.
    /// `Err` and the truncation flag both reach the overlay: a failure
    /// cached as an empty index would drop that connection out of the
    /// picker for the rest of the session, and a short one looks exactly
    /// like a server with fewer tables.
    Index(Result<Index, String>),
    /// the debounce expiring: the selection has been still long enough to
    /// be worth a round trip. Carries the generation it was armed with, so
    /// a tick for a selection you have already moved off is discarded
    /// without querying anything.
    PreviewDue(u64, Preview),
    /// a preview's columns, for the table it was asked about
    /// boxed like `Query`: a result is the one large thing a message
    /// carries, and every message is the size of the largest
    Previewed(Preview, Box<Result<QueryResult, String>>),
    /// a profile was written, or could not be: the name, or why not
    ProfileSaved(Result<String, String>),
    /// a query outcome, success or failure — the one thing that clears
    /// `running`, so a catalog reply arriving mid-query cannot silently
    /// discard the handle that would have cancelled it
    Query(Box<Result<QueryResult, String>>),
    Status(String),
    /// the profile list changed under us
    Profiles(Vec<ProfileRow>),
    Connected(String, Arc<Db>),
    /// a connection would not open: its name, why, and the server's
    /// error, whose message is short enough for a row
    SwitchFailed(String, String, crate::db::ServerError),
    /// a database's schemas or a level's tables could not be listed
    ListFailed(Unlisted),
    Reopened(Access, Arc<Db>),
    ReopenFailed(Access, String),
}

/// What could not be listed: a database's schemas (no qualifier) or a
/// level's tables, why, and the server's code where one survived.
pub struct Unlisted {
    pub database: String,
    pub qualifier: Option<String>,
    pub why: String,
    pub code: Option<String>,
}

fn verbose(a: Access) -> &'static str {
    match a {
        Access::ReadOnly => "read-only",
        Access::ReadWrite => "read-write",
    }
}

// four named flags on a UI state struct, not four positional parameters:
// the lint guards against calls whose arguments can be swapped, and there
// are none here. Grouping them would add a layer without removing a risk.
#[allow(clippy::struct_excessive_bools)]
struct App {
    /// one per profile; there is no shared cache to leak between connections
    catalogs: HashMap<String, Catalog>,
    /// the cursor and the filter, over every connection at once. The
    /// cursor is deliberately *not* `active`: moving it must not carry
    /// the query buffer to another database.
    workspace: workspace::Workspace,
    /// favourites and hidden rows, kept between sessions
    marks: marks::Marks,
    /// `adit -g`: the groups this run is limited to, shown on the status
    /// bar the whole time — a scope you forget you are in is the failure
    scope: Vec<String>,
    /// where the catalog cache lives; `None` keeps it off disk, which is
    /// what every test gets, so no test writes into a real cache
    cache_dir: Option<std::path::PathBuf>,
    /// every open connection, not only the one the editor runs against,
    /// so an action on a row in another connection's subtree acts on
    /// that connection rather than on this one.
    dbs: HashMap<String, Arc<Db>>,
    /// a secondary database whose connection is being opened, and the
    /// database to load schemas for once it is. Without it `Connected`
    /// would reload the database list and wipe the tree it is part of.
    pending_schemas: HashMap<String, String>,
    /// why a connection would not open, kept per profile so its row can
    /// say so. A tunnel that is down, a password command that failed, a
    /// read-only guard the server would not agree to — all arrive here,
    /// and all used to be a status line that the next keystroke erased.
    failed: HashMap<String, String>,
    /// which connection the editor runs against, as a connection name:
    /// `profile`, or `profile/database` where Postgres has opened a
    /// second database. The tree, the catalogs and the epochs are all
    /// keyed by *profile*, so this is split wherever one is wanted.
    active: String,
    /// snapshotted once: drawing a frame must never wait on the registry lock
    profiles: Vec<ProfileRow>,
    /// per connection, because two can be loading at once
    epochs: HashMap<String, Generation>,
    /// what this connection may do; shown so the pane never has to be
    /// trusted on faith
    access: Access,
    /// every colour in the UI, by role. Widgets ask for meaning.
    theme: theme::Palette,
    langmap: langmap::LangMap,
    /// close the previous database or schema when another opens
    fold_others: bool,
    /// go to the query pane when a table is opened
    focus_query: bool,
    /// `--read-only`: a floor for this run that `␣r` cannot lift. Carried
    /// on `App` because the registry is behind an async lock and this
    /// never changes after startup.
    read_only_lock: bool,
    /// the overlay, while it is up
    picker: Option<picker::Picker>,
    /// the add-or-edit-a-profile form, while it is up
    form: Option<form::Form>,
    /// a save is out: the connection is being tested, or the file written
    saving: bool,
    /// the text last written with `␣w`, or given by `--sql` or
    /// `--sql-file`, so closing a tab and quitting can tell a query that
    /// is only in memory from one that also exists outside adit
    saved_sql: String,
    /// `␣p`: hand the terminal to `$EDITOR` at the next frame. Set here
    /// and acted on by the event loop, which is the only place that owns
    /// the terminal and can give it back.
    edit_config: bool,
    /// every table per connection, fetched once. The tree's lazy fetch is
    /// right for browsing and wrong for searching, so the picker keeps its
    /// own and they do not share a cache.
    index: HashMap<String, Vec<(String, String, crate::db::Relation)>>,
    /// connections whose index failed, so asking again is a retry rather
    /// than a cache hit on nothing
    failed_index: HashSet<String>,
    /// what to tell the user about an index, per connection: a failure, or
    /// a row cap that cut it short
    index_notes: HashMap<String, String>,
    /// structure per previewed table, kept for the session. A picker is
    /// walked back and forth, so the second visit should cost nothing.
    pub(crate) previews: HashMap<Preview, Result<QueryResult, String>>,
    /// bumped every time the selection moves, so a debounce tick armed for
    /// the row you have left is discarded rather than queried
    preview_generation: u64,
    /// what a fetch is out for, so the pane can say so
    pub(crate) preview_fetching: Option<Preview>,
    /// whole buffers you have had, which is not edtui's undo
    history: history::History,
    /// The active connection's query. The others are parked.
    editor: EditorState,
    /// One buffer per connection, so a query survives a trip to another
    /// server. Keyed by profile rather than by table: a join over three
    /// tables belongs to no one of them, and any rule that picks one sends
    /// you looking for the query where it is not.
    ///
    /// The `EditorState` is moved rather than copied, so each connection
    /// keeps its own undo history too.
    /// several buffers per connection; the live one is `editor`
    tabs: HashMap<String, tabs::Tabs>,
    /// The text adit wrote into the buffer: a table's preview, the
    /// placeholder, a query carried to a new connection. While the buffer
    /// still reads exactly this it is adit's to replace; once it differs,
    /// by any edit at all, it is the user's.
    ///
    /// Text rather than a flag, because a flag has to be cleared by every
    /// path that edits — typing, `dd`, `p`, undo — and the one that was
    /// missed lost the user's query for good.
    ours: Option<String>,
    events: EditorEventHandler,
    /// `F` or `T` was pressed, which edtui does not have: the next key is
    /// the character they would have found, and is dropped rather than
    /// read as a command — `Fq` quitting is what this is for
    skip_char: bool,
    result: QueryResult,
    /// which profile produced `result`, so a stale grid is labelled rather
    /// than silently attributed to the connection now selected
    result_from: String,
    /// why the query behind the pane failed. Set, it is drawn instead of
    /// the grid: the previous result left on screen under a failed query
    /// looks like that query's answer.
    result_error: Option<String>,
    /// the tab the running query was started on. One query runs at a
    /// time, so one is enough. A result that outlives a tab switch is
    /// parked in the tab that asked for it. A `result_tab` field existed
    /// to label that case while the grid was shared; giving each tab its
    /// own grid removed the sharing and the label with it.
    query_tab: usize,
    widths: Vec<u16>,
    col_offset: usize,
    /// The selected row and the first one drawn. Owned here rather than left
    /// to `TableState` because ratatui's `Table` materialises every row it
    /// is handed: ten thousand of them cost 95 ms a frame in a debug build,
    /// which is a keystroke you can watch arrive. Only the visible window is
    /// built now, so typing no longer slows down with the result size.
    row: usize,
    row_offset: usize,
    /// how many rows the last frame had room for; `draw` knows it, the key
    /// handlers need it to scroll
    visible_rows: usize,
    /// bumped whenever the grid is replaced, so the pane can tell a new
    /// result from the same one drawn again
    result_epoch: u64,
    /// what each pane looked like last frame. A pane whose appearance has
    /// not changed is left to the ordinary diff instead of being re-sent
    /// whole: an idle frame was emitting 2.7 kB, nearly all of it a results
    /// grid nobody had touched, on every keystroke in the editor.
    drawn: draw::Drawn,
    status: String,
    focus: Focus,
    busy: bool,
    /// set while a query is in flight: (`query_id`, cancel handle)
    running: Option<(String, CancellationToken)>,
    /// a question the next keypress answers
    confirm: Option<Confirm>,
    /// the completion menu, open only in the editor's insert mode
    menu: Option<complete::Menu>,
    /// the leader is pending: the next key is a command, not input
    leader: bool,
    /// set by `<space>q`, since a leader command cannot break the loop
    quit: bool,
}

/// Making a production connection writable is one keystroke away from a
/// mistake, so it asks first. Tightening never does.
pub(crate) struct Confirm {
    pub question: String,
    pub(crate) action: Pending,
}

/// What a `y` would do. Two things ask before acting, and they are not
/// the same kind of thing, so the answer has to carry which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pending {
    /// reopen the connection at this access level
    Reopen(Access),
    /// let go of this connection, cancelling the query it is running
    Disconnect(String),
    /// remove this profile from the config file
    DeleteProfile(String),
    /// close the current tab, discarding the query in it
    CloseTab,
    /// quit, though buffers hold SQL that is written nowhere else
    Quit,
    /// write the reference config at this path, where there is none.
    /// The path is carried rather than recomputed so the question and
    /// the action cannot disagree about which file they mean.
    CreateConfig(std::path::PathBuf),
}

impl App {
    /// The database this connection cannot see past, where there is
    /// one. `None` on `ClickHouse` and `MySQL`, which can name any database
    /// in a query.
    fn bound_database(&self) -> Option<String> {
        self.db()
            .and_then(|d| d.connected_database().map(str::to_owned))
    }

    /// The profile the editor's connection belongs to.
    fn active_profile(&self) -> &str {
        crate::conn::split_conn(&self.active).0
    }

    /// The connection the editor runs against, if it is open.
    fn db(&self) -> Option<Arc<Db>> {
        self.dbs.get(&self.active).cloned()
    }

    /// The active connection's tree, if it has one yet.
    fn catalog(&self) -> Option<&Catalog> {
        self.catalogs.get(&self.active)
    }

    fn sql(&self) -> String {
        text_of(&self.editor)
    }

    /// The buffer is adit's from here on, as it reads now: read back from
    /// the editor rather than taken from the string it was built from, so
    /// anything `Lines` does to that string cannot make the two differ.
    fn wrote(&mut self) {
        self.ours = Some(self.sql());
    }

    /// How many buffers hold SQL the user wrote, which quitting loses:
    /// buffers live only in memory. One counts, in any tab of any
    /// connection, unless it is blank, still what adit put there, or the
    /// text that exists elsewhere already — what `␣w` last wrote, or what
    /// `--sql` and `--sql-file` gave.
    pub(crate) fn unsaved(&self) -> usize {
        let theirs = |text: &str, ours: Option<&str>| {
            !text.trim().is_empty() && ours != Some(text) && text != self.saved_sql
        };
        let sql = self.sql();
        let live = theirs(&sql, self.ours.as_deref());
        let parked = self
            .tabs
            .values()
            .flat_map(tabs::Tabs::parked)
            .filter(|p| theirs(&text_of(&p.editor), p.ours.as_deref()))
            .count();
        usize::from(live) + parked
    }

    /// `^C` with SQL that quitting would lose: ask, in place of whatever
    /// else was being asked. A second `^C` answers it.
    pub(crate) fn ask_quit(&mut self) {
        // a leader left pending under the question would take the key
        // after the answer as a command, `q` among them
        self.leader = false;
        let n = self.unsaved();
        let held = if n == 1 {
            "a buffer holds SQL".to_owned()
        } else {
            format!("{n} buffers hold SQL")
        };
        self.confirm = Some(Confirm {
            question: format!("quit? {held} that is saved nowhere  y / n"),
            action: Pending::Quit,
        });
    }

    /// Whether opening a table may replace the buffer: it is empty, or it
    /// is still exactly what adit wrote.
    fn replaceable(&self) -> bool {
        let sql = self.sql();
        sql.trim().is_empty() || self.ours.as_deref() == Some(sql.as_str())
    }

    /// Recompute the drawn tree. Cheap, and done every frame and before
    /// every key, so the list and the catalogs behind it cannot drift.
    fn rebuild_workspace(&mut self) {
        self.workspace
            .rebuild(&self.profiles, &self.catalogs, &self.marks);
    }

    /// Park the active connection's query and bring out `to`'s.
    ///
    /// A connection never visited inherits whatever is on screen, so the
    /// first switch does not blank the editor — running the same query
    /// against another server is a thing people do deliberately. After
    /// that it is that connection's own text.
    fn swap_buffer(&mut self, to: &str) {
        if to == self.active {
            return;
        }
        let live = self.take_live();
        // read after `take_live`, which may have restored an abandoned draft
        let carried = text_of(&live.editor);
        self.tabs.entry(self.active.clone()).or_default().park(live);

        // A connection never visited inherits what is on screen rather
        // than blanking: running the same query against another server
        // is a thing people do deliberately. A new *tab* does not —
        // asking for one means asking for a blank one.
        let next = self
            .tabs
            .entry(to.to_owned())
            .or_default()
            .take_current()
            .unwrap_or_else(|| {
                let editor = EditorState::new(Lines::from(carried.as_str()));
                tabs::Parked {
                    // adit put it there, so until it is edited a table
                    // opened here may replace it, as it always could
                    ours: Some(text_of(&editor)),
                    editor,
                    // the text carries over; the grid does not. It belongs
                    // to the connection that produced it, which is the one
                    // being left.
                    grid: tabs::Grid::default(),
                }
            });
        self.put_live(next);
    }

    /// Move within this connection's tabs. `what` decides which.
    ///
    /// The live buffer is handed to `tabs` and comes back either way: a
    /// refused move returns it untouched, which is why these methods
    /// return a `Result` rather than an `Option`.
    /// `␣w`. Asks first when there is a query in the tab: closing
    /// discards that buffer, and nothing else in adit destroys text
    /// without a question. Reported as "I pressed ␣t, ␣w, and the query
    /// is gone", which is exactly what it did.
    fn ask_close_tab(&mut self) {
        let (at, of) = self.tab_position();
        // nothing to ask about when nothing will happen, and nothing to
        // discard when the buffer is blank
        let sql = self.sql();
        // nothing to ask about when nothing will happen, nothing to
        // discard when the buffer is blank, and nothing lost when `␣w`
        // has already put this exact text on disk
        if of <= 1 || sql.trim().is_empty() || sql == self.saved_sql {
            self.tab(TabAction::Close);
            return;
        }
        self.confirm = Some(Confirm {
            question: format!(
                "close tab {at}? ␣[ brings the query back, ␣w writes it to a file  y / n"
            ),
            action: Pending::CloseTab,
        });
    }

    fn close_tab(&mut self) {
        // Into the ring before it goes. The ring is already "the query
        // buffers you have had" and it already survives the session, so a
        // closed tab is recoverable with `␣[` rather than gone — which is
        // most of what persisting them would have bought, without the
        // decision about writing SQL to disk.
        let sql = self.sql();
        let here = self.active.clone();
        self.history.remember(&sql, &here);
        self.tab(TabAction::Close);
    }

    fn tab(&mut self, what: TabAction) {
        let live = self.take_live();
        let slot = self.tabs.entry(self.active.clone()).or_default();
        let moved = match what {
            TabAction::New => slot.open_new(live),
            TabAction::Close => slot.close_current(live),
            TabAction::Go(n) => slot.switch_to(n, live),
        };
        let (at, of) = (slot.current(), slot.count());

        match moved {
            Ok(parked) => {
                // the grid comes with it: a tab holds its own result now,
                // which is what a second tab is for
                self.put_live(parked);
                // asking for a tab is asking to be in it; from the results
                // pane the only visible effect would otherwise be the
                // title changing. A refused move does not steal focus.
                self.focus = Focus::Editor;
                self.status = format!("tab {at} of {of}");
            }
            Err(parked) => {
                self.put_live(parked);
                self.status = match what {
                    TabAction::New => format!("{} tabs is the limit", tabs::MAX),
                    TabAction::Close => "the last tab stays open".into(),
                    TabAction::Go(n) => format!("no tab {n}"),
                };
            }
        }
    }

    /// Take the live buffer out of the editor, for parking it elsewhere.
    ///
    /// Every switch away from a buffer goes through here, so that ending a
    /// history walk is not something each caller has to remember: see
    /// `History::end_walk` for what a walk left open would do.
    fn take_live(&mut self) -> tabs::Parked {
        if let Some(draft) = self.history.end_walk(&self.sql()) {
            self.editor = EditorState::new(Lines::from(draft.as_str()));
            // the draft is the user's own text, not something adit wrote
            self.ours = None;
        }
        tabs::Parked {
            editor: std::mem::replace(&mut self.editor, EditorState::new(Lines::from(""))),
            ours: self.ours.take(),
            grid: self.take_grid(),
        }
    }

    /// The result pane's state, out of `App` and into something parkable.
    fn take_grid(&mut self) -> tabs::Grid {
        tabs::Grid {
            result: std::mem::take(&mut self.result),
            widths: std::mem::take(&mut self.widths),
            col_offset: std::mem::take(&mut self.col_offset),
            row: std::mem::take(&mut self.row),
            row_offset: std::mem::take(&mut self.row_offset),
            from: std::mem::take(&mut self.result_from),
            error: self.result_error.take(),
        }
    }

    fn put_live(&mut self, parked: tabs::Parked) {
        self.editor = parked.editor;
        self.ours = parked.ours;
        self.put_grid(parked.grid);
    }

    fn put_grid(&mut self, grid: tabs::Grid) {
        self.result = grid.result;
        self.widths = grid.widths;
        self.col_offset = grid.col_offset;
        self.row = grid.row;
        self.row_offset = grid.row_offset;
        self.result_from = grid.from;
        self.result_error = grid.error;
        // the pane is a different thing now, even if it is now empty
        self.result_epoch += 1;
    }

    /// A query finished. The grid goes to the tab that asked for it.
    ///
    /// A result can arrive after a tab switch. Park it on the original
    /// tab so the rows are there when the user returns.
    fn result_arrived(&mut self, r: QueryResult) {
        let note = describe(&r);
        let grid = tabs::Grid {
            widths: draw::column_widths(&r),
            result: r,
            from: self.active.clone(),
            ..tabs::Grid::default()
        };
        self.deliver(grid, note);
    }

    /// A query failed. The reason replaces the grid in the tab that asked,
    /// exactly where its rows would have gone.
    fn query_failed(&mut self, why: String) {
        let grid = tabs::Grid {
            from: self.active.clone(),
            error: Some(why.clone()),
            ..tabs::Grid::default()
        };
        self.deliver(grid, why);
    }

    /// Put a finished query's grid in the tab that ran it, and say so.
    fn deliver(&mut self, grid: tabs::Grid, note: String) {
        let wanted = self.query_tab;
        let grid = match self.tabs.get_mut(&self.active) {
            Some(tabs) => match tabs.put_grid(wanted, grid) {
                Ok(()) => {
                    self.status = format!("{note} · in tab {wanted}");
                    return;
                }
                // it is this tab, or that tab is gone: show it here rather
                // than dropping rows somebody waited for
                Err(grid) => grid,
            },
            None => grid,
        };
        self.put_grid(grid);
        self.status = note;
    }

    /// Drop the result grid, for a move that leaves the query behind.
    ///
    /// The selection goes with it: a row index kept across a clear points
    /// into rows that are gone.
    fn clear_grid(&mut self) {
        self.result = QueryResult::default();
        self.result_error = None;
        self.result_epoch += 1;
        self.widths.clear();
        self.col_offset = 0;
        self.row = 0;
        self.row_offset = 0;
    }

    /// Open connections whose index has not arrived yet. Computed rather
    /// than counted down, so a reply dropped by the epoch guard does not
    /// leave the overlay saying "indexing" for ever.
    fn indexes_pending(&self) -> usize {
        self.dbs
            .keys()
            .filter(|c| !self.index.contains_key(*c) && !self.failed_index.contains(*c))
            .count()
    }

    /// Databases adit knows exist but has no connection to, and so cannot
    /// index.
    ///
    /// Only Postgres: `system.tables` and `information_schema.tables` are
    /// server-wide, so on the other two engines an unopened database is
    /// still in the index. Postgres cannot read another database from this
    /// connection at all, so those tables are genuinely not searchable
    /// until that database is opened — and the picker has to say so rather
    /// than quietly not offering them.
    pub(crate) fn unindexed_databases(&self) -> usize {
        self.dbs
            .iter()
            .filter(|(_, db)| db.capabilities().has_schemas)
            .map(|(name, db)| {
                let (profile, _) = crate::conn::split_conn(name);
                let bound = db.connected_database();
                self.catalogs.get(profile).map_or(0, |c| {
                    c.nodes
                        .iter()
                        .filter(|n| match n {
                            catalog::Node::Database { name, .. } => {
                                Some(name.as_str()) != bound
                                    && !self
                                        .dbs
                                        .contains_key(&crate::conn::conn_key(profile, Some(name)))
                            }
                            _ => false,
                        })
                        .count()
                })
            })
            .sum()
    }

    /// The group a connection's profile is drawn under, if any.
    fn group_of(&self, connection: &str) -> Option<String> {
        let (profile, _) = crate::conn::split_conn(connection);
        self.profiles
            .iter()
            .find(|p| p.name == profile)
            .and_then(|p| p.group.as_ref())
            .map(|g| g.name.clone())
    }

    /// Open the picker over every table on every open connection, asking
    /// the ones that have not been indexed yet.
    fn open_picker(&mut self, tx: &mpsc::Sender<Msg>) {
        let mut candidates = Vec::new();
        let mut ask = Vec::new();
        for name in self.dbs.keys().cloned().collect::<Vec<_>>() {
            match self.index.get(&name) {
                Some(tables) => {
                    let group = self.group_of(&name);
                    candidates.extend(candidates_of(&name, group.as_deref(), tables));
                }
                // a previous failure is retried rather than remembered:
                // the usual cause is a timeout, and the usual fix is to
                // ask again
                None => ask.push(name),
            }
        }
        self.failed_index.clear();
        self.index_notes.clear();
        if !ask.is_empty() {
            self.busy = true;
        }
        for name in &ask {
            let db = self.dbs[name].clone();
            let origin = self.origin(name);
            spawn_index(&db, tx, origin);
        }
        self.picker = Some(picker::Picker::new(candidates, ask.len()));
        self.arm_preview(tx);
    }

    fn picker_move(&mut self, up: bool, tx: &mpsc::Sender<Msg>) {
        if let Some(p) = self.picker.as_mut() {
            if up {
                p.up();
            } else {
                p.down();
            }
        }
        self.arm_preview(tx);
    }

    /// The selection changed. Arm a debounce for whatever is under it now,
    /// and invalidate any tick already in flight.
    pub(crate) fn arm_preview(&mut self, tx: &mpsc::Sender<Msg>) {
        self.preview_fetching = None;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        let Some(what) = self.selected_preview() else {
            return;
        };
        if self.previews.contains_key(&what) {
            return;
        }
        let (generation, tx) = (self.preview_generation, tx.clone());
        tokio::spawn(async move {
            tokio::time::sleep(PREVIEW_AFTER).await;
            let _ = tx
                .send(Msg::Work(
                    Origin::anywhere(),
                    Work::PreviewDue(generation, what),
                ))
                .await;
        });
    }

    pub(crate) fn selected_preview(&self) -> Option<Preview> {
        let picker::Target::Table {
            connection,
            database,
            qualifier,
            name,
        } = &self.picker.as_ref()?.selected()?.target;
        Some(Preview {
            connection: connection.clone(),
            database: database.clone(),
            qualifier: qualifier.clone(),
            name: name.clone(),
        })
    }

    /// Which tabs exist, in order, for the title.
    pub(crate) fn tab_numbers(&self) -> Vec<usize> {
        self.tabs
            .get(&self.active)
            .map_or_else(|| vec![1], |t| t.open().to_vec())
    }

    /// Where the tabs are, for the pane title.
    fn tab_position(&self) -> (usize, usize) {
        self.tabs
            .get(&self.active)
            .map_or((1, 1), |t| (t.current(), t.count()))
    }

    /// The tree belonging to a named connection, which is not necessarily
    /// the one the editor is on — a reply can arrive for a connection the
    /// cursor has moved away from and still belongs in its own tree.
    fn catalog_of(&mut self, profile: &str) -> &mut Catalog {
        self.catalogs.entry(profile.to_owned()).or_default()
    }

    fn epoch(&self, profile: &str) -> Generation {
        self.epochs
            .get(profile)
            .copied()
            .unwrap_or(Generation::FIRST)
    }

    /// Where a reply from this connection should be addressed.
    fn origin(&self, profile: &str) -> Origin {
        Origin {
            profile: profile.to_owned(),
            epoch: self.epoch(profile),
        }
    }

    /// Invalidate everything in flight for one connection, without
    /// disturbing the others.
    fn invalidate(&mut self, profile: &str) -> Origin {
        let next = self.epoch(profile).next();
        self.epochs.insert(profile.to_owned(), next);
        Origin {
            profile: profile.to_owned(),
            epoch: next,
        }
    }

    /// Move the results cursor, keeping it on screen.
    fn select_row(&mut self, to: usize) {
        self.row = to.min(self.result.rows.len().saturating_sub(1));
        let window = self.visible_rows.max(1);
        if self.row < self.row_offset {
            self.row_offset = self.row;
        } else if self.row >= self.row_offset + window {
            self.row_offset = self.row + 1 - window;
        }
    }
}

/// What the first frame shows: the connection that opened, expanded.
///
/// Nothing opened is no longer a dead end needing an overlay to escape
/// — every other connection is already a row, and the one that failed
/// says why on its own.
fn start_showing(app: &mut App, opening_failed: Option<&str>) {
    if app.db().is_some() {
        app.workspace.expand(&app.active);
        app.workspace.opened(&app.active);
    }
    if let Some(why) = opening_failed {
        app.failed.insert(app.active.clone(), why.to_string());
    }
    app.rebuild_workspace();
}

/// What the config decided, bundled rather than threaded one argument
/// at a time — the third one took `run` past the point where its
/// signature said anything.
/// What `␣t`, `␣w` and `␣1`-`␣9` ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabAction {
    New,
    Close,
    Go(usize),
}

pub struct Settings {
    pub langmap: langmap::LangMap,
    /// what `[theme]` asked for, already resolved
    pub theme: theme::Palette,
    /// what it could not honour, for the status line. Not an error: a
    /// misspelled colour must not stand between someone and a database.
    pub theme_notes: Vec<String>,
    /// `--read-only` was given, so `␣r` has nothing to offer
    pub read_only_lock: bool,
    /// `--sql` or `--sql-file`: what the editor starts with, instead of
    /// the `SELECT 1` placeholder. Treated as the user's own text, so
    /// opening a table inserts beside it rather than replacing it.
    pub initial_sql: Option<String>,
    pub fold_others: bool,
    pub focus_query: bool,
    pub history_limit: usize,
    /// `adit -g`: the groups this run is limited to; empty for none
    pub scope: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            langmap: langmap::LangMap::default(),
            theme: theme::Palette::default(),
            theme_notes: Vec::new(),
            read_only_lock: false,
            initial_sql: None,
            fold_others: false,
            focus_query: true,
            history_limit: 100,
            scope: Vec::new(),
        }
    }
}

/// The save landed, or did not.
fn profile_saved(app: &mut App, r: Result<String, String>) {
    app.saving = false;
    match r {
        Ok(name) => {
            app.form = None;
            app.status = format!("saved {name}");
        }
        // the form stays open with what was typed in it: a refused save is
        // something to correct, not something to retype
        Err(why) => {
            if let Some(f) = app.form.as_mut() {
                f.error = Some(why.clone());
            }
            app.status = why;
        }
    }
}

/// Write the form's profile, optionally testing the connection first.
///
/// The test comes before the write, as the task asked, and is skippable
/// because a server being down does not make the profile wrong — the
/// footer says which key does which.
fn save_profile(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    test_first: bool,
) {
    let Some(form) = app.form.as_mut() else {
        return;
    };
    // validated here rather than in the task, so a draft that was never
    // going to be written does not cost a connection attempt
    if let Err(e) = form.draft.validate() {
        let why = whole(&e);
        form.error = Some(why.clone());
        app.status = why;
        return;
    }
    let draft = form.draft.clone();
    let replacing = form.editing.clone();
    app.saving = true;
    app.status = if test_first {
        format!("testing {}…", draft.name.trim())
    } else {
        format!("saving {}…", draft.name.trim())
    };

    let (reg, tx) = (reg.clone(), tx.clone());
    let origin = app.origin(&app.active);
    let path = crate::config::Config::path();
    tokio::spawn(async move {
        let name = draft.name.trim().to_owned();
        if test_first && let Err(e) = test_connection(&draft).await {
            let work = Work::ProfileSaved(Err(format!(
                "{} — ^S saves it anyway if the server is simply down",
                whole(&e)
            )));
            let _ = tx.send(Msg::Work(origin, work)).await;
            return;
        }
        if let Err(e) = crate::config_edit::upsert(&path, &draft, replacing.as_deref()) {
            let work = Work::ProfileSaved(Err(whole(&e)));
            let _ = tx.send(Msg::Work(origin, work)).await;
            return;
        }
        // read back rather than trusting what was written, as
        // `create_config` does, so the profile is usable without a restart
        let work = match crate::config::Config::load(&path) {
            Ok(cfg) => {
                let mut guard = reg.lock().await;
                // the profile just edited takes its connection with it,
                // or the next query runs against the settings it replaced
                let closed = guard.adopt(cfg).await;
                let rows = guard.rows();
                drop(guard);
                if !closed.is_empty() {
                    let _ = tx.send(Msg::Closed(closed)).await;
                }
                let _ = tx
                    .send(Msg::Work(origin.clone(), Work::Profiles(rows)))
                    .await;
                Work::ProfileSaved(Ok(name))
            }
            Err(e) => Work::ProfileSaved(Err(format!(
                "wrote it, but could not read it back: {}",
                whole(&e)
            ))),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Open a connection with this draft and immediately let go of it.
///
/// A whole `Registry` holding only this profile, so the attempt cannot
/// touch or disturb any connection that is already open, and so the
/// read-only guarantee is established by the same constructor every other
/// connection goes through.
async fn test_connection(draft: &crate::config_edit::Draft) -> anyhow::Result<()> {
    let name = draft.name.trim().to_owned();
    let mut cfg = crate::config::Config::default();
    cfg.profiles.insert(name.clone(), draft.to_profile());
    let mut probe = Registry::new(cfg);
    let db = probe.acquire(&name).await?;
    db.close().await;
    Ok(())
}

/// One connection's index arrived, or did not.
fn index_arrived(app: &mut App, origin: &Origin, reply: Result<Index, String>) {
    app.busy = app.running.is_some();
    let tables = match reply {
        Ok((tables, truncated)) => {
            if truncated {
                app.index_notes.insert(
                    origin.profile.clone(),
                    format!("{} hit the row cap", origin.profile),
                );
            }
            tables
        }
        Err(why) => {
            // deliberately not cached: one timeout would otherwise drop
            // this connection out of the picker for the rest of the
            // session, with nothing to say why
            app.index_notes
                .insert(origin.profile.clone(), format!("{}: {why}", origin.profile));
            app.failed_index.insert(origin.profile.clone());
            if let Some(p) = app.picker.as_mut() {
                let pending = p.pending().saturating_sub(1);
                p.extend(Vec::new(), pending);
            }
            return;
        }
    };
    app.failed_index.remove(&origin.profile);
    let group = app.group_of(&origin.profile);
    let fresh = candidates_of(&origin.profile, group.as_deref(), &tables);
    app.index.insert(origin.profile.clone(), tables);
    let pending = app.indexes_pending();
    if let Some(p) = app.picker.as_mut() {
        p.extend(fresh, pending);
    }
}

/// The debounce expired. Fetch only if the selection has not moved since
/// this tick was armed, and only if the answer is not already known.
fn preview_due(app: &mut App, generation: u64, what: &Preview, tx: &mpsc::Sender<Msg>) {
    if generation != app.preview_generation || app.previews.contains_key(what) {
        return;
    }
    // the profile itself where it is bound to this database, and the
    // secondary connection's key where it is not — the same choice
    // `go_to_table` makes, for the same reason
    let key = if app.dbs.contains_key(&what.connection) {
        what.connection.clone()
    } else {
        crate::conn::conn_key(&what.connection, Some(&what.database))
    };
    let Some(db) = app.dbs.get(&key).cloned() else {
        return;
    };
    app.preview_fetching = Some(what.clone());
    let (tx, what) = (tx.clone(), what.clone());
    tokio::spawn(async move {
        // Structure, never rows. A preview that read data would make
        // moving the cursor a scan of somebody's production table, and
        // this is a catalog lookup — the same one `s` makes.
        let reply = db
            .structure(&what.qualifier, &what.name)
            .await
            .map_err(|e| reason(&e));
        let _ = tx
            .send(Msg::Work(
                Origin::anywhere(),
                Work::Previewed(what, Box::new(reply)),
            ))
            .await;
    });
}

/// Candidates for one connection.
///
/// The connection is split back into its profile and database, because
/// `go_to_table` takes the *profile* — the tree passes `pg-dev` and
/// `analytics` separately, and a picker passing `pg-dev/analytics` as the
/// profile would swap to a different buffer for the same table.
fn candidates_of(
    connection: &str,
    group: Option<&str>,
    tables: &[(String, String, crate::db::Relation)],
) -> Vec<picker::Candidate> {
    let (profile, _) = crate::conn::split_conn(connection);
    tables
        .iter()
        .map(|(database, qualifier, r)| {
            picker::Candidate::table(profile, database, qualifier, &r.name)
                .with_tags(r)
                .in_group(group)
        })
        .collect()
}

/// Everything the first frame needs, in one place.
fn build_app(
    active: &str,
    settings: Settings,
    profiles: &[ProfileRow],
    db: Option<&Arc<Db>>,
    opening_failed: Option<&str>,
) -> App {
    let Settings {
        langmap,
        theme,
        // taken by `run` before this, so the warning reaches the status
        // bar rather than the frame that has not been drawn yet
        theme_notes: _,
        read_only_lock,
        initial_sql,
        fold_others,
        focus_query,
        history_limit,
        scope,
    } = settings;
    let profiles = profiles.to_vec();
    let placeholder = initial_sql.is_none();
    let mut app = App {
        catalogs: HashMap::new(),
        workspace: workspace::Workspace::default(),
        // loaded by `run`, which can report a file it cannot read
        marks: marks::Marks::in_memory(),
        // set by `run`
        cache_dir: None,
        scope,
        failed: HashMap::new(),
        pending_schemas: HashMap::new(),
        dbs: db
            .cloned()
            .map(|d| (active.to_owned(), d))
            .into_iter()
            .collect(),
        active: active.to_owned(),
        profiles,
        epochs: HashMap::new(),
        access: db.as_ref().map_or(Access::ReadOnly, |d| d.access()),
        theme,
        langmap,
        read_only_lock,
        fold_others,
        focus_query,
        picker: None,
        form: None,
        saving: false,
        // `--sql` and `--sql-file` text exists outside adit already, in
        // the shell's history or the file, so quitting over it loses
        // nothing until it is edited
        saved_sql: initial_sql.clone().unwrap_or_default(),
        edit_config: false,
        index: HashMap::new(),
        failed_index: HashSet::new(),
        index_notes: HashMap::new(),
        previews: HashMap::new(),
        preview_generation: 0,
        preview_fetching: None,
        history: history::History::with_limit(history_limit),
        editor: EditorState::new(Lines::from(initial_sql.as_deref().unwrap_or("SELECT 1"))),
        tabs: HashMap::new(),
        ours: None,
        events: EditorEventHandler::default(),
        skip_char: false,
        result: QueryResult::default(),
        result_from: active.to_owned(),
        result_error: None,
        query_tab: 1,
        widths: Vec::new(),
        col_offset: 0,
        row: 0,
        row_offset: 0,
        visible_rows: 1,
        result_epoch: 0,
        drawn: draw::Drawn::default(),
        status: match &opening_failed {
            Some(e) => format!("{e} · ^P to pick another"),
            None => "loading catalog…".into(),
        },
        focus: Focus::Catalog,
        busy: opening_failed.is_none(),
        running: None,
        confirm: None,
        menu: None,
        leader: false,
        quit: false,
    };
    // text the caller supplied is the user's, so opening a table must
    // insert beside it rather than replace it; the placeholder is ours
    if placeholder {
        app.wrote();
    }
    app
}

/// A buffer's text, lines joined by `\n`.
fn text_of(ed: &EditorState) -> String {
    ed.lines.flatten(&Some('\n')).into_iter().collect()
}

pub async fn run(
    reg: Registry,
    active: &str,
    mut settings: Settings,
    db: Option<Arc<Db>>,
    opening_failed: Option<String>,
    started: std::time::Instant,
) -> Result<()> {
    // Before the restore guard, not after: its `Drop` emits the
    // leave-alternate-screen escape, so bailing underneath it printed a
    // stray control sequence to stdout ahead of the error.
    //
    // `ratatui::init` panics when there is no terminal, naming a file
    // inside ratatui. Someone piping adit, or running it from cron,
    // deserves a sentence rather than a backtrace.
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        anyhow::bail!(
            "adit needs a terminal. For a script or an agent use `adit query`, \
             which prints to stdout; `adit query --help` has the options."
        );
    }
    let profiles = reg.rows();
    let reg = Arc::new(Mutex::new(reg));
    // installed before init, so a panic between here and the first frame is
    // still cleaned up
    let restore = restore::Restore::install();
    let mut terminal = restore::take();
    let (tx, mut rx) = mpsc::channel::<Msg>(32);

    let notes = std::mem::take(&mut settings.theme_notes);
    let mut app = build_app(
        active,
        settings,
        &profiles,
        db.as_ref(),
        opening_failed.as_deref(),
    );
    start_showing(&mut app, opening_failed.as_deref());
    let mut notes = notes;
    if let Some(path) = marks::Marks::path() {
        let (marks, warning) = marks::Marks::load(path);
        app.marks = marks;
        notes.extend(warning);
    }
    app.cache_dir = cache::dir();
    seed_at_startup(&mut app);
    if !notes.is_empty() {
        // a theme that could not be honoured, or a marks file that could
        // not be read, is worth one line, not a refusal to start
        app.status = notes.join(" · ");
    }
    if let Some(db) = app.db() {
        spawn_databases(&db, &tx, app.origin(&app.active));
    }

    let mut term_events = EventStream::new();
    let mut sweep = tokio::time::interval(SWEEP_EVERY);
    let mut first_frame = None;
    loop {
        if std::mem::take(&mut app.edit_config) {
            // the terminal goes back to the shell for as long as the
            // editor has it, and comes back afterwards
            restore.now();
            let outcome = edit_config_file();
            terminal = restore::take();
            // the guard was spent by the `now` above, and `take` has just
            // taken the terminal again
            restore.rearm();
            terminal.clear()?;
            match outcome {
                Ok(()) => {
                    app.status = "reloading the config…".into();
                    reload_profiles(
                        &reg,
                        &tx,
                        app.origin(&app.active),
                        crate::config::Config::path(),
                    );
                }
                Err(e) => app.status = whole(&e),
            }
        }
        terminal.draw(|f| draw::draw(f, &mut app))?;
        // the frame the user actually waits for; the catalog fills in later
        if first_frame.is_none() {
            first_frame = Some(started.elapsed());
        }

        // patterns here must be irrefutable: select! disables a branch whose
        // pattern fails, so one resize event would kill input permanently
        tokio::select! {
            msg = rx.recv() => match msg {
                Some(msg) => apply(&mut app, msg, &tx),
                None => break, // all senders dropped
            },
            ev = term_events.next() => match ev {
                Some(Ok(Event::Key(k))) => {
                    if k.kind == KeyEventKind::Press {
                        // before anything reads the key: a Cyrillic layout
                        // sends `р` for the h key, and every binding here
                        // is Latin
                        let t = keys::translate(&app, k);
                        if let Some(note) = t.note {
                            app.status = note;
                        }
                        let k = t.key;
                        if keys::quits(&app, &k) { break; }
                        keys::handle_key(&mut app, k, &reg, &tx);
                        if app.quit { break; }
                    }
                }
                // one piece of text, never keys: see `ui::paste`
                Some(Ok(Event::Paste(text))) => keys::handle_paste(&mut app, &text, &tx),
                Some(Ok(_)) => {}        // resize, focus, mouse: redraw only
                Some(Err(e)) => { app.status = format!("input error: {e}"); }
                None => break,           // terminal closed
            },
            _ = sweep.tick() => sweep_idle(&reg, &tx),
        }
    }

    // explicit, so the messages below are not written to a screen that is
    // about to be torn down; the guard covers the paths that never get here
    restore.now();
    if let Some(at) = first_frame {
        crate::timing("first frame", at);
    }

    if let Some(db) = app.db() {
        cancel_in_flight(&db, app.running.take()).await;
    }
    reg.lock().await.close_all().await;
    Ok(())
}

/// Cancel and kill anything still running, bounded so shutdown cannot hang.
/// Disconnecting is not cancelling: the server keeps executing without this.
pub async fn cancel_in_flight(db: &Db, running: Option<(String, CancellationToken)>) {
    let Some((id, tok)) = running else { return };
    tok.cancel();
    match tokio::time::timeout(SHUTDOWN_GRACE, db.kill(&id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("adit: could not cancel {id} on exit: {}", reason(&e)),
        Err(_) => eprintln!("adit: cancel of {id} unconfirmed after {SHUTDOWN_GRACE:?}"),
    }
}

/// `tx` is here because a switch has to schedule the new connection's
/// catalog load. Without it this set `busy` and waited for a fetch nobody
/// had started, so every profile after the first showed an empty tree.
fn apply(app: &mut App, msg: Msg, tx: &mpsc::Sender<Msg>) {
    let (origin, work) = match msg {
        Msg::Closed(names) => return swept(app, &names),
        Msg::Work(o, work) => (o, work),
    };
    // The picker's previews answer to their own generation rather than to
    // a connection's epoch — they are keyed by table, and `preview_due`
    // checks the connection is still open before it queries anything — so
    // they are taken before the epoch guard rather than carrying an origin
    // that would mean nothing.
    match work {
        Work::PreviewDue(generation, what) => return preview_due(app, generation, &what, tx),
        Work::Previewed(what, reply) => {
            app.previews.insert(what, *reply);
            return;
        }
        _ => {}
    }
    // a reply from a connection that has since been closed, reopened or
    // swapped. Replies from *other* live connections are wanted, and are
    // routed to their own catalog below.
    if origin.epoch != app.epoch(&origin.profile) {
        return;
    }
    match work {
        // taken above, before the epoch guard
        Work::PreviewDue(..) | Work::Previewed(..) => {}
        Work::Query(r) => {
            app.busy = false;
            app.running = None;
            match *r {
                Ok(r) => app.result_arrived(r),
                Err(e) => app.query_failed(e),
            }
        }
        Work::Databases(names) => databases_arrived(app, &origin, names, tx),
        Work::Columns(database, table, names) => {
            columns_arrived(app, &origin, database, table, names);
        }
        Work::Index(tables) => index_arrived(app, &origin, tables),
        Work::Tables(database, qualifier, names) => {
            app.busy = app.running.is_some();
            let narrate = origin.profile == app.active_profile();
            let fold = app.fold_others;
            let cat = app.catalog_of(&origin.profile);
            cat.failures
                .remove(&catalog::level_key(&database, &qualifier));
            cat.tables
                .insert((database.clone(), qualifier.clone()), names.clone());
            // the parent is a database on a two-level engine and a
            // schema on Postgres; `position_of` does not care which,
            // but it does care which database
            let kids = catalog::Catalog::table_nodes(&database, &qualifier, &names);
            cat.expand(&database, &qualifier, kids, fold);
            cat.stale.remove(&catalog::level_key(&database, &qualifier));
            if narrate {
                app.status = format!("{qualifier}: {} tables", names.len());
            }
            save_cache(app, &origin.profile);
        }
        Work::Schemas(database, names) => {
            app.busy = app.running.is_some();
            let narrate = origin.profile == app.active_profile();
            let fold = app.fold_others;
            let cat = app.catalog_of(&origin.profile);
            cat.failures.remove(&vec![database.clone()]);
            let kids = catalog::Catalog::schema_nodes(&database, &names);
            cat.expand(&database, &database, kids, fold);
            cat.schemas.insert(database.clone(), names.clone());
            cat.stale.remove(&vec![database.clone()]);
            if narrate {
                app.status = format!("{database}: {} schemas", names.len());
            }
            keys::open_lone_public(app, tx, &origin.profile, &database);
            save_cache(app, &origin.profile);
        }
        Work::Profiles(rows) => profiles_reloaded(app, rows),
        Work::ProfileSaved(r) => profile_saved(app, r),
        Work::Status(s) => {
            app.busy = app.running.is_some();
            app.status = s;
        }
        Work::Connected(name, db) => connected(app, &name, &db, tx),
        Work::SwitchFailed(name, why, server) => switch_failed(app, name, why, &server),
        Work::ListFailed(u) => list_failed(app, &origin.profile, &u),
        Work::Reopened(access, db) => {
            app.busy = false;
            app.running = None;
            app.access = access;
            app.dbs.insert(app.active.clone(), db);
            // the grid is deliberately left alone. A profile switch clears it
            // because the rows came from another server; a swap is the same
            // profile, the same database and the same rows, with only the
            // write permission changed, so throwing them away just costs the
            // user their place.
            app.status = format!("{} is now {}", app.active, verbose(access));
            // the swap replaced the connection the first fetch was made on
            load_catalog_if_needed(app, tx);
        }
        Work::ReopenFailed(access, why) => {
            app.busy = false;
            // the old connection is still the live one: a failed swap must
            // never leave the badge claiming a level nobody established
            app.status = format!(
                "still {}; could not switch to {}: {why}",
                verbose(app.access),
                verbose(access)
            );
        }
    }
}

/// Fetch the active profile's databases unless they are already on screen.
/// Switching back to a profile must not re-query what is already there.
fn load_catalog_if_needed(app: &mut App, tx: &mpsc::Sender<Msg>) {
    if app.catalog().is_some_and(|c| c.loaded) {
        return;
    }
    let Some(db) = app.db() else { return };
    app.busy = true;
    app.status = format!("{} · loading catalog…", app.active);
    spawn_databases(&db, tx, app.origin(&app.active));
}

/// The exact stored value under the results cursor, not the escaped form
/// that is drawn. Keeping the two apart is the reason cells are sanitised
/// at render time rather than on the way in.
/// What `y` in the results pane copies: the failure when there is one,
/// in full, since the pane may have wrapped or cut it; otherwise the cell.
fn yank_target(app: &App) -> Option<(&'static str, String)> {
    match &app.result_error {
        Some(why) => Some(("error", why.clone())),
        None => selected_cell(app).map(|c| ("cell", c.to_owned())),
    }
}

fn selected_cell(app: &App) -> Option<&str> {
    let row = app.result.rows.get(app.row)?;
    row.get(app.col_offset).map(String::as_str)
}

fn selected_row(app: &App) -> Option<String> {
    // tab separated, so it pastes into a spreadsheet and survives commas
    Some(app.result.rows.get(app.row)?.join("\t"))
}

/// Copy, and say what happened either way. A silent copy is indistinguishable
/// from a failed one.
fn copy_to_clipboard(app: &mut App, what: &str, text: &str) {
    app.status = match clip::copy(text) {
        Ok(()) => clip::describe(what, text),
        Err(e) => format!("could not copy: {}", whole(&e)),
    };
}

/// The whole result as CSV, on the clipboard.
fn export_clipboard(app: &mut App) {
    if app.result.columns.is_empty() {
        app.status = "nothing to export".into();
        return;
    }
    let text = csv::encode(&app.result);
    let rows = app.result.rows.len();
    let bytes = text.len();
    app.status = match clip::copy(&text) {
        Ok(()) => with_caveats(
            format!("copied {rows} rows as CSV · {bytes} bytes"),
            &app.result,
        ),
        Err(e) => format!("could not copy: {}", whole(&e)),
    };
}

/// The whole result as CSV, in a file beside wherever adit was started.
fn export_file(app: &mut App) {
    if app.result.columns.is_empty() {
        app.status = "nothing to export".into();
        return;
    }
    let text = csv::encode(&app.result);
    let rows = app.result.rows.len();
    let dir = std::env::current_dir().unwrap_or_else(|_| ".".into());
    app.status = match write_new(&dir, &csv::filename(&app.result_from, "csv"), &text) {
        Ok(path) => with_caveats(format!("wrote {rows} rows to {path}"), &app.result),
        Err(e) => format!("could not write: {}", whole(&e)),
    };
}

/// Never over an existing file. The name carries a timestamp to the
/// second, so a collision means two exports in the same second rather than
/// anything sinister — but silently replacing a file the user exported
/// moments ago is not a thing a tool should do.
fn write_new(dir: &std::path::Path, name: &str, text: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    use std::io::Write;
    for attempt in 0..100 {
        let path = match attempt {
            0 => dir.join(name),
            n => {
                // `name-1.sql`, not `name.sql-1`: an extension a tool can
                // recognise is the point of writing a file at all
                let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
                dir.join(format!("{stem}-{n}.{ext}"))
            }
        };
        match std::fs::File::create_new(&path) {
            Ok(mut f) => {
                f.write_all(text.as_bytes())
                    .with_context(|| format!("writing {}", path.display()))?;
                return Ok(path.display().to_string());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!("creating {}", path.display())));
            }
        }
    }
    anyhow::bail!("100 files with that name already exist")
}

fn with_caveats(head: String, r: &QueryResult) -> String {
    let caveats = csv::caveats(r);
    if caveats.is_empty() {
        head
    } else {
        format!("{head} · {}", caveats.join(" · "))
    }
}

fn describe(r: &QueryResult) -> String {
    format!(
        "{} rows × {} cols{}",
        r.rows.len(),
        r.columns.len(),
        if let Some(why) = &r.cancel_error {
            format!(" · cancel unconfirmed: {why}")
        } else if r.cancelled {
            " · cancelled".to_string()
        } else if r.truncated {
            " · truncated at cap".to_string()
        } else {
            String::new()
        }
    ) + &unreadable(r)
}

/// Said on the status line as well as in exports, since the grid shows
/// those cells empty and an empty cell is otherwise a value.
fn unreadable(r: &QueryResult) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (col, n) in r.unreadable_columns() {
        if let Some((name, kind)) = r.columns.get(col) {
            let _ = write!(
                out,
                " · {n} of {name} ({kind}) not readable — cast it to text"
            );
        }
    }
    for (col, n) in r.not_text_columns() {
        if let Some((name, kind)) = r.columns.get(col) {
            let _ = write!(out, " · {n} of {name} ({kind}) not UTF-8 — hex() shows it");
        }
    }
    out
}

fn sweep_idle(reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    let (reg, tx) = (reg.clone(), tx.clone());
    tokio::spawn(async move {
        let closed = reg.lock().await.close_idle(IDLE_TIMEOUT).await;
        if !closed.is_empty() {
            let _ = tx.send(Msg::Closed(closed)).await;
        }
    });
}

/// An error as the user needs to read it: the server's own words and code
/// where a server answered, the whole chain where none did.
///
/// It was `{e}`, which prints only the outermost context, and the backends
/// wrap every query error in `running query` — so for every failed
/// statement on Postgres, MySQL and SQLite the screen said `running query`
/// and nothing else. `adit query` formats through the same type.
///
/// One of the two ways the TUI turns an error into text; `whole` is the
/// other. Both cut out every secret this process has resolved, which a
/// `{e:#}` or an `e.to_string()` does not: a library may quote a password
/// in an error raised long after the connection opened.
/// `every_error_is_worded_by_reason_or_whole` keeps it that way.
pub fn reason(e: &anyhow::Error) -> String {
    crate::db::ServerError::from_error(e).to_string()
}

/// The whole chain, adit's contexts included, with every resolved secret
/// cut out: for what is kept and copied (`y` on a failed row), and for
/// errors no server wrote — a config file, a password command.
pub fn whole(e: &anyhow::Error) -> String {
    crate::db::scrub_known(&crate::db::error::chain(e))
}

fn spawn_databases(db: &Arc<Db>, tx: &mpsc::Sender<Msg>, origin: Origin) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.databases().await {
            Ok(v) => Work::Databases(v),
            Err(e) => Work::Status(format!("catalog failed: {}", reason(&e))),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// A connection would not open. A second Postgres database gets the
/// reason on its row, where it outlives the next keystroke.
fn switch_failed(app: &mut App, name: String, why: String, server: &crate::db::ServerError) {
    app.busy = false;
    app.status = format!("{name}: {why}");
    drop_cached_under(app, &name);
    if let (profile, Some(database)) = crate::conn::split_conn(&name) {
        let profile = profile.to_owned();
        let failure = catalog::Failure::now(
            why.clone(),
            server.message.clone(),
            server.code.as_deref(),
            true,
        );
        app.catalog_of(&profile)
            .failures
            .insert(vec![database.to_owned()], failure);
        save_cache(app, &profile);
    }
    app.failed.insert(name, why);
}

/// A listing that failed is not an empty one: the row it would have opened
/// says so, instead of expanding to nothing.
fn list_failed(app: &mut App, profile: &str, u: &Unlisted) {
    let (database, qualifier, why) = (u.database.as_str(), u.qualifier.as_deref(), &u.why);
    app.busy = app.running.is_some();
    let key = match qualifier {
        Some(q) => catalog::level_key(database, q),
        None => vec![database.to_owned()],
    };
    let failure = catalog::Failure::now(why.clone(), why.clone(), u.code.as_deref(), false);
    let cat = app.catalog_of(profile);
    // what the disk cache drew under it goes, as it does when a connection
    // fails: cached rows under a failure read as working
    let parent = qualifier.unwrap_or(database);
    if cat.stale.contains(&key)
        && let Some(i) = cat.position_of(database, parent)
        && cat.nodes[i].is_expanded()
    {
        cat.collapse_at(i);
    }
    cat.failures.insert(key, failure);
    app.status = format!("{parent}: {why}");
    save_cache(app, profile);
}

/// Every table on one connection, for the picker.
fn spawn_index(db: &Arc<Db>, tx: &mpsc::Sender<Msg>, origin: Origin) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        // not a status line: one connection refusing the index is a fact
        // about that connection, and the picker says so in its own footer
        // rather than over the whole application
        let work = Work::Index(db.all_tables().await.map_err(|e| reason(&e)));
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// A database's schemas. Only Postgres has any.
fn spawn_schemas(db: &Arc<Db>, tx: &mpsc::Sender<Msg>, database: String, origin: Origin) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.schemas().await {
            Ok(v) => Work::Schemas(database, v),
            Err(e) => Work::ListFailed(Unlisted {
                database,
                qualifier: None,
                why: reason(&e),
                code: crate::db::ServerError::from_error(&e).code,
            }),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

fn spawn_tables(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    database: String,
    name: String,
    origin: Origin,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.tables(&name).await {
            Ok(v) => Work::Tables(database, name, v),
            Err(e) => Work::ListFailed(Unlisted {
                database,
                qualifier: Some(name),
                why: reason(&e),
                code: crate::db::ServerError::from_error(&e).code,
            }),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// The structure of one table, into the results pane.
///
/// Not through `start_query`: it is not the user's statement, so it must
/// not take over `running` — pressing `s` should never be the thing that
/// cancels a query, and `esc` afterwards should still cancel whatever the
/// user actually started.
/// One table's column names, for completion.
///
/// Reuses `structure`, which already answers identically on all three
/// engines and takes a schema for Postgres — the same argument the
/// catalog passes, so the one mistake available here is already made
/// everywhere else or nowhere.
/// Cache a column reply, and refresh an open menu that was waiting on it.
fn columns_arrived(
    app: &mut App,
    origin: &Origin,
    database: String,
    table: String,
    names: Vec<String>,
) {
    app.busy = app.running.is_some();
    app.catalog_of(&origin.profile)
        .columns
        .insert((database, table), names);
    if origin.profile == app.active_profile() && app.menu.is_some() {
        refresh_menu(app);
    }
}

/// How much of a word has to be typed before the menu appears.
///
/// Two, which is Helix's `completion-trigger-len` default and roughly
/// what blink.cmp does in Neovim. One would pop a menu on every letter;
/// three is long enough that people stop expecting it.
const TRIGGER_LEN: usize = 2;

/// Reconsider the menu after the editor has taken a key.
///
/// This is what makes completion feel like completion rather than a
/// command: the list appears once a word is two characters long, narrows
/// as the word grows, and goes away when it stops being a word. A
/// qualifier opens it immediately, since after `alias.` there is exactly
/// one useful answer and no reason to wait for two more characters.
fn after_typing(app: &mut App, tx: &mpsc::Sender<Msg>) {
    if app.editor.mode != edtui::EditorMode::Insert {
        app.menu = None;
        return;
    }
    let text = app.sql();
    let cursor = complete::offset_of(&text, app.editor.cursor.row, app.editor.cursor.col);
    let Some(ctx) = complete::context(&text, cursor) else {
        app.menu = None;
        return;
    };
    let qualified = matches!(ctx.want, complete::Want::ColumnsOf(_));
    if ctx.prefix.chars().count() < TRIGGER_LEN && !qualified {
        app.menu = None;
        return;
    }
    open_menu(app, tx);
}

/// Open the menu, or rebuild it in place when a column reply arrives.
///
/// Fetching happens here and never in the render loop: a context that
/// needs columns adit does not have yet opens with what it does have and
/// fills in when the reply lands.
fn open_menu(app: &mut App, tx: &mpsc::Sender<Msg>) {
    let text = app.sql();
    let cursor = complete::offset_of(&text, app.editor.cursor.row, app.editor.cursor.col);
    let Some(ctx) = complete::context(&text, cursor) else {
        app.menu = None;
        return;
    };

    let bound = app.bound_database();
    let (tables, columns) = match app.catalogs.get(app.active_profile()) {
        Some(c) => (c.tables_visible(bound.as_deref()), c.columns.clone()),
        None => (HashMap::new(), HashMap::new()),
    };
    let (items, missing) = complete::candidates(&ctx.want, &tables, &columns);
    let ranked = complete::rank(&ctx.prefix, items);

    if ranked.is_empty() && missing.is_empty() {
        app.menu = None;
        return;
    }
    let mut menu = complete::Menu::new(ranked, ctx.prefix, ctx.replace_from);
    if let Some(db) = app.db() {
        let origin = app.origin(&app.active);
        for (database, table) in missing {
            menu.pending.push(complete::Qualified {
                database: Some(database.clone()),
                table: table.clone(),
            });
            // completion now runs on every keystroke, so without this
            // typing `o.amount` would fire six identical queries
            let key = (database.clone(), table.clone());
            let active = app.active.clone();
            if app.catalog_of(&active).requested.insert(key) {
                spawn_columns(&db, tx, database, table, origin.clone());
            }
        }
    }
    app.menu = Some(menu);
}

/// Rebuild an open menu from the catalog, keeping it open and keeping the
/// selection at the top. Called when columns arrive late.
fn refresh_menu(app: &mut App) {
    let Some(menu) = app.menu.as_ref() else {
        return;
    };
    let (prefix, replace_from) = (menu.prefix.clone(), menu.replace_from);
    let text = app.sql();
    let cursor = complete::offset_of(&text, app.editor.cursor.row, app.editor.cursor.col);
    let Some(ctx) = complete::context(&text, cursor) else {
        return;
    };
    // the user has typed on since the fetch started; that keystroke has
    // already rebuilt the menu and this reply is stale
    if ctx.prefix != prefix || ctx.replace_from != replace_from {
        return;
    }
    let bound = app.bound_database();
    let (tables, columns) = match app.catalogs.get(app.active_profile()) {
        Some(c) => (c.tables_visible(bound.as_deref()), c.columns.clone()),
        None => return,
    };
    let (items, missing) = complete::candidates(&ctx.want, &tables, &columns);
    let ranked = complete::rank(&ctx.prefix, items);
    if ranked.is_empty() && missing.is_empty() {
        // the fetch came back empty: no such table, or no permission to
        // read its columns. Saying nothing here leaves a menu that waits
        // for ever on something that already finished.
        app.menu = None;
        app.status = "no columns to complete here".into();
        return;
    }
    let mut next = complete::Menu::new(ranked, prefix, replace_from);
    next.pending = missing
        .into_iter()
        .map(|(database, table)| complete::Qualified {
            database: Some(database),
            table,
        })
        .collect();
    app.menu = Some(next);
}

/// Put the selected candidate into the buffer, replacing what was typed.
///
/// `lines` and `cursor` are set directly because edtui keeps its action
/// structs private, so there is no public edit to compose. The
/// cost is that this is one undo step for the whole replacement.
fn accept_completion(app: &mut App) {
    let Some(menu) = app.menu.take() else { return };
    let Some(choice) = menu.selected().map(|c| c.text.clone()) else {
        return;
    };
    let text = app.sql();
    let chars: Vec<char> = text.chars().collect();
    let cursor = complete::offset_of(&text, app.editor.cursor.row, app.editor.cursor.col);
    let from = menu.replace_from.min(chars.len());
    let to = cursor.max(from).min(chars.len());

    let mut next: String = chars[..from].iter().collect();
    next.push_str(&choice);
    next.extend(chars[to..].iter());

    let at = from + choice.chars().count();
    let (row, col) = complete::position_of(&next, at);
    app.editor.lines = Lines::from(next.as_str());
    app.editor.cursor = edtui::Index2::new(row, col);
}

/// The idle sweep closed these.
///
/// A connection it closed reopens silently on next use, so the tree
/// must not show it as one that was never opened — the second has not
/// been tried and may yet prompt for a password.
fn swept(app: &mut App, names: &[String]) {
    for name in names {
        app.dbs.remove(name);
        app.workspace.went_idle(name);
    }
    app.status = format!("closed idle: {}", names.join(", "));
}

/// Let go of one connection.
///
/// Deliberately not a toggle with `⏎`: the same key doing a harmless
/// thing and a destructive one depending on invisible state is how you
/// kill a running query by reflex.
///
/// Closing is cheap and reversible — `⏎` opens it again — so it asks
/// only in the one case that is not: when it would cancel a query this
/// connection is running. Friction belongs on the irreversible part,
/// not on the key.
fn disconnect(app: &mut App, reg: &Arc<Mutex<Registry>>, _tx: &mpsc::Sender<Msg>, profile: String) {
    if !app.dbs.contains_key(&profile) {
        app.status = format!("{profile} is not open");
        return;
    }
    // only the active connection can have a user query in flight
    if profile == app.active_profile() && app.running.is_some() {
        app.confirm = Some(Confirm {
            question: format!("{profile} is running a query — close it anyway?  y / n"),
            action: Pending::Disconnect(profile),
        });
        return;
    }
    close_now(app, reg, profile);
}

/// The close itself, once there is nothing left to ask about.
fn close_now(app: &mut App, reg: &Arc<Mutex<Registry>>, profile: String) {
    // Taking `running` unconditionally would discard the *active*
    // connection's handle when closing some other connection, orphaning
    // its query server-side.
    let running = (profile == app.active_profile())
        .then(|| app.running.take())
        .flatten();
    let db = app.dbs.remove(&profile);

    app.catalogs.remove(&profile);
    app.workspace.collapse(&profile);
    app.workspace.opened(&profile); // deliberately closed, not swept
    app.invalidate(&profile);
    app.busy = app.running.is_some();
    app.status = format!("closed {profile} · ⏎ to open it again");

    let reg = reg.clone();
    tokio::spawn(async move {
        // disconnecting is not cancelling: a server keeps executing for
        // a client that merely hung up
        if let (Some(db), Some(running)) = (db, running) {
            cancel_in_flight(&db, Some(running)).await;
        }
        reg.lock().await.close(&profile).await;
    });
}

fn spawn_columns(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    database: String,
    table: String,
    origin: Origin,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.structure(&database, &table).await {
            Ok(r) => Work::Columns(
                database,
                table,
                r.rows
                    .into_iter()
                    .filter_map(|c| c.into_iter().next())
                    .collect(),
            ),
            // a failed fetch is not worth a status line: the menu simply
            // offers what it has, and the next keystroke tries again
            Err(_) => Work::Columns(database, table, Vec::new()),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Which of a table's two views to fetch. Both land in the result grid,
/// and neither goes through `start_query`, so neither can cancel the
/// query the user is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Catalogue {
    Columns,
    Indexes,
}

impl Catalogue {
    pub(crate) fn noun(self) -> &'static str {
        match self {
            Catalogue::Columns => "structure",
            Catalogue::Indexes => "indexes",
        }
    }
}

fn spawn_catalog_view(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    database: String,
    table: String,
    origin: Origin,
    what: Catalogue,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let got = match what {
            Catalogue::Columns => db.structure(&database, &table).await,
            Catalogue::Indexes => db.indexes(&database, &table).await,
        };
        let work = Work::Query(Box::new(got.map_err(|e| reason(&e))));
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

fn spawn_query(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    sql: String,
    id: String,
    cancel: CancellationToken,
    origin: Origin,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let mut out = match db
            .query_cancellable(&sql, &id, &cancel, QUERY_TIMEOUT)
            .await
        {
            Ok(r) => Ok(r),
            Err(e) => {
                cancel.cancel(); // a timeout leaves the server working
                Err(reason(&e))
            }
        };
        // stopping our read does not stop the server; kill it explicitly
        if cancel.is_cancelled()
            && let Err(e) = db.kill(&id).await
        {
            let unconfirmed = format!("the server may still be running it: {}", reason(&e));
            // a statement that failed on its own keeps its reason: the
            // kill is precautionary there, and its failure is the footnote
            out = Err(match out {
                Err(why) => format!("{why}\n{unconfirmed}"),
                Ok(_) => format!("cancelled, but {unconfirmed}"),
            });
        }
        let _ = tx.send(Msg::Work(origin, Work::Query(Box::new(out)))).await;
    });
}

fn start_query(app: &mut App, tx: &mpsc::Sender<Msg>, sql: String) {
    let Some(db) = app.db() else {
        app.status = "not connected · ^P to pick a profile".into();
        return;
    };
    if let Some((_, tok)) = &app.running {
        tok.cancel(); // supersede whatever is in flight
    }
    app.history.remember(&sql, &app.active);
    let id = new_query_id();
    let cancel = CancellationToken::new();
    app.running = Some((id.clone(), cancel.clone()));
    app.query_tab = app.tab_position().0;
    app.busy = true;
    app.status = "running… (esc cancels)".into();
    spawn_query(&db, tx, sql, id, cancel, app.origin(&app.active));
}

/// Move to another profile. The in-flight query is cancelled server-side
/// first: leaving one running against a connection the user has navigated
/// away from is the abandoned-query problem again.
fn request_switch(app: &mut App, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>, name: String) {
    // "Already on it" is only true while it is actually open. After `x`
    // the active connection is a name with nothing behind it, and ⏎ on
    // its row has to reconnect rather than congratulate you on being
    // there already.
    if name == app.active && app.dbs.contains_key(&name) {
        app.status = format!("already on {name}");
        return;
    }

    if let (Some(running), Some(db)) = (app.running.take(), app.db()) {
        tokio::spawn(async move { cancel_in_flight(&db, Some(running)).await });
    }

    // the connection being opened is invalidated before the task starts, so
    // anything still in flight for that name is stale on arrival. Other
    // connections are untouched — that is the point of a per-profile epoch.
    let origin = app.invalidate(&name);
    app.busy = true;
    app.status = format!("opening {name}… (may prompt for a password)");

    let (reg, tx) = (reg.clone(), tx.clone());
    tokio::spawn(async move {
        let mut guard = reg.lock().await;
        let work = match guard.acquire(&name).await {
            Ok(db) => {
                guard.release_all_but(&name);
                Work::Connected(name, db)
            }
            Err(e) => Work::SwitchFailed(name, whole(&e), crate::db::ServerError::from_error(&e)),
        };
        drop(guard);
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Reopen the active profile at the other access level. A swap, not a flag:
/// the new connection goes through the same constructor as any other, so a
/// read-only one is read-only because the server confirmed it.
fn request_access(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    access: Access,
) {
    app.confirm = None;
    if app.read_only_lock && access == Access::ReadWrite {
        app.status = "this run was started with --read-only".into();
        return;
    }
    // a read-only group is the stronger statement; reopening would only
    // come back read-only again, without saying why
    let profile = app.active_profile().to_owned();
    if access == Access::ReadWrite
        && let Some(g) = app
            .profiles
            .iter()
            .find(|r| r.name == profile)
            .and_then(|r| r.group.as_ref())
            .filter(|g| g.read_only)
    {
        app.status = format!(
            "{profile} is in read-only group {} — change the group to write",
            g.name
        );
        return;
    }
    if access == app.access {
        app.status = format!("already {}", verbose(access));
        return;
    }
    // loosening a production profile is the one case worth interrupting for;
    // tightening never is
    let production = app
        .profiles
        .iter()
        .any(|r| r.name == app.active && r.production);
    if production && access == Access::ReadWrite {
        app.confirm = Some(Confirm {
            question: format!("make PRODUCTION {} writable?  y / n", app.active),
            action: Pending::Reopen(access),
        });
        return;
    }
    reopen(app, reg, tx, access);
}

/// Answer a pending question. `yes` runs the action it was guarding.
fn answer(app: &mut App, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>, yes: bool) {
    let Some(c) = app.confirm.take() else { return };
    match (yes, c.action) {
        (true, Pending::Reopen(access)) => reopen(app, reg, tx, access),
        (true, Pending::Disconnect(profile)) => close_now(app, reg, profile),
        (false, Pending::Disconnect(profile)) => {
            app.status = format!("left {profile} alone");
        }
        (true, Pending::CreateConfig(path)) => create_config(app, reg, tx, path),
        (true, Pending::Quit) => app.quit = true,
        (false, Pending::Quit) => app.status = "kept them".into(),
        (true, Pending::CloseTab) => app.close_tab(),
        (false, Pending::CloseTab) => app.status = "kept it".into(),
        (true, Pending::DeleteProfile(name)) => delete_profile(app, reg, tx, &name),
        (false, Pending::DeleteProfile(name)) => app.status = format!("kept {name}"),
        (false, Pending::Reopen(_)) => app.status = format!("left {}", verbose(app.access)),
        (false, Pending::CreateConfig(_)) => app.status = "left it alone".into(),
    }
}

/// Remove a profile from the config file and reload.
fn delete_profile(app: &mut App, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>, name: &str) {
    let path = crate::config::Config::path();
    if let Err(e) = crate::config_edit::remove(&path, name) {
        app.status = whole(&e);
        return;
    }
    app.status = format!("deleted {name}");
    reload_profiles(reg, tx, app.origin(&app.active), path);
}

/// Read the config back and hand the registry the new profile list.
///
/// Read back rather than trusting what was written, as `create_config`
/// does: a file adit wrote that does not parse is a bug worth hearing
/// about from the same path a hand-edited one would report it.
fn reload_profiles(
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    origin: Origin,
    path: std::path::PathBuf,
) {
    let (reg, tx) = (reg.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match crate::config::Config::load(&path) {
            Ok(cfg) => {
                let mut guard = reg.lock().await;
                let closed = guard.adopt(cfg).await;
                let rows = guard.rows();
                drop(guard);
                if !closed.is_empty() {
                    // the same message the idle sweep sends, so the tree
                    // stops claiming they are open by the path that
                    // already knows how
                    let _ = tx.send(Msg::Closed(closed)).await;
                }
                Work::Profiles(rows)
            }
            Err(e) => Work::Status(format!(
                "wrote it, but could not read it back: {}",
                whole(&e)
            )),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Offer to write a config when there is none.
///
/// This is all that is left of `␣p`. With every connection a row in the
/// tree there is nothing to pick between — but the case where there are
/// no connections at all still needs an answer, and it is the first
/// thing a stranger meets.
///
/// `path` is passed rather than read from `Config::path()` here, so the
/// branch can be exercised without reaching for the real one, and so
/// the question and the write cannot name different files.
fn offer_config(app: &mut App, path: &std::path::Path) {
    if path.exists() {
        // It used to print the path and the profile count, which is a
        // fact nobody pressed a key to learn. `a` and `e` in the tree
        // cover one profile each; this is the whole file, in the editor
        // the user already has opinions about.
        app.edit_config = true;
        return;
    }
    app.confirm = Some(Confirm {
        question: format!("no config at {} — create one?  y / n", path.display()),
        action: Pending::CreateConfig(path.to_path_buf()),
    });
}

/// `␣w`: write the query to a file beside you.
///
/// adit keeps queries in memory on purpose — see `ui::history` — so this
/// is the way one leaves. A generated name in the directory adit was run
/// from, like the CSV export, so there is no filename to invent and no
/// text input to build; never over an existing file.
fn write_query(app: &mut App) {
    let sql = app.sql();
    if sql.trim().is_empty() {
        app.status = "nothing to write".into();
        return;
    }
    let Ok(dir) = std::env::current_dir() else {
        app.status = "cannot tell what directory adit is in".into();
        return;
    };
    let name = csv::filename(&app.active, "sql");
    app.status = match write_new(&dir, &name, &sql) {
        Ok(path) => {
            app.saved_sql = sql;
            format!("wrote {path}")
        }
        Err(e) => whole(&e),
    };
}

/// Hand the terminal to the user's editor, on the config file.
///
/// `$VISUAL` then `$EDITOR`, which is the order every other terminal
/// program uses, and `vi` only as a last resort — picking something
/// fancier as a fallback would be choosing for somebody who has not
/// chosen.
///
/// Blocking on purpose: adit has given the terminal away and has nothing
/// to draw until it comes back.
fn edit_config_file() -> Result<()> {
    let path = crate::config::Config::path();
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());

    // split, so `EDITOR="code -w"` works — it is a command line, not a
    // program name, and treating it as one is a common way to be unusable
    // for half the people who set it
    let mut parts = editor.split_whitespace();
    let program = parts
        .next()
        .context("$EDITOR is set but empty; unset it or name an editor")?;
    let began = std::time::Instant::now();
    let status = std::process::Command::new(program)
        .args(parts)
        .arg(&path)
        .status()
        .with_context(|| format!("running {editor}"))?;
    anyhow::ensure!(status.success(), "{editor} exited with {status}");

    // A GUI editor hands the file to an already-running window and
    // returns at once unless told to wait, so adit would reload a file
    // nobody had edited yet and then never reload the version they did.
    // That is a confusing failure to be left to work out alone.
    anyhow::ensure!(
        began.elapsed() >= std::time::Duration::from_millis(300),
        "{editor} returned immediately, so nothing has been edited yet. \
         A windowed editor needs a wait flag — `zed --wait`, `code -w`, \
         `subl -w` — set in $VISUAL or $EDITOR."
    );
    Ok(())
}

/// Step through the queries you have had.
///
/// The buffer is replaced wholesale, which is exactly why this is not
/// on `u`. Stepping away from a draft sets it aside, and stepping
/// forward past the newest hands it back — so a step is never a loss.
fn step_history(app: &mut App, back: bool) {
    let current = app.sql();
    let here = app.active.clone();
    let found = if back {
        app.history.back(&current, &here).cloned()
    } else {
        app.history.forward()
    };
    let Some(entry) = found else {
        app.status = if back {
            "no older query".into()
        } else {
            "already at the newest".into()
        };
        return;
    };

    app.editor = EditorState::new(Lines::from(entry.sql.as_str()));
    // it is no longer something adit wrote, so opening a table must not
    // quietly replace it
    app.ours = None;
    let where_from = if entry.connection == app.active {
        String::new()
    } else {
        format!(" · written on {}", entry.connection)
    };
    app.status = match app.history.position() {
        Some((n, of)) => format!("history {n}/{of}{where_from}"),
        None => format!("back to the draft{where_from}"),
    };
}

/// Which connection reaches `database` on `profile`.
///
/// The profile's own connection where it is already bound to that
/// database or the engine is not bound at all; the secondary one
/// otherwise.
fn which_connection(app: &App, profile: &str, database: &str) -> String {
    let bound = app
        .dbs
        .get(profile)
        .and_then(|d| d.connected_database().map(str::to_owned));
    match bound {
        Some(b) if b != database => crate::conn::conn_key(profile, Some(database)),
        _ => profile.to_owned(),
    }
}

/// A connection opened.
///
/// `name` may be `profile` or `profile/database`. Everything keyed by
/// profile — the tree, the parked buffers, the expanded state — takes
/// the profile half; only `active` and `dbs` hold the whole thing.
fn connected(app: &mut App, name: &str, db: &Arc<Db>, tx: &mpsc::Sender<Msg>) {
    app.busy = false;
    app.running = None;
    let (profile, database) = crate::conn::split_conn(name);
    let (profile, database) = (profile.to_owned(), database.map(str::to_owned));
    app.swap_buffer(&profile);
    app.failed.remove(&profile);
    // a retry that worked takes its mark away, on the row and in the map
    // the status line was written from
    app.failed.remove(name);
    if let Some(database) = database {
        app.catalog_of(&profile).failures.remove(&vec![database]);
    }
    app.active.clear();
    app.active.push_str(name);
    app.access = db.access();
    app.dbs.insert(name.to_owned(), db.clone());
    // the grid belongs to the connection that produced it
    app.clear_grid();
    app.status = format!("on {name} · {}", verbose(app.access));
    app.workspace.expand(&profile);
    app.workspace.opened(&profile);

    // A second database of a profile already has its tree; what it was
    // opened for is its schemas. Reloading the database list here would
    // wipe the tree this database is a row in.
    if let Some(database) = app.pending_schemas.remove(name) {
        app.busy = true;
        let origin = app.origin(&profile);
        spawn_schemas(db, tx, database, origin);
        refresh_stale_tables(app, tx, name, db);
        return;
    }
    load_catalog_if_needed(app, tx);
    refresh_stale_tables(app, tx, name, db);
}

/// Table levels drawn from the cache while this connection was still
/// opening: now it is open, ask for them afresh. Only levels this
/// connection can answer for — on Postgres, the one database it is bound
/// to — and only the ones on screen; the rest refresh when opened.
fn refresh_stale_tables(app: &mut App, tx: &mpsc::Sender<Msg>, name: &str, db: &Arc<Db>) {
    let profile = crate::conn::split_conn(name).0.to_owned();
    let bound = db.connected_database().map(str::to_owned);
    let origin = app.origin(&profile);
    let Some(cat) = app.catalogs.get(&profile) else {
        return;
    };
    let levels: Vec<(String, String)> = cat
        .nodes
        .iter()
        .filter(|n| n.is_expanded() && cat.stale.contains(&n.key()))
        .filter_map(|n| match n {
            // a schema's tables; its schema list is fetched by `connected`
            catalog::Node::Schema { database, name, .. } => Some((database.clone(), name.clone())),
            // a two-level engine's database, whose children are tables
            catalog::Node::Database { name, .. } if bound.is_none() => {
                Some((name.clone(), name.clone()))
            }
            _ => None,
        })
        .filter(|(database, _)| bound.as_deref().is_none_or(|b| b == database))
        .collect();
    for (database, qualifier) in levels {
        spawn_tables(db, tx, database, qualifier, origin.clone());
    }
}

/// A connection would not open: whatever the cache drew under it goes. A
/// cached tree under a failed connection reads as a working one, which is
/// worse than an empty row with the reason on it.
fn drop_cached_under(app: &mut App, name: &str) {
    let (profile, database) = crate::conn::split_conn(name);
    let (profile, database) = (profile.to_owned(), database.map(str::to_owned));
    let Some(cat) = app.catalogs.get_mut(&profile) else {
        return;
    };
    match database {
        // a second Postgres database: close it if what it shows is cached
        Some(db) => {
            if cat.stale.contains(&vec![db.clone()])
                && let Some(i) = cat.position_of(&db, &db)
                && cat.nodes[i].is_expanded()
            {
                cat.collapse_at(i);
            }
        }
        // the profile itself: nothing it shows was ever confirmed
        None if !cat.loaded => *cat = catalog::Catalog::default(),
        None => {}
    }
}

/// The profile adit started on, drawn from the cache — but only if its
/// connection opened: a cached tree beside the reason it would not open
/// reads as a working connection.
fn seed_at_startup(app: &mut App) {
    if app.db().is_some() {
        let active = app.active_profile().to_owned();
        seed_from_cache(app, &active);
    }
}

/// Draw `profile`'s tree from the disk cache, if it has an entry that still
/// matches what the profile points at. Reads a file and nothing else — it
/// cannot open a connection.
fn seed_from_cache(app: &mut App, profile: &str) {
    let Some(dir) = app.cache_dir.clone() else {
        return;
    };
    let Some(target) = app
        .profiles
        .iter()
        .find(|p| p.name == profile)
        .map(|p| p.target.clone())
    else {
        return;
    };
    if let Some(entry) = cache::load(&dir, profile, &target) {
        app.catalog_of(profile).seed(entry);
        app.rebuild_workspace();
    }
}

/// Save `profile`'s catalog after a fresh reply. Encoded here, written on a
/// blocking thread: the render loop does no IO.
fn save_cache(app: &mut App, profile: &str) {
    let Some(dir) = app.cache_dir.clone() else {
        return;
    };
    let Some(target) = app
        .profiles
        .iter()
        .find(|p| p.name == profile)
        .map(|p| p.target.clone())
    else {
        return;
    };
    let Some(cat) = app.catalogs.get(profile) else {
        return;
    };
    if cat.databases.is_empty() {
        return;
    }
    let Ok(text) = serde_json::to_string(&cat.entry(&target)) else {
        return;
    };
    let profile = profile.to_owned();
    let ticket = cache::ticket();
    // a cache that could not be written costs one slow expand next time;
    // not worth a status line over the thing you are actually doing
    tokio::task::spawn_blocking(move || {
        let _ = cache::save_in_order(&dir, &profile, &text, ticket);
    });
}

/// The top level of a connection's tree.
fn databases_arrived(app: &mut App, origin: &Origin, names: Vec<String>, tx: &mpsc::Sender<Msg>) {
    app.busy = app.running.is_some();
    let n = names.len();
    app.catalog_of(&origin.profile).set_databases(names);
    save_cache(app, &origin.profile);
    // only narrate the one being looked at; the others load quietly
    if origin.profile == app.active_profile() {
        app.status = format!("{n} databases");
    }
    // On Postgres the tables are two levels down instead of one, and
    // only the connected database has any. Opening it without being
    // asked keeps them the same ⏎ away they have always been, and makes
    // the level that is reachable obvious.
    if let Some(db) = app.dbs.get(&origin.profile).cloned()
        && let Some(connected) = db.connected_database().map(str::to_owned)
    {
        app.busy = true;
        spawn_schemas(&db, tx, connected, origin.clone());
    }
}

/// A freshly written config's profiles.
fn profiles_reloaded(app: &mut App, rows: Vec<ProfileRow>) {
    app.status = format!("{} profiles loaded", rows.len());
    // under `-g`, a profile edited out of the group leaves the session,
    // and says where it went rather than just disappearing
    if !app.scope.is_empty() {
        let gone: Vec<&str> = app
            .profiles
            .iter()
            .filter(|old| !rows.iter().any(|new| new.name == old.name))
            .map(|old| old.name.as_str())
            .collect();
        if !gone.is_empty() {
            app.status = format!(
                "{} left this session: no longer in {}",
                gone.join(", "),
                app.scope.join("+")
            );
        }
    }
    // A profile pointed somewhere else keeps nothing it listed before: the
    // next reply would merge into the old server's tree and be saved under
    // the new target, which is the mismatch the fingerprint exists to stop.
    // Its in-flight replies are from the old target too, so they go.
    let moved: Vec<String> = rows
        .iter()
        .filter(|new| {
            app.profiles
                .iter()
                .any(|old| old.name == new.name && old.target != new.target)
        })
        .map(|p| p.name.clone())
        .collect();
    for name in moved {
        app.catalogs.remove(&name);
        app.invalidate(&name);
    }
    app.profiles = rows;
}

/// Write the reference config, then pick up the profiles in it.
///
/// Not a wizard: adit writes the file it already ships as an example and
/// says where. Editing it is the editor's job, and the task that started
/// this project is explicit that config must work without a wizard.
fn create_config(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    path: std::path::PathBuf,
) {
    if let Err(e) = crate::config::write_example(&path) {
        app.status = whole(&e);
        return;
    }
    app.status = format!("wrote {} — edit it, then ␣p", path.display());

    let (reg, tx) = (reg.clone(), tx.clone());
    let origin = app.origin(&app.active);
    tokio::spawn(async move {
        // reading it back rather than trusting what was written: a
        // template that does not parse is a bug worth hearing about from
        // the same path a hand-edited file would report it
        let work = match crate::config::Config::load(&path) {
            Ok(cfg) => {
                let mut guard = reg.lock().await;
                // nothing to close: this path only runs where there was
                // no config at all, so no profile has changed under a
                // connection
                let _ = guard.adopt(cfg).await;
                Work::Profiles(guard.rows())
            }
            Err(e) => Work::Status(format!(
                "wrote it, but could not read it back: {}",
                whole(&e)
            )),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

fn reopen(app: &mut App, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>, access: Access) {
    if let (Some(running), Some(db)) = (app.running.take(), app.db()) {
        tokio::spawn(async move { cancel_in_flight(&db, Some(running)).await });
    }
    // the same connection at a different access level is a new connection
    let active = app.active.clone();
    let origin = app.invalidate(&active);
    app.busy = true;
    app.status = format!("reopening {} as {}…", app.active, verbose(access));

    let (reg, tx, name) = (reg.clone(), tx.clone(), app.active.clone());
    tokio::spawn(async move {
        let work = match reg.lock().await.reopen_with(&name, access).await {
            Ok(db) => Work::Reopened(access, db),
            Err(e) => Work::ReopenFailed(access, whole(&e)),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

fn new_query_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("adit-{n:x}")
}

#[cfg(test)]
mod tests;

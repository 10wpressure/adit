//! Three panes: catalog, editor, results. The render loop never awaits a
//! query; work is spawned and reports back over a channel.
//!
//! Every spawned reply carries an `Origin`: the connection it ran on, and
//! that connection's `Generation` when it started. A reply from a
//! connection that has since been closed, reopened or swapped is dropped —
//! without that, a slow catalog fetch would fill the tree with what the
//! connection used to be, which looks like a glitch rather than the wrong
//! server.

mod browse;
mod cache;
mod catalog;
mod catalog_load;
mod clip;
pub mod complete;
pub mod csv;
mod draw;
mod export;
mod filter;
pub mod form;
pub mod history;
mod keys;
pub mod langmap;
mod leader;
mod marks;
mod mouse;
mod paste;
pub mod picker;
mod profiles;
mod query;
mod restore;
mod sql;
pub mod tabs;
pub mod theme;
pub mod workspace;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyEventKind};
use edtui::{EditorEventHandler, EditorState, Lines};
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::conn::{Generation, ProfileRow, Registry, SWEEP_EVERY};
use crate::db::{Access, Db, QueryResult};
use catalog::Catalog;
use catalog_load::{
    columns_arrived, databases_arrived, drop_cached_under, index_arrived, list_failed,
    load_catalog_if_needed, not_open, preview_due, refresh_stale_tables, save_cache,
    seed_at_startup, seed_from_cache, spawn_catalog_view, spawn_columns, spawn_databases,
    spawn_schemas, spawn_tables, which_connection,
};
use export::{
    copy_row, copy_to_clipboard, export_clipboard, export_file, write_query, yank_target,
};
use keys::Focus;
use profiles::{
    close_now, connected, create_config, delete_profile, disconnect, edit_config_file,
    offer_config, profile_saved, profiles_reloaded, reload_profiles, reopen, request_access,
    request_switch, save_profile, sweep_idle, swept, switch_failed,
};
pub use query::cancel_in_flight;
use query::{
    accept_completion, after_typing, cancel_aside, open_menu, query_replied, refresh_menu,
    start_query, step_history,
};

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

/// Everything a spawned task reports back.
enum Msg {
    /// tagged with the connection it ran on
    Work(Origin, Work),
    /// these were closed, and why; not tied to any query
    Closed(Vec<String>, ClosedBy),
}

/// Why connections were closed, so the status line says the right thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosedBy {
    /// nobody used them for a while
    Idle,
    /// a reload changed how they open: their settings or their access
    Reload,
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
    /// `running`, and only when it is the reply to that query
    Query(Box<QueryReply>),
    /// a table's columns or indexes, drawn in the grid. Not `Query`: it
    /// answers no query, and taking `running` with it left a query still
    /// on the server with nothing to cancel it by
    Catalogue(Box<Result<QueryResult, String>>),
    Status(String),
    /// said in passing: it ends no work, so the spinner is left to what
    /// is still running — a switch the failed cancel was on its way to
    Aside(String),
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

/// A query's answer, addressed to the request and the tab that sent it.
///
/// The connection is the reply's `Origin`. Addressed rather than handed to
/// whatever is on screen when it lands: an older query's reply cleared a
/// newer one's handle, and a result from the connection you had just left
/// was drawn under the one you had moved to.
pub struct QueryReply {
    /// the id `running` holds while this query is in flight
    pub id: String,
    /// the tab it was run from, on its own connection: an id, since tab
    /// numbers are reused
    pub tab: tabs::TabId,
    result: query::Outcome,
    /// it was cancelled and the server did not confirm the kill
    pub still_running: bool,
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
    browse: Option<Box<browse::Browse>>,
    /// queries a newer one cancelled. Their replies are dropped: the newer
    /// query's answer is the one wanted, and an older reply landing after
    /// it would replace it. A query cancelled any other way — esc, a
    /// switch — still says how that went, in the tab that ran it.
    superseded: HashSet<String>,
    /// how many switches were asked for, and where the latest one was to.
    /// They no longer wait for one another, so one to a slow server can
    /// finish after a later one to a fast server; only the latest moves
    /// you.
    switch_seq: u64,
    switching_to: Option<String>,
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
    mouse: mouse::State,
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

    /// `␣w`. Asks first when there is a query in the tab: closing
    /// discards that buffer, and nothing else in adit destroys text
    /// without a question. Reported as "I pressed ␣t, ␣w, and the query
    /// is gone", which is exactly what it did.
    fn ask_close_tab(&mut self) {
        let (at, of) = self.tab_position();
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

    /// Move within this connection's tabs. `what` decides which.
    ///
    /// The live buffer is handed to `tabs` and comes back either way: a
    /// refused move returns it untouched, which is why these methods
    /// return a `Result` rather than an `Option`.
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
                self.focus = if self.browse.is_some() {
                    Focus::Results
                } else {
                    Focus::Editor
                };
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
            browse: self.browse.take(),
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
        self.browse = grid.browse;
        // the pane is a different thing now, even if it is now empty
        self.result_epoch += 1;
    }

    /// Which tabs exist, in order, for the title.
    pub(crate) fn tab_numbers(&self) -> Vec<usize> {
        self.tabs
            .get(&self.active)
            .map_or_else(|| vec![1], |t| t.open().to_vec())
    }

    /// Where the tabs are, for the pane title.
    /// The live tab's id on the active connection, for a query run from
    /// it. Made here if this connection has had no tabs yet: its one tab
    /// needs an id as much as a ninth does.
    fn current_tab_id(&mut self) -> tabs::TabId {
        self.tabs
            .entry(self.active.clone())
            .or_default()
            .current_id()
    }

    fn tab_position(&self) -> (usize, usize) {
        self.tabs
            .get(&self.active)
            .map_or((1, 1), |t| (t.current(), t.count()))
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

    /// Choosing an open connection also supersedes an outstanding open
    /// for that same name. Its reply would clear the new query's handle.
    fn overtaken(&self, name: &str) -> bool {
        self.switching_to
            .as_deref()
            .is_some_and(|to| to != name || (self.active == name && self.dbs.contains_key(name)))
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

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent configuration flags"
)]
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
    pub mouse_enabled: bool,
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
            mouse_enabled: false,
            scope: Vec::new(),
        }
    }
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
        mouse_enabled,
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
        browse: None,
        superseded: HashSet::new(),
        switch_seq: 0,
        switching_to: None,
        widths: Vec::new(),
        col_offset: 0,
        row: 0,
        row_offset: 0,
        visible_rows: 1,
        result_epoch: 0,
        drawn: draw::Drawn::default(),
        mouse: mouse::State {
            enabled: mouse_enabled,
            ..mouse::State::default()
        },
        status: match &opening_failed {
            Some(e) => format!("{e} · ⏎ another connection in the tree"),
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

/// The terminal goes back to the shell for as long as `$EDITOR` has the
/// config, comes back afterwards, and the config is reloaded.
fn edit_config_in_place(
    app: &mut App,
    restore: &restore::Restore,
    // held to the end, as it was before this was a function: the old
    // terminal goes once the new one has been taken
    _spent: ratatui::DefaultTerminal,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
) -> Result<ratatui::DefaultTerminal> {
    restore.now();
    let outcome = edit_config_file();
    let mut terminal = restore::take(app.mouse.enabled);
    // the guard was spent by the `now` above, and `take` has just taken
    // the terminal again
    restore.rearm();
    terminal.clear()?;
    match outcome {
        Ok(()) => {
            app.status = "reloading the config…".into();
            reload_profiles(
                reg,
                tx,
                app.origin(&app.active),
                crate::config::Config::path(),
            );
        }
        Err(e) => app.status = whole(&e),
    }
    Ok(terminal)
}

/// A hangup, a terminate or an interrupt, taken as a quit.
///
/// Closing the terminal, the pane or the window sends SIGHUP. Ended where
/// it stood, adit leaves the terminal raw and its connections open, and
/// a secret helper still waiting on a prompt, in a process group of its
/// own, running with nobody to end it. Taken here, they leave the loop
/// the way `^C` does and every way out below runs. An interrupt is a key
/// in a raw terminal, so SIGINT only comes from outside, as `kill -INT`.
///
/// While one is alive, `main`'s watcher leaves these signals to it.
struct Hangup {
    #[cfg(unix)]
    signals: Vec<tokio::signal::unix::Signal>,
}

impl Hangup {
    fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let signals = [
                SignalKind::hangup(),
                SignalKind::terminate(),
                SignalKind::interrupt(),
            ]
            .into_iter()
            .filter_map(|k| signal(k).ok())
            .collect();
            TAKES_SIGNALS.store(true, std::sync::atomic::Ordering::SeqCst);
            Self { signals }
        }
        #[cfg(not(unix))]
        Self {}
    }

    /// Resolves when one arrives; never, when none can.
    async fn next(&mut self) {
        #[cfg(unix)]
        if !self.signals.is_empty() {
            let waits = self.signals.iter_mut().map(|s| Box::pin(s.recv()));
            futures::future::select_all(waits).await;
            return;
        }
        std::future::pending::<()>().await;
    }
}

impl Drop for Hangup {
    fn drop(&mut self) {
        TAKES_SIGNALS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

static TAKES_SIGNALS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the TUI is up and takes `^C`, terminate and hangup as a quit,
/// so the screen is put back before adit goes. Until then, and after, a
/// signal ends adit where it stands.
pub fn takes_signals() -> bool {
    TAKES_SIGNALS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Ends any secret helper still running when the TUI does, however it
/// does: a profile still opening as you quit, or an error on the way out.
/// The runtime waits for blocking work before it lets the process go, so
/// a helper left hanging would hold up the quit until its deadline as well
/// as outlive it.
struct EndHelpers;

impl Drop for EndHelpers {
    fn drop(&mut self) {
        crate::config::end_secret_helpers();
    }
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
    let (restore, _helpers) = (restore::Restore::install(), EndHelpers);
    // before the terminal is raw: until here a signal ends adit outright,
    // which is right while there is no screen to put back
    let mut hangup = Hangup::new();
    let mut terminal = restore::take(settings.mouse_enabled);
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
            terminal = edit_config_in_place(&mut app, &restore, terminal, &reg, &tx)?;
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
                Some(Ok(Event::Mouse(event))) => mouse::handle(&mut app, event, &reg, &tx),
                Some(Ok(_)) => {}        // resize and focus: redraw only
                Some(Err(e)) => { app.status = format!("input error: {e}"); }
                None => break,           // terminal closed
            },
            _ = sweep.tick() => sweep_idle(&reg, &tx),
            () = hangup.next() => break,
        }
    }

    // explicit, so the messages below are not written to a screen that is
    // about to be torn down; the guard covers the paths that never get here
    restore.now();
    crate::config::end_secret_helpers(); // before anything below can wait
    if let Some(at) = first_frame {
        crate::timing("first frame", at);
    }

    // the screen is restored, so stderr is where this belongs now
    if let Some(db) = app.db()
        && let Some(why) = cancel_in_flight(&db, app.running.take()).await
    {
        eprintln!("adit: on exit, {why}");
    }
    for name in crate::conn::close_all(&reg).await {
        eprintln!(
            "adit: on exit, close of {name:?} unconfirmed after {:?}",
            crate::db::SHUTDOWN_GRACE
        );
    }
    Ok(())
}

/// `tx` is here because a switch has to schedule the new connection's
/// catalog load. Without it this set `busy` and waited for a fetch nobody
/// had started, so every profile after the first showed an empty tree.
fn apply(app: &mut App, msg: Msg, tx: &mpsc::Sender<Msg>) {
    let (origin, work) = match msg {
        Msg::Closed(names, by) => return swept(app, &names, by),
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
        if let Work::Query(reply) = work
            && matches!(reply.result, query::Outcome::Browse(_))
            && app.running.as_ref().is_some_and(|(id, _)| *id == reply.id)
        {
            app.running = None;
            app.busy = false;
        }
        return;
    }
    match work {
        // taken above, before the epoch guard
        Work::PreviewDue(..) | Work::Previewed(..) => {}
        Work::Query(reply) => query_replied(app, &origin.profile, *reply),
        Work::Catalogue(r) => {
            app.busy = app.running.is_some();
            app.view_arrived(&origin.profile, *r);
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
        Work::Aside(s) => app.status = s,
        // a switch overtaken by a later one moves nothing: it is open, and
        // the sweep will close it if you never come back to it
        Work::Connected(name, _) | Work::SwitchFailed(name, ..) if app.overtaken(&name) => {}
        Work::Connected(name, db) => connected(app, &name, &db, tx),
        Work::SwitchFailed(name, why, server) => switch_failed(app, name, why, &server),
        Work::ListFailed(u) => list_failed(app, &origin.profile, &u),
        // a swap no longer holds up a switch, so it can finish after you
        // left: its connection is filed under its own name, and the screen
        // is someone else's
        Work::Reopened(_, db) if origin.profile != app.active => {
            app.dbs.insert(origin.profile, db);
        }
        Work::ReopenFailed(..) if origin.profile != app.active => {}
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
            // the attempt dropped a database list still on its way from
            // this connection, and it is the live one again: ask again.
            // Before the status, which is the line worth leaving on screen.
            load_catalog_if_needed(app, tx);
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

/// Answer a pending question. `yes` runs the action it was guarding.
fn answer(app: &mut App, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>, yes: bool) {
    let Some(c) = app.confirm.take() else { return };
    match (yes, c.action) {
        (true, Pending::Reopen(access)) => reopen(app, reg, tx, access),
        (true, Pending::Disconnect(profile)) => close_now(app, reg, tx, profile),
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

#[cfg(test)]
mod tests;

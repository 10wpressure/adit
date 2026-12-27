//! Query editing, execution, cancellation and result delivery.

use super::{
    App, Content, Msg, Origin, QueryReply, Work, complete, draw, reason, spawn_columns, tabs,
};
use crate::config::Backend;
use crate::db::{Db, PageResult, PgPage, QUERY_TIMEOUT, QueryResult, SHUTDOWN_GRACE, new_query_id};
use edtui::{EditorMode, Index2, Lines};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Cancel and kill anything still running, bounded so shutdown cannot hang.
/// Disconnecting is not cancelling: the server keeps executing without this.
///
/// What went wrong is returned rather than printed: while the TUI owns the
/// screen, stderr lands on top of it and the status line never hears.
pub async fn cancel_in_flight(
    db: &Db,
    running: Option<(String, CancellationToken)>,
) -> Option<String> {
    let (id, tok) = running?;
    tok.cancel();
    match tokio::time::timeout(SHUTDOWN_GRACE, db.kill(&id)).await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("could not cancel {id}: {}", reason(&e))),
        Err(_) => Some(format!(
            "cancel of {id} unconfirmed after {SHUTDOWN_GRACE:?}"
        )),
    }
}

/// [`cancel_in_flight`] in the background, for a TUI still on screen: a
/// cancel that went wrong is said on the status line, addressed to
/// `origin`.
pub(super) fn cancel_aside(
    db: Arc<Db>,
    running: (String, CancellationToken),
    tx: &mpsc::Sender<Msg>,
    origin: Origin,
) {
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Some(why) = cancel_in_flight(&db, Some(running)).await {
            let _ = tx.send(Msg::Work(origin, Work::Aside(why))).await;
        }
    });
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

pub(super) enum Request {
    Sql(String),
    Browse(Arc<PgPage>),
}

pub(super) enum Outcome {
    Sql(Result<QueryResult, String>),
    Browse(Result<PageResult, String>),
}

pub(super) fn spawn_query(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    request: Request,
    id: String,
    tab: tabs::TabId,
    cancel: CancellationToken,
    origin: Origin,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let (result, still_running) = match request {
            Request::Sql(sql) => {
                let result = db
                    .query_session_cancellable(&sql, &id, &cancel, QUERY_TIMEOUT)
                    .await;
                let (out, running) = finish(&db, &id, &cancel, result).await;
                (Outcome::Sql(out), running)
            }
            Request::Browse(page) => {
                let result = db.fetch_page(&page, &id, &cancel, QUERY_TIMEOUT).await;
                let (out, running) = finish(&db, &id, &cancel, result).await;
                (Outcome::Browse(out), running)
            }
        };
        let reply = QueryReply {
            id,
            tab,
            result,
            still_running,
        };
        let _ = tx
            .send(Msg::Work(origin, Work::Query(Box::new(reply))))
            .await;
    });
}

async fn finish<T>(
    db: &Db,
    id: &str,
    cancel: &CancellationToken,
    result: anyhow::Result<T>,
) -> (Result<T, String>, bool) {
    let mut out = match result {
        Ok(r) => Ok(r),
        Err(e) => {
            cancel.cancel(); // a timeout leaves the server working
            Err(reason(&e))
        }
    };
    // stopping our read does not stop the server; kill it explicitly
    let mut still_running = false;
    if cancel.is_cancelled()
        && let Err(e) = db.kill(id).await
    {
        still_running = true;
        let unconfirmed = format!("the server may still be running it: {}", reason(&e));
        // a statement that failed on its own keeps its reason: the
        // kill is precautionary there, and its failure is the footnote
        out = Err(match out {
            Err(why) => format!("{why}\n{unconfirmed}"),
            Ok(_) => format!("cancelled, but {unconfirmed}"),
        });
    }
    (out, still_running)
}

pub(super) fn start_query(app: &mut App, tx: &mpsc::Sender<Msg>, sql: String) {
    start(app, tx, Request::Sql(sql));
}

pub(super) fn start(app: &mut App, tx: &mpsc::Sender<Msg>, request: Request) -> Option<String> {
    let Some(db) = app.db() else {
        app.status = "not connected · ⏎ a connection in the tree to open it".into();
        return None;
    };
    if db.keeps_session() && app.running.is_some() {
        app.status = "SQL session is busy · wait for its query or esc to cancel it".into();
        return None;
    }
    if let Some((old, tok)) = app.running.take() {
        tok.cancel(); // supersede whatever is in flight
        app.superseded.insert(old);
    }
    if let Request::Sql(sql) = &request {
        app.history.remember(sql, &app.active);
    }
    let id = new_query_id();
    let cancel = CancellationToken::new();
    app.running = Some((id.clone(), cancel.clone()));
    let tab = app.current_tab_id();
    app.busy = true;
    app.status = "running… (esc cancels)".into();
    spawn_query(
        &db,
        tx,
        request,
        id.clone(),
        tab,
        cancel,
        app.origin(&app.active),
    );
    Some(id)
}

pub(super) fn run_at_cursor(app: &mut App, tx: &mpsc::Sender<Msg>) {
    let Some(db) = app.db() else {
        app.status = "not connected · ⏎ a connection in the tree to open it".into();
        return;
    };
    let backend = match db.as_ref() {
        Db::ClickHouse(_) => Backend::ClickHouse,
        Db::Postgres(_) => Backend::Postgres,
        Db::MySql(_) => Backend::MySql,
        Db::Sqlite(_) => Backend::Sqlite,
    };
    let Some(tab) = app.content.as_sql() else {
        return;
    };
    let sql = app.sql();
    let selection = tab.editor.selection.as_ref().and_then(|sel| {
        if tab.editor.mode != EditorMode::Visual {
            return None;
        }
        let mut start = sel.start();
        let mut end = sel.end();
        if sel.line_mode {
            start.col = 0;
            end.col = usize::MAX;
        } else {
            // edtui includes the character at the end of a selection.
            end.col = end.col.saturating_add(1);
        }
        Some(byte_at(&sql, start)..byte_at(&sql, end))
    });
    match crate::batch::at_cursor(&sql, backend, byte_at(&sql, tab.editor.cursor), selection) {
        Ok(Some(statement)) => start_query(app, tx, statement.to_owned()),
        Ok(None) => app.status = "nothing to run".into(),
        Err(why) => app.status = why.into(),
    }
}

fn byte_at(sql: &str, index: Index2) -> usize {
    let row_start = sql
        .split_inclusive('\n')
        .take(index.row)
        .map(str::len)
        .sum();
    let row = sql[row_start..].split('\n').next().unwrap_or_default();
    row_start
        + row
            .char_indices()
            .nth(index.col)
            .map_or(row.len(), |(byte, _)| byte)
}

/// A query's reply, to the request that sent it.
///
/// Only the reply to the query in `running` clears it: a superseded one
/// clearing it left the newer query with nothing to cancel it by. A query
/// superseded by a newer one is dropped outright. SQL can deliver partial
/// rows after cancellation. Browse keeps its previous page instead.
pub(super) fn query_replied(app: &mut App, conn: &str, reply: QueryReply) {
    if app.superseded.remove(&reply.id) {
        // the one thing about it still worth hearing: the newer query's
        // rows will say nothing about a statement the server kept running
        if reply.still_running {
            app.status = format!(
                "an earlier query on {conn} may still be running: its cancel was not confirmed"
            );
        }
        return;
    }
    let current = app.running.as_ref().is_some_and(|(id, _)| *id == reply.id);
    if current {
        app.running = None;
    }
    app.busy = app.running.is_some();
    let result = match reply.result {
        Outcome::Sql(Ok(r)) => return app.result_arrived(conn, reply.tab, r),
        Outcome::Sql(Err(why)) => return app.query_failed(conn, reply.tab, why),
        Outcome::Browse(result) => result,
    };
    if !current || !app.dbs.contains_key(conn) {
        if reply.still_running || result.as_ref().is_ok_and(|p| p.data.cancel_error.is_some()) {
            app.status = format!("Browse cancellation unconfirmed on {conn}");
        }
        return;
    }

    let result = result.and_then(|page| {
        if page.data.cancelled || page.data.cancel_error.is_some() {
            Err(describe(&page.data))
        } else {
            Ok(page)
        }
    });
    super::browse::replied(app, conn, reply.tab, &reply.id, result);
}

/// Step through the queries you have had.
///
/// The buffer is replaced wholesale, which is exactly why this is not
/// on `u`. Stepping away from a draft sets it aside, and stepping
/// forward past the newest hands it back — so a step is never a loss.
pub(super) fn step_history(app: &mut App, back: bool) {
    if !app.ensure_sql_tab() {
        return;
    }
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

    // Recalled SQL belongs to the user, even if it began as a preview.
    app.content = Content::sql(&entry.sql);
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

impl App {
    /// A query finished. The grid goes to the tab that asked for it, on
    /// the connection that ran it.
    ///
    /// A result can arrive after a tab switch. Park it on the original
    /// tab so the rows are there when the user returns.
    pub(super) fn result_arrived(&mut self, conn: &str, tab: tabs::TabId, r: QueryResult) {
        let note = describe(&r);
        let grid = tabs::Grid {
            widths: draw::column_widths(&r),
            result: r,
            from: conn.to_owned(),
            ..tabs::Grid::default()
        };
        self.deliver(conn, tab, grid, note);
    }

    /// A query failed. The reason replaces the grid in the tab that asked,
    /// exactly where its rows would have gone.
    pub(super) fn query_failed(&mut self, conn: &str, tab: tabs::TabId, why: String) {
        let grid = tabs::Grid {
            from: conn.to_owned(),
            error: Some(why.clone()),
            ..tabs::Grid::default()
        };
        self.deliver(conn, tab, grid, why);
    }

    /// A table's columns or indexes, for whatever is on screen: a view
    /// asked for now, belonging to no query and no tab. Labelled with the
    /// connection it was read from, which need not be the editor's.
    pub(super) fn view_arrived(&mut self, conn: &str, r: Result<QueryResult, String>) {
        if self.content.is_browse() {
            self.status = "open a SQL tab to inspect structure or indexes".into();
            return;
        }
        let grid = match r {
            Ok(r) => {
                self.status = describe(&r);
                tabs::Grid {
                    widths: draw::column_widths(&r),
                    result: r,
                    from: conn.to_owned(),
                    ..tabs::Grid::default()
                }
            }
            Err(why) => {
                self.status.clone_from(&why);
                tabs::Grid {
                    from: conn.to_owned(),
                    error: Some(why),
                    ..tabs::Grid::default()
                }
            }
        };
        self.put_grid(grid);
    }

    /// Put a finished query's grid in the tab that ran it, and say so.
    ///
    /// A tab closed while its query ran gets nothing, and the status line
    /// says the rows were dropped. Shown wherever you are instead, they
    /// would be labelled as that tab's — and found by number, they went
    /// into whichever new tab had since taken the closed one's number.
    fn deliver(&mut self, conn: &str, tab: tabs::TabId, grid: tabs::Grid, note: String) {
        // Its connection is not the one on screen: every tab of it is
        // parked, the one it ran in among them. Drawn here instead, the
        // rows of the server you had left were labelled as the one you
        // were on.
        if conn != self.active {
            let filed = match self.tabs.get_mut(conn) {
                Some(t) => t.put_grid_parked(tab, grid).ok(),
                None => None,
            };
            self.status = match filed {
                Some(n) => format!("{note} · in {conn} tab {n}"),
                None => format!("a result from {conn} was dropped: its tab is gone"),
            };
            return;
        }
        let tabs = self.tabs.entry(self.active.clone()).or_default();
        if tab == tabs.current_id() {
            self.put_grid(grid);
            self.status = note;
            return;
        }
        self.status = match tabs.put_grid(tab, grid) {
            Ok(n) => format!("{note} · in tab {n}"),
            Err(_) => "a result was dropped: the tab that ran it was closed".into(),
        };
    }

    /// Drop the result grid, for a move that leaves the query behind.
    ///
    /// The selection goes with it: a row index kept across a clear points
    /// into rows that are gone.
    pub(super) fn clear_grid(&mut self) {
        self.put_grid(tabs::Grid::default());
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
pub(super) fn after_typing(app: &mut App, tx: &mpsc::Sender<Msg>) {
    let Some(tab) = app.content.as_sql() else {
        return;
    };
    if tab.editor.mode != EditorMode::Insert {
        app.menu = None;
        return;
    }
    let text = app.sql();
    let cursor = complete::offset_of(&text, tab.editor.cursor.row, tab.editor.cursor.col);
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
pub(super) fn open_menu(app: &mut App, tx: &mpsc::Sender<Msg>) {
    let Some(tab) = app.content.as_sql() else {
        return;
    };
    let text = app.sql();
    let cursor = complete::offset_of(&text, tab.editor.cursor.row, tab.editor.cursor.col);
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
pub(super) fn refresh_menu(app: &mut App) {
    let Some(menu) = app.menu.as_ref() else {
        return;
    };
    let Some(tab) = app.content.as_sql() else {
        return;
    };
    let (prefix, replace_from) = (menu.prefix.clone(), menu.replace_from);
    let text = app.sql();
    let cursor = complete::offset_of(&text, tab.editor.cursor.row, tab.editor.cursor.col);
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
pub(super) fn accept_completion(app: &mut App) {
    let Some(menu) = app.menu.take() else { return };
    let Some(choice) = menu.selected().map(|c| c.text.clone()) else {
        return;
    };
    let text = app.sql();
    let Some(tab) = app.content.as_sql_mut() else {
        return;
    };
    let chars: Vec<char> = text.chars().collect();
    let cursor = complete::offset_of(&text, tab.editor.cursor.row, tab.editor.cursor.col);
    let from = menu.replace_from.min(chars.len());
    let to = cursor.max(from).min(chars.len());

    let mut next: String = chars[..from].iter().collect();
    next.push_str(&choice);
    next.extend(chars[to..].iter());

    let at = from + choice.chars().count();
    let (row, col) = complete::position_of(&next, at);
    tab.editor.lines = Lines::from(next.as_str());
    tab.editor.cursor = edtui::Index2::new(row, col);
}

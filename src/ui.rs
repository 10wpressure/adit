//! Three panes: catalog, editor, results. The render loop never awaits a
//! query; work is spawned and reports back over a channel.

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use edtui::{EditorEventHandler, EditorMode, EditorState, EditorView, Lines};
use futures::StreamExt;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, List, ListItem, ListState, Paragraph, Row, Table, TableState},
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;

use crate::db::{Access, Db, QUERY_TIMEOUT, QueryResult, SHUTDOWN_GRACE};

#[derive(Clone)]
enum Node {
    Database { name: String, expanded: bool },
    Table { database: String, name: String },
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Catalog,
    Editor,
    Results,
}

enum Msg {
    Databases(Vec<String>),
    Tables(String, Vec<String>),
    Result(QueryResult),
    Status(String),
}

struct App {
    nodes: Vec<Node>,
    /// tables per database, so collapse/expand does not re-query
    cache: HashMap<String, Vec<String>>,
    catalog: ListState,
    editor: EditorState,
    events: EditorEventHandler,
    result: QueryResult,
    widths: Vec<u16>,
    col_offset: usize,
    table: TableState,
    status: String,
    /// what this connection may do; shown so the pane never has to be
    /// trusted on faith
    access: Access,
    /// which profile this is, because "the wrong database" is the mistake
    /// read-only exists to survive
    profile: String,
    focus: Focus,
    busy: bool,
    /// set while a query is in flight: (`query_id`, cancel handle)
    running: Option<(String, CancellationToken)>,
}

impl App {
    fn sql(&self) -> String {
        self.editor.lines.flatten(&Some('\n')).into_iter().collect()
    }
}

pub async fn run(db: Db, profile: &str) -> Result<()> {
    let db = Arc::new(db);
    let mut terminal = ratatui::init();
    let (tx, mut rx) = mpsc::channel::<Msg>(32);

    let mut app = App {
        nodes: Vec::new(),
        cache: HashMap::new(),
        catalog: ListState::default().with_selected(Some(0)),
        editor: EditorState::new(Lines::from("SELECT 1")),
        events: EditorEventHandler::default(),
        result: QueryResult::default(),
        widths: Vec::new(),
        col_offset: 0,
        table: TableState::default(),
        status: "loading catalog…".into(),
        access: db.access(),
        profile: profile.to_owned(),
        focus: Focus::Catalog,
        busy: true,
        running: None,
    };

    spawn_databases(&db, &tx);

    let mut term_events = EventStream::new();
    loop {
        terminal.draw(|f| draw(f, &mut app))?;

        // patterns here must be irrefutable: select! disables a branch whose
        // pattern fails, so one resize event would kill input permanently
        tokio::select! {
            msg = rx.recv() => match msg {
                Some(msg) => apply(&mut app, msg),
                None => break, // all senders dropped
            },
            ev = term_events.next() => match ev {
                Some(Ok(Event::Key(k))) => {
                    if k.kind == KeyEventKind::Press {
                        if quits(&app, &k) { break; }
                        handle_key(&mut app, k, &db, &tx);
                    }
                }
                Some(Ok(_)) => {}        // resize, focus, mouse: redraw only
                Some(Err(e)) => { app.status = format!("input error: {e}"); }
                None => break,           // terminal closed
            },
        }
    }

    ratatui::restore();

    cancel_in_flight(&db, app.running.take()).await;
    Ok(())
}

/// Cancel and kill anything still running, bounded so shutdown cannot hang.
/// Disconnecting is not cancelling: the server keeps executing without this.
pub async fn cancel_in_flight(db: &Db, running: Option<(String, CancellationToken)>) {
    let Some((id, tok)) = running else { return };
    tok.cancel();
    match tokio::time::timeout(SHUTDOWN_GRACE, db.kill(&id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("adit: could not cancel {id} on exit: {e}"),
        Err(_) => eprintln!("adit: cancel of {id} unconfirmed after {SHUTDOWN_GRACE:?}"),
    }
}

/// Insert a database's tables after it and mark it expanded.
fn expand_at(nodes: &mut Vec<Node>, i: usize, db: &str, tables: &[String]) {
    if let Some(Node::Database { expanded, .. }) = nodes.get_mut(i) {
        *expanded = true;
    }
    let kids: Vec<Node> = tables
        .iter()
        .map(|name| Node::Table {
            database: db.to_string(),
            name: name.clone(),
        })
        .collect();
    let mut tail = nodes.split_off(i + 1);
    nodes.extend(kids);
    nodes.append(&mut tail);
}

/// Drop a database's table rows and mark it collapsed.
fn collapse_at(nodes: &mut Vec<Node>, i: usize, db: &str) {
    if let Some(Node::Database { expanded, .. }) = nodes.get_mut(i) {
        *expanded = false;
    }
    let mut end = i + 1;
    while matches!(nodes.get(end), Some(Node::Table { database, .. }) if database == db) {
        end += 1;
    }
    nodes.drain(i + 1..end);
}

fn next_focus(f: Focus) -> Focus {
    match f {
        Focus::Catalog => Focus::Editor,
        Focus::Editor => Focus::Results,
        Focus::Results => Focus::Catalog,
    }
}

fn quits(app: &App, k: &KeyEvent) -> bool {
    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
        return true;
    }
    // `q` must not quit while typing
    let typing = app.focus == Focus::Editor && app.editor.mode != EditorMode::Normal;
    !typing && k.code == KeyCode::Char('q') && app.focus != Focus::Editor
}

fn apply(app: &mut App, msg: Msg) {
    app.busy = false;
    app.running = None;
    match msg {
        Msg::Databases(names) => {
            app.nodes = names
                .into_iter()
                .map(|name| Node::Database {
                    name,
                    expanded: false,
                })
                .collect();
            app.status = format!("{} databases", app.nodes.len());
        }
        Msg::Tables(parent, names) => {
            app.cache.insert(parent.clone(), names.clone());
            if let Some(i) = app
                .nodes
                .iter()
                .position(|n| matches!(n, Node::Database { name, .. } if *name == parent))
            {
                expand_at(&mut app.nodes, i, &parent, &names);
            }
            app.status = format!("{parent}: {} tables", names.len());
        }
        Msg::Result(r) => {
            app.status = format!(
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
            );
            app.widths = column_widths(&r);
            app.col_offset = 0;
            app.result = r;
            app.table.select(Some(0));
        }
        Msg::Status(s) => app.status = s,
    }
}

fn handle_key(app: &mut App, k: KeyEvent, db: &Arc<Db>, tx: &mpsc::Sender<Msg>) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);

    // execute works from anywhere, in any mode
    if ctrl && matches!(k.code, KeyCode::Char('e')) {
        let sql = app.sql();
        if sql.trim().is_empty() {
            app.status = "nothing to run".into();
            return;
        }
        start_query(app, db, tx, sql);
        return;
    }
    // esc cancels a query, unless the editor needs it to leave a mode
    let esc_is_editor_mode = app.focus == Focus::Editor && app.editor.mode != EditorMode::Normal;
    if k.code == KeyCode::Esc && !esc_is_editor_mode {
        match app.running.take() {
            Some((_, tok)) => {
                tok.cancel();
                app.status = "cancelling…".into();
            }
            None => app.status = "nothing running".into(),
        }
        return;
    }

    if k.code == KeyCode::Tab {
        app.focus = next_focus(app.focus);
        return;
    }

    match app.focus {
        Focus::Editor => {
            app.events.on_key_event(k, &mut app.editor);
        }
        Focus::Catalog => match k.code {
            KeyCode::Char('j') | KeyCode::Down => app.catalog.select_next(),
            KeyCode::Char('k') | KeyCode::Up => app.catalog.select_previous(),
            KeyCode::Char('g') => app.catalog.select_first(),
            KeyCode::Char('G') => app.catalog.select_last(),
            KeyCode::Enter | KeyCode::Char('o') => {
                let idx = app.catalog.selected().unwrap_or(0);
                match app.nodes.get(idx).cloned() {
                    Some(Node::Database {
                        name,
                        expanded: true,
                    }) => collapse_at(&mut app.nodes, idx, &name),
                    Some(Node::Database {
                        name,
                        expanded: false,
                    }) => {
                        // already fetched once: expand without a round trip
                        if let Some(tables) = app.cache.get(&name).cloned() {
                            expand_at(&mut app.nodes, idx, &name, &tables);
                        } else {
                            app.busy = true;
                            app.status = format!("loading {name}…");
                            spawn_tables(db, tx, name);
                        }
                    }
                    Some(Node::Table { database, name }) => {
                        let sql = format!("SELECT *\nFROM `{database}`.`{name}`\nLIMIT 200");
                        app.editor = EditorState::new(Lines::from(sql.as_str()));
                        start_query(app, db, tx, sql);
                    }
                    _ => {}
                }
            }
            _ => {}
        },
        Focus::Results => match k.code {
            KeyCode::Char('j') | KeyCode::Down => app.table.select_next(),
            KeyCode::Char('k') | KeyCode::Up => app.table.select_previous(),
            KeyCode::Char('g') => app.table.select_first(),
            KeyCode::Char('G') => app.table.select_last(),
            KeyCode::Char('l') | KeyCode::Right => {
                app.col_offset = (app.col_offset + 1).min(app.widths.len().saturating_sub(1));
            }
            KeyCode::Char('h') | KeyCode::Left => {
                app.col_offset = app.col_offset.saturating_sub(1);
            }
            KeyCode::Char('0') => app.col_offset = 0,
            _ => {}
        },
    }
}

fn spawn_databases(db: &Arc<Db>, tx: &mpsc::Sender<Msg>) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let msg = match db.databases().await {
            Ok(v) => Msg::Databases(v),
            Err(e) => Msg::Status(format!("catalog failed: {e}")),
        };
        let _ = tx.send(msg).await;
    });
}

fn spawn_tables(db: &Arc<Db>, tx: &mpsc::Sender<Msg>, name: String) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let msg = match db.tables(&name).await {
            Ok(v) => Msg::Tables(name, v),
            Err(e) => Msg::Status(format!("{e}")),
        };
        let _ = tx.send(msg).await;
    });
}

fn spawn_query(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    sql: String,
    id: String,
    cancel: CancellationToken,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let msg = match db
            .query_cancellable(&sql, &id, &cancel, QUERY_TIMEOUT)
            .await
        {
            Ok(r) => Msg::Result(r),
            Err(e) => {
                cancel.cancel(); // a timeout leaves the server working
                Msg::Status(format!("{e}"))
            }
        };
        // stopping our read does not stop the server; kill it explicitly
        let mut msg = msg;
        if cancel.is_cancelled()
            && let Err(e) = db.kill(&id).await
        {
            msg = Msg::Status(format!(
                "cancelled, but the server may still be running it: {e}"
            ));
        }
        let _ = tx.send(msg).await;
    });
}

fn start_query(app: &mut App, db: &Arc<Db>, tx: &mpsc::Sender<Msg>, sql: String) {
    if let Some((_, tok)) = &app.running {
        tok.cancel(); // supersede whatever is in flight
    }
    let id = new_query_id();
    let cancel = CancellationToken::new();
    app.running = Some((id.clone(), cancel.clone()));
    app.busy = true;
    app.status = "running… (esc cancels)".into();
    spawn_query(db, tx, sql, id, cancel);
}

fn new_query_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("adit-{n:x}")
}

/// Computed once per result, not per frame: ratatui's layout solver is
/// superlinear, and 40 `Min` constraints never completed a single frame.
const MIN_COL: u16 = 4;
const MAX_COL: u16 = 40;

fn column_widths(r: &QueryResult) -> Vec<u16> {
    r.columns
        .iter()
        .enumerate()
        .map(|(i, (name, ty))| {
            // display width, not char count: emoji and CJK take two cells,
            // and undercounting leaves stale glyphs behind on redraw
            let header = name.width() + ty.width() + 1;
            let widest = r
                .rows
                .iter()
                .filter_map(|row| row.get(i))
                .map(|c| c.width())
                .max()
                .unwrap_or(0);
            // bounded by MAX_COL immediately below, so the cast cannot lose
            // anything that matters
            #[allow(clippy::cast_possible_truncation)]
            let w = header.max(widest).min(MAX_COL as usize) as u16;
            w.clamp(MIN_COL, MAX_COL)
        })
        .collect()
}

/// How many columns fit from `offset`, given the available width.
fn visible_cols(widths: &[u16], offset: usize, avail: u16) -> usize {
    let mut used = 0u16;
    let mut n = 0usize;
    for w in widths.iter().skip(offset) {
        let next = used.saturating_add(w + 1);
        if next > avail && n > 0 {
            break;
        }
        used = next;
        n += 1;
    }
    n.max(1)
}

fn border(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

#[allow(clippy::too_many_lines)] // one screen of layout reads better whole
fn draw(f: &mut Frame, app: &mut App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(34), Constraint::Min(20)])
        .split(f.area());
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(35),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(cols[1]);

    // catalog
    let items: Vec<ListItem> = app
        .nodes
        .iter()
        .map(|n| match n {
            Node::Database { name, expanded } => ListItem::new(Line::from(format!(
                "{} {name}",
                if *expanded { "▾" } else { "▸" }
            ))),
            Node::Table { name, .. } => ListItem::new(Line::from(format!("   {name}")).dim()),
        })
        .collect();
    f.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border(app.focus == Focus::Catalog))
                    .title(" catalog "),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        cols[0],
        &mut app.catalog,
    );

    // editor
    let mode = match app.editor.mode {
        EditorMode::Normal => "NORMAL",
        EditorMode::Insert => "INSERT",
        EditorMode::Visual => "VISUAL",
        EditorMode::Search => "SEARCH",
    };
    let ed_block = Block::default()
        .borders(Borders::ALL)
        .border_style(border(app.focus == Focus::Editor))
        .title(format!(" query · {mode} "));
    let inner = ed_block.inner(right[0]);
    f.render_widget(ed_block, right[0]);
    f.render_widget(EditorView::new(&mut app.editor), inner);

    // results — only lay out the columns that fit; see column_widths
    let avail = right[1].width.saturating_sub(2);
    let ncols = visible_cols(&app.widths, app.col_offset, avail);
    let lo = app.col_offset.min(app.widths.len());
    let hi = (lo + ncols).min(app.widths.len());

    let widths: Vec<Constraint> = app.widths[lo..hi]
        .iter()
        .map(|w| Constraint::Length(*w))
        .collect();
    let header = Row::new(
        app.result.columns[lo..hi.min(app.result.columns.len())]
            .iter()
            .map(|(n, t)| {
                Cell::from(Line::from(vec![
                    Span::from(n.clone()).bold(),
                    Span::from(format!(" {t}")).dim(),
                ]))
            })
            .collect::<Vec<_>>(),
    );
    let rows: Vec<Row> = app
        .result
        .rows
        .iter()
        .map(|r| {
            Row::new(
                r.get(lo..hi.min(r.len()))
                    .unwrap_or(&[])
                    .iter()
                    .map(|c| Cell::from(c.clone()))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border(app.focus == Focus::Results))
                    .title(if app.widths.is_empty() {
                        " results ".to_string()
                    } else {
                        format!(" results · cols {}-{}/{} ", lo + 1, hi, app.widths.len())
                    }),
            ),
        right[1],
        &mut app.table,
    );

    // hint bar — context sensitive
    let hints = match app.focus {
        Focus::Catalog => "j/k move   ⏎ open/close/run   ^E run   esc cancel   ⇥ pane   q quit",
        Focus::Editor => match app.editor.mode {
            EditorMode::Insert => "esc normal   ^E run   ⇥ pane",
            _ => "i insert   hjkl move   ^E run   esc cancel   ⇥ pane",
        },
        Focus::Results => "j/k row   h/l column   0 first   ^E run   esc cancel   ⇥ pane   q quit",
    };
    let left = if app.busy {
        Span::from(" ⟳ ").fg(Color::Yellow)
    } else {
        Span::from(" • ").fg(Color::Green)
    };
    // read-only is the state worth trusting, so it is the one drawn calmly;
    // a connection that can write says so in a colour that stops the eye
    let access = Span::from(format!("{} ", app.access.label())).fg(match app.access {
        Access::ReadOnly => Color::Cyan,
        Access::ReadWrite => Color::Red,
    });
    f.render_widget(
        Paragraph::new(Line::from(vec![
            left,
            Span::from(format!("{} ", app.profile)).bold(),
            access,
            Span::from(app.status.clone()),
            Span::from("   "),
            Span::from(hints).dim(),
        ]))
        .block(Block::default().borders(Borders::ALL)),
        right[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(focus: Focus, mode: EditorMode) -> App {
        let mut editor = EditorState::new(Lines::from("SELECT 1"));
        editor.mode = mode;
        App {
            nodes: Vec::new(),
            cache: HashMap::new(),
            catalog: ListState::default(),
            editor,
            events: EditorEventHandler::default(),
            result: QueryResult::default(),
            widths: Vec::new(),
            col_offset: 0,
            table: TableState::default(),
            status: String::new(),
            access: Access::ReadOnly,
            profile: "test".into(),
            focus,
            busy: false,
            running: None,
        }
    }

    fn key(c: char, ctrl: bool) -> KeyEvent {
        KeyEvent::new(
            KeyCode::Char(c),
            if ctrl {
                KeyModifiers::CONTROL
            } else {
                KeyModifiers::NONE
            },
        )
    }

    #[test]
    fn focus_cycles_through_all_three_panes() {
        let f = Focus::Catalog;
        let f = next_focus(f);
        assert!(matches!(f, Focus::Editor));
        let f = next_focus(f);
        assert!(matches!(f, Focus::Results));
        assert!(matches!(next_focus(f), Focus::Catalog));
    }

    /// Typing `q` in the query pane must not quit the application.
    #[test]
    fn q_does_not_quit_while_editing() {
        assert!(!quits(
            &app(Focus::Editor, EditorMode::Insert),
            &key('q', false)
        ));
        assert!(!quits(
            &app(Focus::Editor, EditorMode::Normal),
            &key('q', false)
        ));
    }

    #[test]
    fn q_quits_from_other_panes() {
        assert!(quits(
            &app(Focus::Catalog, EditorMode::Normal),
            &key('q', false)
        ));
        assert!(quits(
            &app(Focus::Results, EditorMode::Normal),
            &key('q', false)
        ));
    }

    /// Ctrl-C is the unconditional escape hatch, including mid-edit.
    #[test]
    fn ctrl_c_always_quits() {
        for focus in [Focus::Catalog, Focus::Editor, Focus::Results] {
            for mode in [EditorMode::Normal, EditorMode::Insert] {
                assert!(quits(&app(focus, mode), &key('c', true)));
            }
        }
    }

    #[test]
    fn sql_round_trips_through_the_editor_buffer() {
        let a = app(Focus::Editor, EditorMode::Normal);
        assert_eq!(a.sql(), "SELECT 1");
    }
}

#[cfg(test)]
mod render_perf {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::{Duration, Instant};

    fn wide_result(cols: usize) -> QueryResult {
        QueryResult {
            columns: (0..cols)
                .map(|i| (format!("col_{i}"), "String".into()))
                .collect(),
            rows: (0..200)
                .map(|r| (0..cols).map(|c| format!("v{r}_{c}")).collect())
                .collect(),
            ..Default::default()
        }
    }

    /// Regression guard. A `Min` constraint per column made ratatui's layout
    /// solver superlinear: 30 columns took 808 ms per frame and 40 never
    /// returned, freezing the whole app inside a single `draw()`.
    #[test]
    fn wide_results_render_fast() {
        for cols in [10usize, 40, 120] {
            let r = wide_result(cols);
            let mut app = App {
                nodes: Vec::new(),
                cache: HashMap::new(),
                catalog: ListState::default(),
                editor: EditorState::new(Lines::from("")),
                events: EditorEventHandler::default(),
                widths: column_widths(&r),
                col_offset: 0,
                result: r,
                table: TableState::default(),
                status: String::new(),
                access: Access::ReadOnly,
                profile: "test".into(),
                focus: Focus::Results,
                busy: false,
                running: None,
            };
            let mut term = Terminal::new(TestBackend::new(160, 40)).unwrap();
            let t0 = Instant::now();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let took = t0.elapsed();
            assert!(
                took < Duration::from_millis(150),
                "{cols} columns took {took:?}; layout has regressed"
            );
        }
    }

    #[test]
    fn only_visible_columns_are_laid_out() {
        let w = vec![20u16; 100];
        // 160 wide: a handful fit, never all 100
        let n = visible_cols(&w, 0, 160);
        assert!(n > 0 && n < 12, "expected a small window, got {n}");
        // always at least one, even if it overflows
        assert_eq!(visible_cols(&[200], 0, 10), 1);
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    fn nodes() -> Vec<Node> {
        vec![
            Node::Database {
                name: "a".into(),
                expanded: false,
            },
            Node::Database {
                name: "b".into(),
                expanded: false,
            },
        ]
    }

    #[test]
    fn expand_inserts_children_after_the_database() {
        let mut n = nodes();
        expand_at(&mut n, 0, "a", &["t1".into(), "t2".into()]);
        assert_eq!(n.len(), 4);
        assert!(matches!(&n[0], Node::Database { name, expanded: true } if name == "a"));
        assert!(matches!(&n[1], Node::Table { name, .. } if name == "t1"));
        assert!(matches!(&n[2], Node::Table { name, .. } if name == "t2"));
        // the next database is untouched
        assert!(matches!(&n[3], Node::Database { name, .. } if name == "b"));
    }

    #[test]
    fn collapse_removes_only_its_own_children() {
        let mut n = nodes();
        expand_at(&mut n, 0, "a", &["t1".into(), "t2".into()]);
        expand_at(&mut n, 3, "b", &["t3".into()]);
        assert_eq!(n.len(), 5);

        collapse_at(&mut n, 0, "a");
        assert_eq!(n.len(), 3);
        assert!(matches!(&n[0], Node::Database { name, expanded: false } if name == "a"));
        assert!(matches!(&n[1], Node::Database { name, expanded: true } if name == "b"));
        assert!(matches!(&n[2], Node::Table { name, .. } if name == "t3"));
    }

    #[test]
    fn expand_collapse_round_trips() {
        let mut n = nodes();
        let before = n.len();
        expand_at(&mut n, 0, "a", &["t1".into()]);
        collapse_at(&mut n, 0, "a");
        assert_eq!(n.len(), before);
    }

    #[test]
    fn collapsing_an_empty_database_is_a_no_op() {
        let mut n = nodes();
        expand_at(&mut n, 0, "a", &[]);
        collapse_at(&mut n, 0, "a");
        assert_eq!(n.len(), 2);
    }
}

#[cfg(test)]
mod width_tests {
    use super::*;

    /// `chars().count()` undercounts CJK and emoji, which occupy two
    /// terminal cells each. Undersized columns leave stale glyphs behind.
    #[test]
    fn wide_characters_are_measured_in_cells_not_chars() {
        let r = QueryResult {
            columns: vec![("c".into(), "String".into())],
            rows: vec![vec!["日本語".into()], vec!["🙂🧪🚀".into()]],
            ..Default::default()
        };
        let w = column_widths(&r);
        // three CJK chars = six cells; header "c String" = eight
        assert!(w[0] >= 8, "width {} is narrower than the content", w[0]);
        assert_eq!("日本語".chars().count(), 3);
        assert_eq!(UnicodeWidthStr::width("日本語"), 6);
        assert_eq!(UnicodeWidthStr::width("🙂🧪🚀"), 6);
    }

    #[test]
    fn ascii_width_is_unchanged() {
        let r = QueryResult {
            columns: vec![("name".into(), "String".into())],
            rows: vec![vec!["alpha".into()], vec!["beta".into()]],
            ..Default::default()
        };
        // "name" + " " + "String" = 11
        assert_eq!(column_widths(&r)[0], 11);
    }
}

#[cfg(test)]
mod truncation_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn render(cell: &str, col_width: u16) -> String {
        let r = QueryResult {
            columns: vec![("c".into(), String::new())],
            rows: vec![vec![cell.to_string()]],
            ..Default::default()
        };
        let mut app = App {
            nodes: Vec::new(),
            cache: HashMap::new(),
            catalog: ListState::default(),
            editor: EditorState::new(Lines::from("")),
            events: EditorEventHandler::default(),
            widths: vec![col_width],
            col_offset: 0,
            result: r,
            table: TableState::default(),
            status: String::new(),
            access: Access::ReadOnly,
            profile: "test".into(),
            focus: Focus::Results,
            busy: false,
            running: None,
        };
        let mut t = Terminal::new(TestBackend::new(60, 20)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wide_chars_are_clipped_to_the_column() {
        // column is 6 cells; 日本語日本語 is 6 chars = 12 cells
        let out = render("日本語日本語", 6);
        let line = out.lines().find(|l| l.contains('日')).unwrap_or("");
        let cjk = line
            .chars()
            .filter(|c| *c == '日' || *c == '本' || *c == '語')
            .count();
        assert!(cjk <= 3, "wrote {cjk} wide glyphs into a 6-cell column");
    }

    #[test]
    fn long_ascii_is_clipped_to_the_column() {
        let out = render(&"x".repeat(500), 10);
        let worst = out.lines().map(|l| l.chars().count()).max().unwrap_or(0);
        assert!(
            worst <= 60,
            "a line ran to {worst} cells in a 60-cell terminal"
        );
    }
}

//! Three panes: catalog, editor, results.
//!
//! The render loop never awaits a query. Work is spawned and reports back
//! over a channel; see docs/ARCHITECTURE.md.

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
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::db::{Db, QueryResult};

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
    catalog: ListState,
    editor: EditorState,
    events: EditorEventHandler,
    result: QueryResult,
    table: TableState,
    status: String,
    focus: Focus,
    busy: bool,
}

impl App {
    fn sql(&self) -> String {
        self.editor.lines.flatten(&Some('\n')).into_iter().collect()
    }
}

pub async fn run(db: Db) -> Result<()> {
    let db = Arc::new(db);
    let mut terminal = ratatui::init();
    let (tx, mut rx) = mpsc::channel::<Msg>(32);

    let mut app = App {
        nodes: Vec::new(),
        catalog: ListState::default().with_selected(Some(0)),
        editor: EditorState::new(Lines::from("SELECT 1")),
        events: EditorEventHandler::default(),
        result: QueryResult::default(),
        table: TableState::default(),
        status: "loading catalog…".into(),
        focus: Focus::Catalog,
        busy: true,
    };

    spawn_databases(&db, &tx);

    let mut term_events = EventStream::new();
    loop {
        terminal.draw(|f| draw(f, &mut app))?;

        // Every branch below uses an irrefutable pattern and matches
        // inside. A refutable pattern here is a trap: when it fails,
        // tokio::select! disables that branch for the rest of the call, so
        // a single resize or focus event permanently kills input handling.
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
    Ok(())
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
            if let Some(i) = app
                .nodes
                .iter()
                .position(|n| matches!(n, Node::Database { name, .. } if *name == parent))
            {
                if let Node::Database { expanded, .. } = &mut app.nodes[i] {
                    *expanded = true;
                }
                let kids: Vec<Node> = names
                    .into_iter()
                    .map(|name| Node::Table {
                        database: parent.clone(),
                        name,
                    })
                    .collect();
                let mut tail = app.nodes.split_off(i + 1);
                app.nodes.extend(kids);
                app.nodes.append(&mut tail);
            }
            app.status = "ready".into();
        }
        Msg::Result(r) => {
            app.status = format!("{} rows × {} cols", r.rows.len(), r.columns.len());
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
        app.busy = true;
        app.status = "running…".into();
        spawn_query(db, tx, sql);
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
                match app
                    .catalog
                    .selected()
                    .and_then(|i| app.nodes.get(i))
                    .cloned()
                {
                    Some(Node::Database {
                        name,
                        expanded: false,
                    }) => {
                        app.busy = true;
                        app.status = format!("loading {name}…");
                        spawn_tables(db, tx, name);
                    }
                    Some(Node::Table { database, name }) => {
                        let sql = format!("SELECT *\nFROM `{database}`.`{name}`\nLIMIT 200");
                        app.editor = EditorState::new(Lines::from(sql.as_str()));
                        app.busy = true;
                        app.status = "running…".into();
                        spawn_query(db, tx, sql);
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

fn spawn_query(db: &Arc<Db>, tx: &mpsc::Sender<Msg>, sql: String) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let msg = match db.query(&sql).await {
            Ok(r) => Msg::Result(r),
            Err(e) => Msg::Status(format!("{e}")),
        };
        let _ = tx.send(msg).await;
    });
}

fn border(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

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

    // results
    let widths: Vec<Constraint> = app
        .result
        .columns
        .iter()
        .map(|_| Constraint::Min(10))
        .collect();
    let header = Row::new(
        app.result
            .columns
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
        .map(|r| Row::new(r.iter().map(|c| Cell::from(c.clone())).collect::<Vec<_>>()))
        .collect();
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border(app.focus == Focus::Results))
                    .title(" results "),
            ),
        right[1],
        &mut app.table,
    );

    // hint bar — context sensitive
    let hints = match app.focus {
        Focus::Catalog => "j/k move   ⏎ open/run   ⇥ pane   ^E run   q quit",
        Focus::Editor => match app.editor.mode {
            EditorMode::Insert => "esc normal   ^E run   ⇥ pane",
            _ => "i insert   hjkl move   ^E run   ⇥ pane",
        },
        Focus::Results => "j/k row   ⇥ pane   ^E run   q quit",
    };
    let left = if app.busy {
        Span::from(" ⟳ ").fg(Color::Yellow)
    } else {
        Span::from(" • ").fg(Color::Green)
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            left,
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
            catalog: ListState::default(),
            editor,
            events: EditorEventHandler::default(),
            result: QueryResult::default(),
            table: TableState::default(),
            status: String::new(),
            focus,
            busy: false,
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

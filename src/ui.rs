//! Two-pane TUI: catalog tree on the left, result grid on the right.
//!
//! The render loop never awaits a query. Queries run as spawned tasks and
//! report back over a channel; see docs/ARCHITECTURE.md.

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout},
    style::{Modifier, Style, Stylize},
    text::Line,
    widgets::{Block, Borders, Cell, List, ListItem, ListState, Paragraph, Row, Table},
};
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::db::{Db, QueryResult};

#[derive(Clone)]
enum Node {
    Database { name: String, expanded: bool },
    Table { database: String, name: String },
}

enum Msg {
    Tables(String, Vec<String>),
    Result(QueryResult),
    Status(String),
}

struct App {
    nodes: Vec<Node>,
    list: ListState,
    result: QueryResult,
    status: String,
    busy: bool,
}

impl App {
    fn selected(&self) -> Option<&Node> {
        self.nodes.get(self.list.selected()?)
    }
}

pub async fn run(db: Db) -> Result<()> {
    let db = Arc::new(db);
    let mut terminal = ratatui::init();

    let (tx, mut rx) = mpsc::channel::<Msg>(32);
    let mut app = App {
        nodes: Vec::new(),
        list: ListState::default().with_selected(Some(0)),
        result: QueryResult::default(),
        status: "loading catalog…".into(),
        busy: true,
    };

    // initial catalog load, off the render loop
    {
        let db = db.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let msg = match db.databases().await {
                Ok(dbs) => Msg::Tables(String::new(), dbs),
                Err(e) => Msg::Status(format!("catalog failed: {e}")),
            };
            let _ = tx.send(msg).await;
        });
    }

    let mut events = EventStream::new();
    loop {
        terminal.draw(|f| draw(f, &mut app))?;

        tokio::select! {
            Some(msg) = rx.recv() => match msg {
                Msg::Tables(parent, names) if parent.is_empty() => {
                    app.nodes = names.into_iter()
                        .map(|name| Node::Database { name, expanded: false })
                        .collect();
                    app.busy = false;
                    app.status = format!("{} databases", app.nodes.len());
                }
                Msg::Tables(parent, names) => {
                    if let Some(i) = app.nodes.iter().position(|n| matches!(
                        n, Node::Database { name, .. } if *name == parent))
                    {
                        if let Node::Database { expanded, .. } = &mut app.nodes[i] {
                            *expanded = true;
                        }
                        let kids = names.into_iter().map(|name| Node::Table {
                            database: parent.clone(), name,
                        });
                        let mut tail = app.nodes.split_off(i + 1);
                        app.nodes.extend(kids);
                        app.nodes.append(&mut tail);
                    }
                    app.busy = false;
                    app.status = "ready".into();
                }
                Msg::Result(r) => {
                    app.status = format!("{} rows × {} cols", r.rows.len(), r.columns.len());
                    app.result = r;
                    app.busy = false;
                }
                Msg::Status(s) => { app.status = s; app.busy = false; }
            },
            Some(Ok(ev)) = events.next() => {
                if let Event::Key(k) = ev {
                    if k.kind != KeyEventKind::Press { continue; }
                    match (k.code, k.modifiers) {
                        (KeyCode::Char('q'), _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => break,
                        (KeyCode::Char('j'), _) | (KeyCode::Down, _) => app.list.select_next(),
                        (KeyCode::Char('k'), _) | (KeyCode::Up, _) => app.list.select_previous(),
                        (KeyCode::Char('g'), _) => app.list.select_first(),
                        (KeyCode::Char('G'), _) => app.list.select_last(),
                        (KeyCode::Enter, _) | (KeyCode::Char('o'), _) => {
                            match app.selected().cloned() {
                                Some(Node::Database { name, expanded: false }) => {
                                    app.busy = true;
                                    app.status = format!("loading {name}…");
                                    let (db, tx) = (db.clone(), tx.clone());
                                    tokio::spawn(async move {
                                        let msg = match db.tables(&name).await {
                                            Ok(t) => Msg::Tables(name, t),
                                            Err(e) => Msg::Status(format!("{e}")),
                                        };
                                        let _ = tx.send(msg).await;
                                    });
                                }
                                Some(Node::Table { database, name }) => {
                                    app.busy = true;
                                    let sql = format!("SELECT * FROM `{database}`.`{name}` LIMIT 200");
                                    app.status = sql.clone();
                                    let (db, tx) = (db.clone(), tx.clone());
                                    tokio::spawn(async move {
                                        let msg = match db.query(&sql).await {
                                            Ok(r) => Msg::Result(r),
                                            Err(e) => Msg::Status(format!("{e}")),
                                        };
                                        let _ = tx.send(msg).await;
                                    });
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            },
            else => break,
        }
    }

    ratatui::restore();
    Ok(())
}

fn draw(f: &mut Frame, app: &mut App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(34), Constraint::Min(20)])
        .split(f.area());
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(3)])
        .split(cols[1]);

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
            .block(Block::default().borders(Borders::ALL).title(" catalog "))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        cols[0],
        &mut app.list,
    );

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
            .map(|(n, t)| Cell::from(Line::from(vec![n.clone().bold(), format!(" {t}").dim()])))
            .collect::<Vec<_>>(),
    );
    let rows: Vec<Row> = app
        .result
        .rows
        .iter()
        .map(|r| Row::new(r.iter().map(|c| Cell::from(c.clone())).collect::<Vec<_>>()))
        .collect();

    f.render_widget(
        Table::new(rows, widths)
            .header(header)
            .block(Block::default().borders(Borders::ALL).title(" results ")),
        right[0],
    );

    let hint = if app.busy {
        "working…"
    } else {
        "j/k move  ⏎ open  q quit"
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            format!(" {} ", app.status).into(),
            format!("  [{hint}]").dim(),
        ]))
        .block(Block::default().borders(Borders::ALL)),
        right[1],
    );
}

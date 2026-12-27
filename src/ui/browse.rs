//! PostgreSQL table pages. The grid and its applied conditions travel together.
mod draw;

use super::{App, Content, Focus, Msg, Preview, TabAction, query, tabs};
use crate::db::{Db, Equality, NextPage, PageRequest, PageResult, PgPage, SortKey};
use crossterm::event::KeyCode;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::mpsc;

type Column = (String, String);

#[derive(Clone, Default)]
struct Conditions {
    filter: Option<Column>,
    value: String,
    order: [(Option<Column>, bool); 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Filter,
    Value,
    Order,
    Direction,
    Then,
    ThenDirection,
}

const FIELDS: [Field; 6] = [
    Field::Filter,
    Field::Value,
    Field::Order,
    Field::Direction,
    Field::Then,
    Field::ThenDirection,
];

struct Draft {
    fields: Conditions,
    at: Field,
}

#[derive(Clone)]
struct Page {
    fields: Conditions,
    offset: usize,
    request: Arc<PgPage>,
}

struct Pending {
    id: String,
    page: Page,
    // Restore the same editor field on a server-side rejection.
    cursor: Option<Field>,
}

pub(super) struct Browse {
    table: Preview,
    applied: Page,
    next: NextPage,
    draft: Option<Draft>,
    pending: Option<Pending>,
}

impl App {
    pub(super) fn editing_browse(&self) -> bool {
        matches!(&self.content, Content::Browse(p) if p.draft.is_some())
    }
}

impl Page {
    fn build(db: &Db, table: &Preview, fields: Conditions, offset: usize) -> Result<Self, String> {
        let request = db
            .prepare_page(PageRequest {
                database: &table.database,
                schema: &table.qualifier,
                table: &table.name,
                filter: fields.filter.as_ref().map(|(column, kind)| Equality {
                    column,
                    kind,
                    value: &fields.value,
                }),
                order: fields.order.each_ref().map(|(key, descending)| {
                    key.as_ref().map(|(column, _)| SortKey {
                        column,
                        descending: *descending,
                    })
                }),
                offset,
            })
            .map_err(|e| super::reason(&e))?;
        Ok(Self {
            fields,
            offset,
            request: Arc::new(request),
        })
    }
}

fn submit(app: &mut App, tx: &mpsc::Sender<Msg>, page: Page) {
    let request = query::Request::Browse(page.request.clone());
    if let Some(id) = query::start(app, tx, request)
        && let Content::Browse(browse) = &mut app.content
    {
        browse.pending = Some(Pending {
            id,
            page,
            cursor: browse.draft.take().map(|draft| draft.at),
        });
    }
}

/// A tab number can be reused. Only the original tab can hold the matching
/// settings, even if it is parked while the result is in flight.
pub(super) fn replied(
    app: &mut App,
    conn: &str,
    tab: tabs::TabId,
    id: &str,
    result: Result<PageResult, String>,
) {
    let Some(tabs) = app.tabs.get_mut(conn) else {
        return;
    };
    let slot = if conn == app.active && tabs.current_id() == tab {
        &mut app.content
    } else if let Some(content) = tabs.parked_content_mut(tab) {
        content
    } else {
        app.status = "a Browse result was dropped: its tab was closed".into();
        return;
    };
    let Content::Browse(browse) = slot else {
        return;
    };
    let Some(pending) = browse.pending.take_if(|p| p.id == id) else {
        return;
    };
    match result {
        Ok(page) => {
            browse.applied = pending.page;
            browse.next = page.next;
            app.result_arrived(conn, tab, page.data);
        }
        Err(why) => {
            if let Some(at) = pending.cursor {
                browse.draft = Some(Draft {
                    fields: pending.page.fields,
                    at,
                });
            }
            app.status = why;
        }
    }
}

impl Browse {
    pub(super) fn paste(&mut self, text: &str) {
        if let Some(draft) = &mut self.draft
            && draft.at == Field::Value
        {
            draft.fields.value.push_str(&super::paste::one_line(text));
        }
    }
}

pub(super) fn open(
    app: &mut App,
    reg: &Mutex<crate::conn::Registry>,
    tx: &mpsc::Sender<Msg>,
    table: Preview,
) {
    let Some((conn, db)) =
        super::catalog_load::table_connection(app, &table.connection, &table.database)
    else {
        return;
    };
    let page = match Page::build(&db, &table, Conditions::default(), 0) {
        Ok(p) => p,
        Err(why) => {
            app.status = why;
            return;
        }
    };
    if app.running.is_some() {
        app.status = "wait for the current query or press Esc to cancel".into();
        return;
    }
    if app.tabs.get(&conn).is_some_and(|t| t.count() == tabs::MAX) {
        app.status = format!("{} tabs is the limit", tabs::MAX);
        return;
    }
    if !super::profiles::activate_open(app, reg, conn, &db) {
        return;
    }
    app.tab(TabAction::New);
    app.focus = Focus::Results;
    app.menu = None;
    app.result_from.clone_from(&app.active);
    app.content = Content::Browse(Box::new(Browse {
        table,
        applied: page.clone(),
        next: NextPage::Unknown,
        draft: None,
        pending: None,
    }));
    submit(app, tx, page);
}

fn cycle(column: &mut Option<Column>, columns: &[Column], right: bool) {
    let n = columns.len() + 1;
    let i = columns
        .iter()
        .position(|c| Some(c) == column.as_ref())
        .unwrap_or(n - 1);
    *column = columns
        .get((i + if right { 1 } else { n - 1 }) % n)
        .cloned();
}

impl Draft {
    fn step(&mut self, forward: bool) {
        let i = FIELDS
            .iter()
            .position(|&field| field == self.at)
            .unwrap_or_default();
        let n = FIELDS.len();
        self.at = FIELDS[(i + if forward { 1 } else { n - 1 }) % n];
    }

    fn edit(&mut self, code: KeyCode, ctrl: bool, columns: &[Column]) {
        match code {
            KeyCode::Down | KeyCode::Tab => self.step(true),
            KeyCode::Up | KeyCode::BackTab => self.step(false),
            KeyCode::Right | KeyCode::Left => {
                let right = code == KeyCode::Right;
                let [first, second] = &mut self.fields.order;
                match self.at {
                    Field::Filter => cycle(&mut self.fields.filter, columns, right),
                    Field::Value => {}
                    Field::Order => cycle(&mut first.0, columns, right),
                    Field::Direction => first.1 = !first.1,
                    Field::Then => cycle(&mut second.0, columns, right),
                    Field::ThenDirection => second.1 = !second.1,
                }
            }
            KeyCode::Char('u') if ctrl && self.at == Field::Value => self.fields.value.clear(),
            KeyCode::Backspace if self.at == Field::Value => {
                self.fields.value.pop();
            }
            KeyCode::Char(c) if self.at == Field::Value && !ctrl => self.fields.value.push(c),
            _ => {}
        }
    }
}

pub(super) fn key(app: &mut App, tx: &mpsc::Sender<Msg>, code: KeyCode, ctrl: bool) {
    let Content::Browse(page) = &mut app.content else {
        return;
    };
    if app.running.is_some() {
        if code == KeyCode::Esc {
            page.draft = None;
            super::keys::cancel_running(app);
        }
        return;
    }
    let (mut fields, offset) = if let Some(d) = &mut page.draft {
        match code {
            KeyCode::Esc => {
                page.draft = None;
                app.status.clear();
                return;
            }
            KeyCode::Enter => {}
            _ => {
                d.edit(code, ctrl, &app.result.columns);
                return;
            }
        }
        (d.fields.clone(), 0)
    } else {
        let mut offset = page.applied.offset;
        match code {
            KeyCode::Char('f') => {
                page.draft = Some(Draft {
                    fields: page.applied.fields.clone(),
                    at: if page.applied.fields.filter.is_some() {
                        Field::Value
                    } else {
                        Field::Filter
                    },
                });
                app.status.clear();
                return;
            }
            KeyCode::Char('[' | ']') if page.applied.fields.order[0].0.is_none() => {
                app.status = "choose a server order with f first".into();
                return;
            }
            KeyCode::Char('[') if offset > 0 => offset -= PgPage::SIZE,
            KeyCode::Char(']') if page.next == NextPage::More => {
                offset = offset.saturating_add(PgPage::SIZE);
            }
            KeyCode::Char('r') => {}
            _ => return,
        }
        (page.applied.fields.clone(), offset)
    };
    if fields.filter.is_none() {
        fields.value.clear();
    }
    let Some(db) = app.dbs.get(&app.active) else {
        app.status = "not connected".into();
        return;
    };
    match Page::build(db, &page.table, fields, offset) {
        Ok(page) => submit(app, tx, page),
        Err(why) => app.status = why,
    }
}

//! PostgreSQL table pages. The grid and its applied conditions travel together.
use super::{App, Focus, Msg, Preview, TabAction, draw::display, query, tabs, which_connection};
use crate::db::{Db, Equality, NextPage, PageRequest, PageResult, PgPage, QueryResult, SortKey};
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

struct Draft {
    fields: Conditions,
    at: usize,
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
    cursor: Option<usize>,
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
        self.browse.as_ref().is_some_and(|p| p.draft.is_some())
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
        && let Some(browse) = &mut app.browse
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
        &mut app.browse
    } else if let Some(grid) = tabs.parked_grid_mut(tab) {
        &mut grid.browse
    } else {
        app.status = "a Browse result was dropped: its tab was closed".into();
        return;
    };
    let Some(browse) = slot else { return };
    let Some(pending) = browse.pending.take_if(|p| p.id == id) else {
        return;
    };
    match result {
        Ok(page) => {
            browse.applied = pending.page;
            browse.next = page.next;
            let browse = slot.take();
            app.result_arrived(conn, tab, page.data, browse);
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
            && draft.at == 1
        {
            draft.fields.value.push_str(&super::paste::one_line(text));
        }
    }

    pub(super) fn summary(&self, result: &QueryResult, row: usize, col: usize) -> String {
        let table = &self.table;
        let next = match self.next {
            NextPage::Unknown => "unknown",
            NextPage::More => "yes",
            NextPage::End => "no",
        };
        let heading = format!(
            "{} / {} · read-only · page {} · next {next}",
            display(&table.connection),
            display(&table.database),
            self.applied.offset / PgPage::SIZE + 1
        );
        if let Some(d) = &self.draft {
            let field = |i, text: String| {
                if i == d.at {
                    format!("▶ {text} ◀")
                } else {
                    text
                }
            };
            let column = |c: &Option<Column>| {
                c.as_ref().map_or_else(
                    || "—".into(),
                    |(n, t)| format!("{} {}", display(n), display(t)),
                )
            };
            let sort = |i: usize| {
                let (c, desc) = &d.fields.order[i];
                format!(
                    "{} {}",
                    field(2 + i * 2, column(c)),
                    field(3 + i * 2, if *desc { "DESC".into() } else { "ASC".into() })
                )
            };
            return format!(
                "{heading}\nFilter  {} = {}\nOrder   {}\nThen    {}\nTab move · ←/→ choose · Ctrl+U clear value · Enter apply · Esc back",
                field(0, column(&d.fields.filter)),
                field(1, format!("{:?}", d.fields.value)),
                sort(0),
                sort(1)
            );
        }
        let binds = display(self.applied.request.bindings());
        let hint = if self.applied.fields.order[0].0.is_none() {
            "Unordered · f to choose server order before paging"
        } else {
            "Ties or live changes can shift rows · deep OFFSET costs more"
        };
        let detail =
            result
                .rows
                .get(row)
                .and_then(|r| r.get(col))
                .map_or_else(String::new, |value| {
                    let cell = (row, col);
                    if result.is_null(row, col) {
                        "SQL NULL".into()
                    } else if result.unreadable.contains(&cell) {
                        "unreadable".into()
                    } else if result.not_text.contains(&cell) {
                        "invalid UTF-8".into()
                    } else if result.truncated_cells.contains(&cell) {
                        "truncated".into()
                    } else {
                        format!("{value:?}")
                    }
                });
        format!(
            "{heading}\n{}\n{binds}\n{hint}\n{detail}",
            display(self.applied.request.sql())
        )
    }
}

pub(super) fn open(
    app: &mut App,
    reg: &Arc<Mutex<crate::conn::Registry>>,
    tx: &mpsc::Sender<Msg>,
    table: Preview,
) {
    let conn = which_connection(app, &table.connection, &table.database);
    let Some(db) = app.dbs.get(&conn).cloned() else {
        app.status = super::not_open(&table.connection, &conn, &table.database);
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
    app.swap_buffer(&conn);
    app.active.clone_from(&conn);
    // Keep this open database off the idle list and supersede pending switches.
    super::request_switch(app, reg, tx, conn);
    app.access = db.access();
    app.tab(TabAction::New);
    app.focus = Focus::Results;
    app.menu = None;
    app.result_from.clone_from(&app.active);
    app.browse = Some(Box::new(Browse {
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

pub(super) fn key(app: &mut App, tx: &mpsc::Sender<Msg>, code: KeyCode, ctrl: bool) {
    let Some(page) = &mut app.browse else { return };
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
            KeyCode::Down | KeyCode::Tab => d.at = (d.at + 1) % 6,
            KeyCode::Up | KeyCode::BackTab => d.at = (d.at + 5) % 6,
            KeyCode::Right | KeyCode::Left => {
                let right = code == KeyCode::Right;
                match d.at {
                    0 => cycle(&mut d.fields.filter, &app.result.columns, right),
                    2 | 4 => cycle(
                        &mut d.fields.order[d.at / 2 - 1].0,
                        &app.result.columns,
                        right,
                    ),
                    3 | 5 => {
                        let desc = &mut d.fields.order[d.at / 2 - 1].1;
                        *desc = !*desc;
                    }
                    _ => {}
                }
            }
            KeyCode::Char('u') if ctrl && d.at == 1 => d.fields.value.clear(),
            KeyCode::Backspace if d.at == 1 => {
                d.fields.value.pop();
            }
            KeyCode::Char(c) if d.at == 1 && !ctrl => d.fields.value.push(c),
            _ => {}
        }
        if code != KeyCode::Enter {
            return;
        }
        (d.fields.clone(), 0)
    } else {
        let mut offset = page.applied.offset;
        match code {
            KeyCode::Char('f') => {
                page.draft = Some(Draft {
                    fields: page.applied.fields.clone(),
                    at: usize::from(page.applied.fields.filter.is_some()),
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

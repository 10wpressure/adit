//! Optional mouse input. Opening a tree row still goes through the keyboard's path.

use super::{App, Focus, Msg, TabAction, keys, workspace::RowId};
use crate::conn::Registry;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Margin, Position, Rect};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc};

#[derive(Default)]
pub(super) struct State {
    pub enabled: bool,
    pub catalog: Rect,
    pub editor: Rect,
    pub results: Rect,
    pub tabs: Vec<(Rect, TabAction)>,
    pub last_click: Option<(Instant, RowId)>,
}

fn click_catalog(app: &mut App, at: Position, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    let inner = app.mouse.catalog.inner(Margin::new(1, 1));
    let previous = app.mouse.last_click.take();
    if !inner.contains(at) {
        return;
    }
    let row = app.workspace.state.offset() + usize::from(at.y - inner.y);
    let Some(id) = app.workspace.rows().get(row).map(|r| r.id.clone()) else {
        return;
    };
    app.workspace.state.select(Some(row));
    let now = Instant::now();
    let double_click = previous.is_some_and(|(then, old)| {
        old == id && now.duration_since(then) <= Duration::from_millis(400)
    });
    if double_click || (at.x == inner.x && matches!(id, RowId::Group(_))) {
        keys::open_row(app, reg, tx);
    } else {
        app.mouse.last_click = Some((now, id));
    }
}

pub(super) fn handle(
    app: &mut App,
    event: MouseEvent,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
) {
    if !app.mouse.enabled
        || event.modifiers.contains(KeyModifiers::SHIFT)
        || app.confirm.is_some()
        || app.form.is_some()
        || app.editing_browse()
        || app.picker.is_some()
    {
        return;
    }
    let at = Position::new(event.column, event.row);
    let focus = if app.mouse.catalog.contains(at) {
        Focus::Catalog
    } else if app.mouse.editor.contains(at) {
        Focus::Editor
    } else if app.mouse.results.contains(at) {
        Focus::Results
    } else {
        return;
    };
    match event.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            app.focus = focus;
            app.leader = false;
            app.menu = None;
            app.skip_char = false;
            if focus == Focus::Editor {
                if let Some(&(_, action)) =
                    app.mouse.tabs.iter().find(|(area, _)| area.contains(at))
                {
                    match action {
                        TabAction::Close => app.ask_close_tab(),
                        _ => app.tab(action),
                    }
                }
            } else if focus == Focus::Catalog {
                click_catalog(app, at, reg, tx);
            }
            if focus != Focus::Catalog {
                app.mouse.last_click = None;
            }
        }
        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
            app.mouse.last_click = None;
            app.leader = false;
            app.menu = None;
            app.skip_char = false;
            let down = event.kind == MouseEventKind::ScrollDown;
            match focus {
                Focus::Results => {
                    app.focus = focus;
                    app.row_offset = if down {
                        app.row_offset.saturating_add(3)
                    } else {
                        app.row_offset.saturating_sub(3)
                    }
                    .min(app.result.rows.len().saturating_sub(app.visible_rows));
                    app.select_row(if down {
                        app.row.saturating_add(3)
                    } else {
                        app.row.saturating_sub(3)
                    });
                }
                Focus::Catalog => {
                    app.focus = focus;
                    let offset = app.workspace.state.offset();
                    *app.workspace.state.offset_mut() =
                        if down {
                            offset.saturating_add(3)
                        } else {
                            offset.saturating_sub(3)
                        }
                        .min(app.workspace.len().saturating_sub(
                            usize::from(app.mouse.catalog.height.saturating_sub(2)),
                        ));
                    let row = app.workspace.selected();
                    let row = if down {
                        row.saturating_add(3)
                    } else {
                        row.saturating_sub(3)
                    };
                    app.workspace
                        .state
                        .select(Some(row.min(app.workspace.len().saturating_sub(1))));
                }
                Focus::Editor => {}
            }
        }
        _ => {}
    }
}

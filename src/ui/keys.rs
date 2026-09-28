//! Key handling. The picker, when open, takes every key before the panes do.

use super::{
    App, Msg, answer, copy_to_clipboard, request_access, request_switch, selected_cell,
    selected_row, spawn_databases, spawn_tables, start_query,
};
use crate::conn::Registry;
use crate::db::Access;
use crate::ui::catalog::Node;
use crate::ui::picker::Picker;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use edtui::{EditorMode, EditorState, Lines};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

#[derive(Clone, Copy, PartialEq)]
pub enum Focus {
    Catalog,
    Editor,
    Results,
}

pub fn next_focus(f: Focus) -> Focus {
    match f {
        Focus::Catalog => Focus::Editor,
        Focus::Editor => Focus::Results,
        Focus::Results => Focus::Catalog,
    }
}

pub fn quits(app: &App, k: &KeyEvent) -> bool {
    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
        return true;
    }
    // An overlay owns `q` while it is up, and so does an open filter — `q`
    // is a letter people search for. Otherwise the only place `q` must not
    // quit is where it is being typed, which is any editor mode except
    // Normal. edtui binds nothing to `q`, so in Normal it is free, and the
    // editor being the one pane you cannot leave with `q` is a surprise.
    let typing = app.focus == Focus::Editor && app.editor.mode != EditorMode::Normal;
    let filtering = app.focus == Focus::Catalog
        && app
            .catalogs
            .get(&app.active)
            .is_some_and(|c| c.filter.is_some());
    app.picker.is_none()
        && app.confirm.is_none()
        && !typing
        && !filtering
        && k.code == KeyCode::Char('q')
}

pub fn handle_key(app: &mut App, k: KeyEvent, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);

    // a pending question owns the keyboard until it is answered
    if app.confirm.is_some() {
        match k.code {
            KeyCode::Char('y' | 'Y') => answer(app, reg, tx, true),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => answer(app, reg, tx, false),
            _ => {}
        }
        return;
    }
    if app.picker.is_some() {
        picker_key(app, k, reg, tx);
        return;
    }

    // ^P and ^B work from anywhere, in any mode, like ^E
    if ctrl && matches!(k.code, KeyCode::Char('p')) {
        app.picker = Some(Picker::open(&app.profiles, &app.active));
        return;
    }
    // ^R swaps the connection for one at the other access level
    if ctrl && matches!(k.code, KeyCode::Char('r')) {
        let other = match app.access {
            Access::ReadOnly => Access::ReadWrite,
            Access::ReadWrite => Access::ReadOnly,
        };
        request_access(app, reg, tx, other);
        return;
    }
    if ctrl && matches!(k.code, KeyCode::Char('b')) {
        match app.previous.clone() {
            Some(name) => request_switch(app, reg, tx, name),
            None => app.status = "no previous connection".into(),
        }
        return;
    }

    // the last message, wherever you are: an error you cannot copy is an
    // error you retype into a bug report by hand
    if ctrl && matches!(k.code, KeyCode::Char('y')) {
        let status = app.status.clone();
        copy_to_clipboard(app, "message", &status);
        return;
    }

    // execute works from anywhere, in any mode
    if ctrl && matches!(k.code, KeyCode::Char('e')) {
        let sql = app.sql();
        if sql.trim().is_empty() {
            app.status = "nothing to run".into();
            return;
        }
        start_query(app, tx, sql);
        return;
    }
    // an open filter takes esc before the query-cancel does, or the only
    // way out of it is to backspace the query away
    if k.code == KeyCode::Esc && app.focus == Focus::Catalog && app.catalog_mut().filter.is_some() {
        let cat = app.catalog_mut();
        cat.filter = None;
        cat.refilter();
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
        Focus::Catalog => catalog_key(app, k, tx),
        Focus::Results => match k.code {
            // y and Y where vim puts them; the editor keeps its own, since
            // edtui owns yank in that pane
            KeyCode::Char('y') => match selected_cell(app).map(str::to_owned) {
                Some(cell) => copy_to_clipboard(app, "cell", &cell),
                None => app.status = "no cell selected".into(),
            },
            KeyCode::Char('Y') => match selected_row(app) {
                Some(row) => copy_to_clipboard(app, "row", &row),
                None => app.status = "no row selected".into(),
            },
            KeyCode::Char('j') | KeyCode::Down => app.select_row(app.row + 1),
            KeyCode::Char('k') | KeyCode::Up => app.select_row(app.row.saturating_sub(1)),
            KeyCode::Char('g') => app.select_row(0),
            KeyCode::Char('G') => app.select_row(usize::MAX),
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

fn picker_key(app: &mut App, k: KeyEvent, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    let Some(p) = app.picker.as_mut() else { return };
    match k.code {
        KeyCode::Char('j') | KeyCode::Down => p.state.select_next(),
        KeyCode::Char('k') | KeyCode::Up => p.state.select_previous(),
        KeyCode::Char('g') => p.state.select_first(),
        KeyCode::Char('G') => p.state.select_last(),
        KeyCode::Esc | KeyCode::Char('q') => app.picker = None,
        KeyCode::Enter => {
            if let Some(name) = p.chosen().map(str::to_owned) {
                request_switch(app, reg, tx, name);
            } else {
                app.picker = None;
            }
        }
        _ => {}
    }
}

fn catalog_key(app: &mut App, k: KeyEvent, tx: &mpsc::Sender<Msg>) {
    // while the filter is open it takes the printable keys; movement and
    // opening still work, because a filter you have to close to use is a
    // filter you stop using
    if app.catalog_mut().filter.is_some() {
        match k.code {
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                let cat = app.catalog_mut();
                if let Some(f) = cat.filter.as_mut() {
                    f.push(c);
                }
                cat.refilter();
                return;
            }
            KeyCode::Backspace => {
                let cat = app.catalog_mut();
                if let Some(f) = cat.filter.as_mut() {
                    f.pop();
                }
                cat.refilter();
                return;
            }
            KeyCode::Esc => {
                let cat = app.catalog_mut();
                cat.filter = None;
                cat.refilter();
                return;
            }
            _ => {}
        }
    }

    match k.code {
        KeyCode::Char('/') => {
            app.catalog_mut().filter = Some(crate::ui::filter::Filter::default());
            app.catalog_mut().state.select(Some(0));
            app.status = "filter: type to narrow, esc to clear".into();
        }
        KeyCode::Char('j') | KeyCode::Down => app.catalog_mut().state.select_next(),
        KeyCode::Char('k') | KeyCode::Up => app.catalog_mut().state.select_previous(),
        KeyCode::Char('g') => app.catalog_mut().state.select_first(),
        KeyCode::Char('G') => app.catalog_mut().state.select_last(),
        // the qualified name, which is what you want in a query elsewhere
        KeyCode::Char('y') => {
            let node = app
                .catalog_mut()
                .selected_node()
                .and_then(|i| app.catalog_mut().nodes.get(i).cloned());
            let name = app.db.clone().and_then(|db| match node {
                Some(Node::Database { name, .. }) => Some(db.quote(&[&name])),
                Some(Node::Table { database, name }) => Some(db.quote(&[&database, &name])),
                None => None,
            });
            match name {
                Some(n) => copy_to_clipboard(app, "name", &n),
                None => app.status = "nothing selected".into(),
            }
        }
        KeyCode::Char('r') => {
            // an explicit refetch, for a catalog that changed under us
            app.catalog_mut().loaded = false;
            app.busy = true;
            app.status = "reloading catalog…".into();
            if let Some(db) = app.db.clone() {
                spawn_databases(&db, tx, app.generation);
            }
        }
        KeyCode::Enter | KeyCode::Char('o') => {
            let Some(idx) = app.catalog_mut().selected_node() else {
                app.status = "nothing matches".into();
                return;
            };
            let node = app.catalog_mut().nodes.get(idx).cloned();
            match node {
                Some(Node::Database {
                    name,
                    expanded: true,
                }) => app.catalog_mut().collapse_at(idx, &name),
                Some(Node::Database {
                    name,
                    expanded: false,
                }) => {
                    // already fetched once: expand without a round trip
                    let cached = app.catalog_mut().tables.get(&name).cloned();
                    if let Some(tables) = cached {
                        app.catalog_mut().expand_at(idx, &name, &tables);
                    } else {
                        app.busy = true;
                        app.status = format!("loading {name}…");
                        if let Some(db) = app.db.clone() {
                            spawn_tables(&db, tx, name, app.generation);
                        }
                    }
                }
                Some(Node::Table { database, name }) => {
                    let Some(db) = app.db.clone() else { return };
                    let quoted = db.quote(&[&database, &name]);
                    let sql = format!("SELECT *\nFROM {quoted}\nLIMIT 200");
                    app.editor = EditorState::new(Lines::from(sql.as_str()));
                    start_query(app, tx, sql);
                }
                None => {}
            }
        }
        _ => {}
    }
}

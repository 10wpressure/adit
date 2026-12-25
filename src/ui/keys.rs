//! Key handling. An overlay, when open, takes every key before the
//! panes do.

use super::{
    App, Msg, accept_completion, after_typing, answer, copy_row, copy_to_clipboard, disconnect,
    export_clipboard, export_file, offer_config, open_menu, request_access, request_switch,
    seed_from_cache, spawn_databases, spawn_schemas, spawn_tables, start_query, step_history,
    which_connection, yank_target,
};
use crate::conn::Registry;
use crate::ui::catalog::Node;
use crate::ui::marks::Mark;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use edtui::{EditorMode, EditorState, Lines};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Catalog,
    Editor,
    Results,
}

/// Where a direction leads, over the real layout: the catalog is the
/// full-height left column, the editor sits top right and the results
/// below it. A direction with no pane there is a no-op, not a wrap —
/// wrapping turns a miss into a surprise jump across the screen.
pub fn toward(from: Focus, dir: crate::ui::leader::Cmd) -> Option<Focus> {
    use crate::ui::leader::Cmd::{PaneDown, PaneLeft, PaneRight, PaneUp};
    Some(match (from, dir) {
        (Focus::Catalog, PaneRight) | (Focus::Results, PaneUp) => Focus::Editor,
        (Focus::Editor | Focus::Results, PaneLeft) => Focus::Catalog,
        (Focus::Editor, PaneDown) => Focus::Results,
        _ => return None,
    })
}

pub fn next_focus(f: Focus) -> Focus {
    match f {
        Focus::Catalog => Focus::Editor,
        Focus::Editor => Focus::Results,
        Focus::Results => Focus::Catalog,
    }
}

/// A key, after the layout has been read off it, and anything the user
/// needs told about one we could not.
pub struct Translated {
    pub key: KeyEvent,
    pub note: Option<String>,
}

/// Is the keyboard writing text right now, or issuing commands?
///
/// The order matters. An overlay owns every key while it is up, including
/// while the editor is still sitting in Insert underneath it — otherwise
/// `н` would fail to answer a confirm. Only then does the focused pane get
/// to claim the keyboard for text.
///
/// Visual counts as commands, as it does in vim: `hjkl` and `y` are still
/// commands there, and `langmap` covers Normal, Visual and
/// operator-pending while skipping Insert.
fn is_text(app: &App) -> bool {
    if app.confirm.is_some() || app.leader {
        return false;
    }
    // the picker's prompt and the form's rows are text fields over the
    // whole application, so they answer before the focused pane does
    if app.picker.is_some() || app.editing_browse() {
        return true;
    }
    if let Some(f) = app.form.as_ref() {
        return f.current().is_text();
    }
    match app.focus {
        Focus::Editor => {
            matches!(app.editor.mode, EditorMode::Insert | EditorMode::Search)
                || editor_waits(app) == Waits::ForChar
        }
        Focus::Catalog => app.workspace.filter.as_ref().is_some_and(|f| f.typing),
        Focus::Results => false,
    }
}

/// Read a keystroke as the key rather than the letter, where the letter is
/// a command. See `ui::langmap` for why this is needed at all.
///
/// Text is left exactly as typed, so a Cyrillic query and a Cyrillic filter
/// still work. A Ctrl chord is never text, so it translates in any mode.
pub fn translate(app: &App, key: KeyEvent) -> Translated {
    let plain = Translated { key, note: None };
    let KeyCode::Char(c) = key.code else {
        return plain;
    };
    if c.is_ascii() {
        return plain;
    }
    if !key.modifiers.contains(KeyModifiers::CONTROL) && is_text(app) {
        return plain;
    }
    match app.langmap.latin(c) {
        Some(latin) => Translated {
            key: KeyEvent {
                code: KeyCode::Char(latin),
                ..key
            },
            note: None,
        },
        // Silence is what made this look like a broken application, so a
        // key from a layout we cannot read says so. Phrased as a question:
        // Option-h on a US Mac also lands here, and that is not a layout.
        None => Translated {
            key,
            note: Some(format!("`{c}` isn't bound here — keyboard layout?")),
        },
    }
}

/// What the editor is in the middle of, between two keys.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Waits {
    Nothing,
    /// `f`, `t`, `F` or `T` (alone or after `d`/`c`): the next key is the
    /// character to find, and so text, whatever it would mean elsewhere
    ForChar,
    /// part of a sequence, `d` or `g` so far: the next key finishes it
    ForKey,
}

/// edtui keeps both kinds of waiting private, with no getter and no way to
/// bind a key of our own. Its handler's `Debug` shows them, and the tests
/// in `tests/editing.rs` fail if that stops being so — including the one
/// where `q` quits, which an unreadable `Debug` would make never quit.
pub(crate) fn editor_waits(app: &App) -> Waits {
    if app.focus != Focus::Editor
        || !matches!(app.editor.mode, EditorMode::Normal | EditorMode::Visual)
    {
        return Waits::Nothing;
    }
    if app.skip_char {
        return Waits::ForChar;
    }
    let shown = format!("{:?}", app.events.key_handler);
    if !shown.ends_with("pending_char: None }") {
        Waits::ForChar
    } else if !shown.starts_with("KeyEventHandler { lookup: [], ") {
        Waits::ForKey
    } else {
        Waits::Nothing
    }
}

/// Space opens the leader, but only where it is not a character being
/// typed: not in insert mode, not into an open filter, and not as the
/// character `f` is waiting for, or the rest of a `d`.
fn space_is_text(app: &App) -> bool {
    (app.focus == Focus::Editor && app.editor.mode != EditorMode::Normal)
        || (app.focus == Focus::Catalog && app.workspace.filter.as_ref().is_some_and(|f| f.typing))
        || editor_waits(app) != Waits::Nothing
}

/// Esc cancels a query, unless the editor needs it to leave a mode or to
/// give up a command it is waiting to finish.
fn esc_is_the_editors(app: &App) -> bool {
    (app.focus == Focus::Editor && app.editor.mode != EditorMode::Normal)
        || editor_waits(app) != Waits::Nothing
}

pub(super) fn cancel_running(app: &mut App) {
    match app.running.take() {
        Some((_, tok)) => {
            tok.cancel();
            app.status = "cancellation requested".into();
        }
        None => app.status = "nothing running".into(),
    }
}

/// A key for the query editor, once nothing above it has taken the key.
fn editor_key(app: &mut App, k: KeyEvent, tx: &mpsc::Sender<Msg>, ctrl: bool) {
    if std::mem::take(&mut app.skip_char) {
        app.status.clear();
        return;
    }
    let backwards = matches!(k.code, KeyCode::Char('F' | 'T'))
        && !ctrl
        && matches!(app.editor.mode, EditorMode::Normal | EditorMode::Visual)
        && editor_waits(app) != Waits::ForChar;
    // still edtui's, so a `d` waiting before it is given up
    app.events.on_key_event(k, &mut app.editor);
    if backwards && editor_waits(app) == Waits::Nothing {
        app.skip_char = true;
        app.status = "F and T (find backwards) are not supported yet".into();
        return;
    }
    after_typing(app, tx);
}

/// `^C`, which quits from anywhere.
fn is_ctrl_c(k: &KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c')
}

pub fn quits(app: &App, k: &KeyEvent) -> bool {
    // `^C` quits from anywhere, at once when nothing would be lost, and
    // otherwise once asked: `handle_key` asks, and `^C` again answers. It
    // is the key people press to get out of anything, a question included,
    // and buffers are never written to disk.
    if is_ctrl_c(k) {
        let asked = app
            .confirm
            .as_ref()
            .is_some_and(|c| matches!(c.action, crate::ui::Pending::Quit));
        return asked || app.unsaved() == 0;
    }
    // An overlay owns `q` while it is up, and so does an open filter — `q`
    // is a letter people search for. Otherwise the only place `q` must not
    // quit is where it is being typed, which is any editor mode except
    // Normal. edtui binds nothing to `q`, so in Normal it is free, and the
    // editor being the one pane you cannot leave with `q` is a surprise.
    // Nor where the editor is waiting for the rest of a command: `fq`
    // finds a `q`, and `dq` is a `d` given up on.
    if k.code != KeyCode::Char('q') {
        return false;
    }
    let typing = app.focus == Focus::Editor && app.editor.mode != EditorMode::Normal;
    let filtering =
        app.focus == Focus::Catalog && app.workspace.filter.as_ref().is_some_and(|f| f.typing);
    app.confirm.is_none()
        && app.picker.is_none()
        && app.form.is_none()
        && !app.editing_browse()
        && !typing
        && !filtering
        && editor_waits(app) == Waits::Nothing
}

fn leader_command(code: KeyCode) -> Option<super::leader::Cmd> {
    match code {
        KeyCode::Char(c) => crate::ui::leader::lookup(c),
        KeyCode::Tab => Some(crate::ui::leader::NEXT_PANE),
        // the arrows mean what hjkl mean; nothing is gained by
        // insisting on the vim spelling for a direction
        KeyCode::Left => crate::ui::leader::lookup('h'),
        KeyCode::Down => crate::ui::leader::lookup('j'),
        KeyCode::Up => crate::ui::leader::lookup('k'),
        KeyCode::Right => crate::ui::leader::lookup('l'),
        _ => None,
    }
}

pub fn handle_key(app: &mut App, k: KeyEvent, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    app.mouse.last_click = None;
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);

    // before anything that owns the keyboard, so a picker, a form or
    // another question cannot swallow it
    if is_ctrl_c(&k) {
        app.ask_quit();
        return;
    }
    // a pending question owns the keyboard until it is answered
    if app.confirm.is_some() {
        match k.code {
            KeyCode::Char('y' | 'Y') => answer(app, reg, tx, true),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => answer(app, reg, tx, false),
            _ => {}
        }
        return;
    }
    // and so does the picker, whose prompt is a text field: `q` is a
    // letter you search for and `␣` is nucleo's "and", so neither can mean
    // what it means elsewhere while this is up
    if app.picker.is_some() {
        picker_key(app, k, tx, ctrl);
        return;
    }
    if app.form.is_some() {
        form_key(app, k, reg, tx, ctrl);
        return;
    }
    if app.editing_browse() {
        super::browse::key(app, tx, k.code, ctrl);
        return;
    }
    // a pending leader owns the next key, and esc takes it back
    if app.leader {
        app.leader = false;
        let cmd = leader_command(k.code);
        if let Some(cmd) = cmd {
            run_leader(app, cmd, reg, tx);
        } else {
            app.status.clear();
        }
        return;
    }

    if app.browse.is_some() && app.focus != Focus::Catalog {
        app.focus = Focus::Results;
        if !ctrl && matches!(k.code, KeyCode::Char('f' | '[' | ']' | 'r')) {
            super::browse::key(app, tx, k.code, ctrl);
            return;
        }
    }
    if app.focus == Focus::Editor && k.code == KeyCode::Enter && k.modifiers == KeyModifiers::ALT {
        super::query::run_at_cursor(app, tx);
        return;
    }

    // Completion owns these keys while SQL is being typed, and takes them
    // before the global chords: in insert mode `^N`/`^P` are the vim
    // spelling of "next/previous completion". Elsewhere `^P` is unbound.
    if app.focus == Focus::Editor
        && app.editor.mode == EditorMode::Insert
        && complete_key(app, k, tx)
    {
        return;
    }

    if ctrl && global_chord(app, k.code, tx) {
        return;
    }
    if k.code == KeyCode::Char(' ') && !ctrl && !space_is_text(app) {
        app.leader = true;
        app.status = crate::ui::leader::menu();
        return;
    }

    // an open filter takes esc before the query-cancel does, or the only
    // way out of it is to backspace the query away
    if k.code == KeyCode::Esc && app.focus == Focus::Catalog && app.workspace.filter.is_some() {
        app.workspace.filter = None;
        app.rebuild_workspace();
        return;
    }

    if k.code == KeyCode::Esc && !esc_is_the_editors(app) {
        cancel_running(app);
        return;
    }

    // an `F` left behind in another pane is not waiting for this key
    if app.focus != Focus::Editor {
        app.skip_char = false;
    }
    match app.focus {
        Focus::Editor => editor_key(app, k, tx, ctrl),
        Focus::Catalog => catalog_key(app, k, reg, tx),
        Focus::Results => match k.code {
            // y and Y where vim puts them; the editor keeps its own, since
            // edtui owns yank in that pane
            KeyCode::Char('y') => match yank_target(app) {
                Some((what, text, cut)) => copy_to_clipboard(app, what, &text, cut),
                None => app.status = "no cell selected".into(),
            },
            KeyCode::Char('Y') => copy_row(app),
            // e for the clipboard, w for a file, as in vim's :w. Both
            // take the whole result, not the rows currently on screen.
            KeyCode::Char('e') => export_clipboard(app),
            KeyCode::Char('w') => export_file(app),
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

/// A paste, which is text and never keys: it goes into whatever is taking
/// text right now, in the order `handle_key` gives the keyboard out, and
/// nowhere else. `translate` is never applied, so a Cyrillic paste stays
/// Cyrillic even where a typed `р` would be the h key.
pub fn handle_paste(app: &mut App, text: &str, tx: &mpsc::Sender<Msg>) {
    use crate::ui::paste;
    // a question is answered with y or n, and a paste must not be either
    if app.confirm.is_some() {
        app.status = "paste ignored: answer the question first".into();
        return;
    }
    if let Some(p) = app.picker.as_mut() {
        p.push_str(&paste::one_line(text));
        app.arm_preview(tx);
        return;
    }
    if let Some(f) = app.form.as_mut() {
        if app.saving {
            return;
        }
        if f.current().is_text() {
            for c in paste::one_line(text).chars() {
                f.push(c);
            }
        } else {
            app.status = "paste ignored: this row is chosen with ← →, not typed".into();
        }
        return;
    }
    if app.editing_browse() {
        if let Some(page) = &mut app.browse {
            page.paste(text);
        }
        return;
    }
    if app.browse.is_some() && app.focus == Focus::Editor {
        return;
    }
    // a pending leader is waiting for a key, and a paste is not one
    app.leader = false;
    match app.focus {
        Focus::Editor => {
            paste::into_editor(&mut app.editor, text);
            // no completion: the menu is for what is being typed, and a
            // newline in the paste must not have accepted it either
            app.menu = None;
            // the user's own text now, so opening a table must not
            // replace it
            app.ours = None;
            app.status.clear();
        }
        Focus::Catalog if app.workspace.filter.as_ref().is_some_and(|f| f.typing) => {
            if let Some(f) = app.workspace.filter.as_mut() {
                f.push_str(&paste::one_line(text));
            }
            app.rebuild_workspace();
        }
        Focus::Catalog | Focus::Results => {
            app.status = "paste ignored: only the editor and a filter take text".into();
        }
    }
}

/// The one chord left, and why it is not on the leader.
///
/// Everything global lives under `␣` now. Running a query cannot,
/// because the leader is normal-mode only — in insert mode space is a
/// character you are typing — and the whole point of `^E` is that it
/// works mid-sentence without leaving insert first. `^C` is the other
/// exception, and it is a terminal convention rather than ours.
fn global_chord(app: &mut App, code: KeyCode, tx: &mpsc::Sender<Msg>) -> bool {
    match code {
        KeyCode::Char('e') => {
            let sql = app.sql();
            if sql.trim().is_empty() {
                app.status = "nothing to run".into();
            } else {
                start_query(app, tx, sql);
            }
            true
        }
        _ => false,
    }
}

/// `⏎` on a table.
///
/// Replaces and runs when the buffer is ours to replace — empty, or still
/// exactly the text adit wrote there. Any edit makes it the user's, and
/// then the name is
/// inserted at the cursor instead and nothing runs, which is harlequin's
/// behaviour and is usually what was wanted anyway: you were reaching for
/// that table's name.
///
/// Rebuilding the editor would discard edtui's undo history along with the
/// text, so a query lost this way was unrecoverable. Inserting goes
/// through `Lines`, which leaves the history intact.
pub fn open_table(app: &mut App, tx: &mpsc::Sender<Msg>, quoted: &str) {
    if app.browse.is_some() {
        app.tab(crate::ui::TabAction::New);
        if app.browse.is_some() {
            return;
        }
    }
    if app.replaceable() {
        let sql = format!("SELECT *\nFROM {quoted}\nLIMIT 200");
        app.editor = EditorState::new(Lines::from(sql.as_str()));
        app.wrote();
        start_query(app, tx, sql);
        return;
    }
    // a Vec inserts whole rows; one char at a time inserts into the row,
    // which is what a cursor position means here
    let mut at = app.editor.cursor;
    for c in quoted.chars() {
        app.editor.lines.insert(at, c);
        at.col += 1;
    }
    app.editor.cursor = at;
    app.status = format!("inserted {quoted} · ^E to run");
}

fn run_leader(
    app: &mut App,
    cmd: crate::ui::leader::Cmd,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
) {
    use crate::ui::leader::Cmd;
    app.status.clear();
    if app.browse.is_some() && matches!(cmd, Cmd::HistoryBack | Cmd::HistoryForward) {
        app.tab(crate::ui::TabAction::New);
        if app.browse.is_some() {
            return;
        }
    }
    match cmd {
        Cmd::PaneLeft | Cmd::PaneDown | Cmd::PaneUp | Cmd::PaneRight => {
            if let Some(to) = toward(app.focus, cmd) {
                app.focus = to;
            }
        }
        Cmd::Profiles => offer_config(app, &crate::config::Config::path()),
        Cmd::SwapAccess => request_access(app, reg, tx, crate::ui::leader::other(app.access)),

        Cmd::CancelQuery => cancel_running(app),
        Cmd::NextPane => app.focus = next_focus(app.focus),
        Cmd::CopyMessage => {
            let status = app.status.clone();
            copy_to_clipboard(app, "message", &status, false);
        }
        Cmd::HistoryBack => step_history(app, true),
        Cmd::HistoryForward => step_history(app, false),
        Cmd::Find => app.open_picker(tx),
        Cmd::NewTab => app.tab(crate::ui::TabAction::New),
        Cmd::CloseTab => app.ask_close_tab(),
        Cmd::WriteQuery => crate::ui::write_query(app),
        Cmd::GoTab(n) => app.tab(crate::ui::TabAction::Go(n)),
        Cmd::Quit => app.quit = true,
    }
}

/// Keys the completion menu claims, in the editor's insert mode only.
///
/// Returns whether the key was taken. Only the keys that *drive* the menu
/// are listed here — everything else falls through to the editor, and
/// `after_typing` reconsiders the menu once the character has landed.
/// That is what makes the list narrow as you type instead of vanishing.
///
/// `⇥` and `⏎` both accept, which is what every editor here does;
/// `^N`/`^P` cycle and also open on demand, for the times the automatic
/// trigger has not fired yet.
fn complete_key(app: &mut App, k: KeyEvent, tx: &mpsc::Sender<Msg>) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let open = app.menu.is_some();
    match k.code {
        KeyCode::Char('n') if ctrl => {
            match app.menu.as_mut() {
                Some(m) => m.next(),
                None => open_menu(app, tx),
            }
            true
        }
        KeyCode::Char('p') if ctrl => {
            match app.menu.as_mut() {
                Some(m) => m.previous(),
                None => open_menu(app, tx),
            }
            true
        }
        KeyCode::Down if open => {
            if let Some(m) = app.menu.as_mut() {
                m.next();
            }
            true
        }
        KeyCode::Up if open => {
            if let Some(m) = app.menu.as_mut() {
                m.previous();
            }
            true
        }
        KeyCode::Tab | KeyCode::Enter if open => {
            accept_completion(app);
            true
        }
        KeyCode::Esc if open => {
            app.menu = None;
            true
        }
        _ => false,
    }
}

fn selected_table(app: &mut App, what: &str) -> Option<super::Preview> {
    let Some((profile, Some(idx))) = cursor(app) else {
        app.status = format!("{what} is for a table; ⏎ opens a connection");
        return None;
    };
    let node = app
        .catalogs
        .get(&profile)
        .and_then(|c| c.nodes.get(idx))
        .cloned();
    let Some(Node::Table {
        database,
        qualifier,
        name,
        ..
    }) = node
    else {
        app.status = format!("{what} is for a table; ⏎ opens a database");
        return None;
    };
    Some(super::Preview {
        connection: profile,
        database,
        qualifier,
        name,
    })
}

/// `s` on a table: its columns, types, nullability and keys.
///
/// It lands in the results pane rather than a pane of its own. The grid
/// already scrolls, already copies with `y`, and already handles a table
/// wider than the terminal — a second renderer for five columns would be
/// one more thing to keep in step for no gain. The query buffer is left
/// alone, so `^E` still re-runs whatever was written there.
fn table_view(app: &mut App, tx: &mpsc::Sender<Msg>, what: crate::ui::Catalogue) {
    let Some(super::Preview {
        connection: profile,
        database,
        qualifier,
        name,
    }) = selected_table(app, what.noun())
    else {
        return;
    };
    if app.browse.is_some() {
        app.status = "open a SQL tab to inspect structure or indexes".into();
        return;
    }
    // that row's connection, not the editor's: reading a table's shape
    // must not move the query buffer to another database. And that row's
    // database's: on Postgres the profile's own connection would describe
    // a table of the same name in the database it is bound to
    let conn = which_connection(app, &profile, &database);
    let Some(db) = app.dbs.get(&conn).cloned() else {
        app.status = crate::ui::not_open(&profile, &conn, &database);
        return;
    };
    app.busy = true;
    app.status = format!("{} of {qualifier}.{name}", what.noun());
    let origin = app.origin(&conn);
    crate::ui::spawn_catalog_view(&db, tx, qualifier, name, origin, what);
}

/// `e` on a connection row: open the form on that profile.
fn edit_profile(app: &mut App) {
    let Some((profile, _)) = cursor(app) else {
        app.status = "nothing selected".into();
        return;
    };
    // the base profile, not a secondary database's connection key: there
    // is no config entry for `pg-dev/analytics`
    let (profile, _) = crate::conn::split_conn(&profile);
    // read it out of the file rather than out of the registry: the file
    // is what is about to be rewritten, so it is what should be shown
    let path = crate::config::Config::path();
    match crate::config_edit::draft_from(&path, profile) {
        Ok(draft) => app.form = Some(crate::ui::form::Form::editing(profile, draft)),
        Err(e) => app.status = crate::ui::whole(&e),
    }
}

/// `E` on a connection row: remove it from the config, having asked.
fn delete_profile(app: &mut App) {
    let Some((profile, _)) = cursor(app) else {
        app.status = "nothing selected".into();
        return;
    };
    let (profile, _) = crate::conn::split_conn(&profile);
    app.confirm = Some(crate::ui::Confirm {
        question: format!("delete the profile {profile} from the config?  y / n"),
        action: crate::ui::Pending::DeleteProfile(profile.to_owned()),
    });
}

fn cursor(app: &App) -> Option<(String, Option<usize>)> {
    let row = app.workspace.row()?;
    Some(match row.kind {
        // a heading is not a connection; acting on one is acting on nothing
        crate::ui::workspace::RowKind::Group(_) => return None,
        crate::ui::workspace::RowKind::Connection => (row.profile.clone(), None),
        crate::ui::workspace::RowKind::Node(i) => (row.profile.clone(), Some(i)),
    })
}

/// Hide or favourite the row under the cursor, and say what happened.
fn mark_row(app: &mut App, mark: Mark) {
    let Some((profile, Some(i))) = cursor(app) else {
        app.status = "a connection cannot be hidden or favourited; its databases can".into();
        return;
    };
    let Some(node) = app.catalog_of(&profile).nodes.get(i).cloned() else {
        return;
    };
    let key = node.key();
    let what = key.join(".");
    app.status = match (app.marks.toggle(mark, &profile, &key), mark) {
        (Ok(true), Mark::Hidden) if app.workspace.show_hidden => {
            format!("hid {what} · it stays dimmed while H shows hidden rows")
        }
        (Ok(true), Mark::Hidden) => format!("hid {what} · H shows hidden rows"),
        (Ok(false), Mark::Hidden) => format!("{what} is back"),
        (Ok(true), Mark::Favourite) => format!("★ {what}"),
        (Ok(false), Mark::Favourite) => format!("{what} is no longer a favourite"),
        (Err(why), _) => why,
    };
    app.rebuild_workspace();
}

fn catalog_key(app: &mut App, k: KeyEvent, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    app.rebuild_workspace();

    // while the filter is open it takes the printable keys; movement and
    // opening still work, because a filter you have to close to use is a
    // filter you stop using
    if app.workspace.filter.as_ref().is_some_and(|f| f.typing) {
        match k.code {
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(f) = app.workspace.filter.as_mut() {
                    f.push(c);
                }
                app.rebuild_workspace();
                return;
            }
            KeyCode::Backspace => {
                if let Some(f) = app.workspace.filter.as_mut() {
                    f.pop();
                }
                app.rebuild_workspace();
                return;
            }
            KeyCode::Esc => {
                app.workspace.filter = None;
                app.rebuild_workspace();
                return;
            }
            _ => {}
        }
    }

    match k.code {
        KeyCode::Char('/') => {
            // `/` on a held filter carries on with the query already there,
            // rather than making you retype what the title is still showing
            if let Some(f) = app.workspace.filter.as_mut() {
                f.resume();
            } else {
                app.workspace.filter = Some(crate::ui::filter::Filter::default());
                app.workspace.state.select(Some(0));
            }
            app.status = "filter: type to narrow, ⏎ to open, esc to clear".into();
        }
        KeyCode::Char('j') | KeyCode::Down => app.workspace.state.select_next(),
        KeyCode::Char('k') | KeyCode::Up => app.workspace.state.select_previous(),
        KeyCode::Char('g') => app.workspace.state.select_first(),
        KeyCode::Char('G') => app.workspace.state.select_last(),
        // the qualified name, which is what you want in a query elsewhere.
        // Quoted by *that row's* engine, since backticks and double
        // quotes are not interchangeable.
        // on a row that would not open, the reason rather than the name:
        // a reason drawn on one line is cut short, and it is the thing a
        // bug report needs whole
        KeyCode::Char('y') if failed_here(app).is_some() => {
            if let Some(why) = failed_here(app) {
                copy_to_clipboard(app, "error", &why, false);
            }
        }
        KeyCode::Char('y') => {
            let name = cursor(app).and_then(|(profile, idx)| {
                let db = app.dbs.get(&profile)?;
                match idx.and_then(|i| app.catalogs.get(&profile)?.nodes.get(i)) {
                    Some(Node::Database { name, .. } | Node::Schema { name, .. }) => {
                        Some(db.quote(&[name]))
                    }
                    // the qualifier, never the database: on Postgres
                    // "adit_dev"."orders" is a cross-database reference
                    // and the server rejects it
                    Some(Node::Table {
                        qualifier, name, ..
                    }) => Some(db.quote(&[qualifier, name])),
                    None => Some(profile.clone()),
                }
            });
            match name {
                Some(n) => copy_to_clipboard(app, "name", &n, false),
                None => app.status = "nothing selected".into(),
            }
        }
        KeyCode::Char('b') => {
            if let Some(table) = selected_table(app, "Browse") {
                super::browse::open(app, reg, tx, table);
            }
        }
        KeyCode::Char('s') => table_view(app, tx, crate::ui::Catalogue::Columns),
        // `S`, a second view rather than more columns on the first: index
        // rows do not have the shape column rows do, and widening one
        // table to fit both would make neither readable
        KeyCode::Char('S') => table_view(app, tx, crate::ui::Catalogue::Indexes),
        KeyCode::Char('a') => {
            let mut form = crate::ui::form::Form::adding();
            // a profile added inside `-g dev` belongs in dev, or it would
            // vanish from the session the moment it was saved
            if let [only] = app.scope.as_slice() {
                form.draft.group.clone_from(only);
            }
            app.form = Some(form);
        }
        KeyCode::Char('e') => edit_profile(app),
        // capital, and it asks: this is the one key here that deletes
        // something off disk rather than letting go of a socket
        KeyCode::Char('E') => delete_profile(app),
        KeyCode::Char('r') => reload(app, tx),
        // `-` takes a row out of the tree, `m` pins it first in its level,
        // `H` shows what `-` took out so it can be put back. Remembered
        // between sessions; see `ui::marks`.
        KeyCode::Char('-') => mark_row(app, Mark::Hidden),
        KeyCode::Char('m') => mark_row(app, Mark::Favourite),
        KeyCode::Char('H') => {
            app.workspace.show_hidden = !app.workspace.show_hidden;
            app.status = if app.workspace.show_hidden {
                "showing hidden rows · - on one puts it back · H hides them again".into()
            } else {
                "hidden rows are hidden again".into()
            };
            app.rebuild_workspace();
        }
        // `x`, not `d`: in vim `d` is delete, and a key that reads as
        // "destroy this" for something that is only "let go of the
        // socket" is a key people hesitate over.
        KeyCode::Char('x') => match cursor(app) {
            Some((profile, _)) => disconnect(app, reg, tx, profile),
            None => app.status = "nothing selected".into(),
        },
        KeyCode::Enter | KeyCode::Char('o') => open_row(app, reg, tx),
        _ => {}
    }
}

/// Why the row under the cursor would not open, whole, if it would not.
pub(super) fn failed_here(app: &App) -> Option<String> {
    let (profile, idx) = cursor(app)?;
    match idx {
        None if !app.dbs.contains_key(&profile) => app.failed.get(&profile).cloned(),
        None => None,
        Some(i) => {
            let cat = app.catalogs.get(&profile)?;
            crate::ui::draw::failure_of(cat, cat.nodes.get(i)?).map(|f| f.why.clone())
        }
    }
}

/// The form's own keymap.
///
/// `⇥` moves between rows rather than `j`/`k`, because most of the rows
/// are text and those are letters — the same reason the picker uses the
/// arrows. `␣` cycles a row that is a choice rather than a field, which
/// is unambiguous precisely because those rows do not take text.
fn form_key(
    app: &mut App,
    k: KeyEvent,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    ctrl: bool,
) {
    // a save is out: let it land rather than queueing a second one
    if app.saving && !matches!(k.code, KeyCode::Esc) {
        return;
    }
    let text_row = app.form.as_ref().is_some_and(|f| f.current().is_text());
    match k.code {
        KeyCode::Esc => {
            app.form = None;
            app.status.clear();
        }
        KeyCode::Tab | KeyCode::Down => form_mut(app, crate::ui::form::Form::next),
        KeyCode::BackTab | KeyCode::Up => form_mut(app, crate::ui::form::Form::previous),
        KeyCode::Char('n') if ctrl => form_mut(app, crate::ui::form::Form::next),
        KeyCode::Char('p') if ctrl => form_mut(app, crate::ui::form::Form::previous),
        KeyCode::Right => cycle(app, true),
        KeyCode::Left => cycle(app, false),
        KeyCode::Char(' ') if !text_row => cycle(app, true),
        KeyCode::Enter => crate::ui::save_profile(app, reg, tx, true),
        KeyCode::Char('s') if ctrl => crate::ui::save_profile(app, reg, tx, false),
        KeyCode::Backspace => {
            if let Some(f) = app.form.as_mut() {
                f.pop();
            }
        }
        KeyCode::Char(c) if !ctrl => {
            if let Some(f) = app.form.as_mut() {
                f.push(c);
            }
        }
        _ => {}
    }
}

fn form_mut(app: &mut App, what: fn(&mut crate::ui::form::Form)) {
    if let Some(f) = app.form.as_mut() {
        what(f);
    }
}

fn cycle(app: &mut App, forward: bool) {
    if let Some(f) = app.form.as_mut() {
        f.cycle(forward);
    }
}

/// The picker overlay's own keymap.
///
/// Deliberately small and deliberately not the catalog's: `j`/`k` cannot
/// move here because they are letters being typed, so the vertical keys
/// are the arrows and the vim-adjacent `^N`/`^P` that every completion
/// menu already uses.
fn picker_key(app: &mut App, k: KeyEvent, tx: &mpsc::Sender<Msg>, ctrl: bool) {
    match k.code {
        KeyCode::Esc => app.picker = None,
        KeyCode::Down => app.picker_move(false, tx),
        KeyCode::Up => app.picker_move(true, tx),
        KeyCode::Char('n') if ctrl => app.picker_move(false, tx),
        KeyCode::Char('p') if ctrl => app.picker_move(true, tx),
        KeyCode::Backspace => {
            if let Some(p) = app.picker.as_mut() {
                p.pop();
            }
            app.arm_preview(tx);
        }
        KeyCode::Enter => {
            let chosen = app.picker.as_ref().and_then(|p| p.selected()).cloned();
            match chosen {
                Some(c) => {
                    app.picker = None;
                    let crate::ui::picker::Target::Table {
                        connection,
                        database,
                        qualifier,
                        name,
                    } = c.target;
                    go_to_table(app, tx, &connection, &database, &qualifier, &name);
                }
                // closing on a miss would throw away the query that found
                // nothing, which is the one you want to correct
                None => app.status = "nothing matches".into(),
            }
        }
        KeyCode::Char(c) if !ctrl => {
            if let Some(p) = app.picker.as_mut() {
                p.push(c);
            }
            // typing moves the selection as surely as the arrows do: the
            // row under it is a different table now
            app.arm_preview(tx);
        }
        _ => {}
    }
}

/// Open a table: point the editor at the right connection, write the
/// query and run it.
///
/// Shared by the tree and the picker rather than written twice. Two paths
/// to the same act drift, and the one that drifts is the one used less.
pub(crate) fn go_to_table(
    app: &mut App,
    tx: &mpsc::Sender<Msg>,
    profile: &str,
    database: &str,
    qualifier: &str,
    name: &str,
) {
    // The filter has done its job: hold it, so the tree stays narrowed but
    // `␣` is the leader again rather than a character in the query. Only
    // here, not on a schema or a connection — expanding those is still
    // browsing, and browsing is when you want to carry on narrowing.
    if let Some(f) = app.workspace.filter.as_mut() {
        f.hold();
    }
    // and the pane that is about to change is the one to be in: this
    // writes a query and runs it, and what you want next is almost always
    // to edit it
    if app.focus_query {
        app.focus = Focus::Editor;
    }
    // Opening a table is a deliberate act, so this is one of the places
    // `active` may move — and moving it carries the query buffer, which is
    // why the cursor alone never does.
    //
    // Postgres cannot reach another database from this connection, so the
    // table's own database decides which connection the editor runs
    // against from here.
    let want = which_connection(app, profile, database);
    let Some(db) = app.dbs.get(&want).cloned() else {
        app.status = format!("{database} is not open yet — ⏎ it first");
        return;
    };
    if want != app.active {
        app.swap_buffer(&want);
        app.active = want;
        app.access = db.access();
    }
    let quoted = db.quote(&[qualifier, name]);
    open_table(app, tx, &quoted);
}

/// `⏎` on a database row.
///
/// On an engine with schemas the children are schemas, and only the
/// database this connection is bound to has any — Postgres cannot
/// query across databases, so another one needs its own connection.
/// Saying that is better than an empty row that looks broken.
fn open_database(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    profile: &str,
    idx: usize,
    name: String,
) {
    // what the cache has under it, drawn now; the server's answer replaces
    // it when it comes
    let cached = show_cached_children(app, profile, &name);
    if cached {
        open_lone_public(app, tx, profile, &name);
    }
    let Some(db) = app.dbs.get(profile).cloned() else {
        app.status = if cached {
            format!("{name} · cached, while {profile} opens")
        } else {
            format!("{profile} is not open")
        };
        return;
    };
    match db.connected_database() {
        Some(connected) if connected != name => {
            // Another database on the same server needs its own
            // connection, because Postgres cannot query across them.
            // It goes through the registry like any other, so the
            // profile's access level is established and verified by the
            // same constructor — a side path here would be a hole in
            // the read-only guarantee exactly where nobody looks.
            let key = crate::conn::conn_key(profile, Some(&name));
            if app.dbs.contains_key(&key) {
                app.busy = true;
                app.status = format!("loading schemas of {name}…");
                let origin = app.origin(profile);
                let secondary = app.dbs[&key].clone();
                spawn_schemas(&secondary, tx, name, origin);
            } else {
                app.busy = true;
                app.status = format!("opening {name}… (may prompt for a password)");
                app.pending_schemas.insert(key.clone(), name);
                request_switch(app, reg, tx, key);
            }
        }
        Some(_) => {
            app.busy = true;
            app.status = format!("loading schemas of {name}…");
            let origin = app.origin(profile);
            let _ = idx;
            spawn_schemas(&db, tx, name, origin);
        }
        // no schema level: a database's children are its tables
        None => fetch_tables(app, tx, profile, &name, &name),
    }
}

/// A database whose only schema is `public` opens that too, so its tables
/// are what expanding the database shows: the tree draws them in the
/// schema's place (see `workspace::arrange`), and a level you would have
/// to open every time, to find the one thing in it, is a level in the way.
///
/// Only from what is known: tables from the cache, or a connection that
/// can list them. Otherwise the schema reply opens it once it lands.
pub(super) fn open_lone_public(
    app: &mut App,
    tx: &mpsc::Sender<Msg>,
    profile: &str,
    database: &str,
) {
    let cat = app.catalog_of(profile);
    let lone = matches!(
        cat.schemas.get(database).map(Vec::as_slice),
        Some([only]) if only.name == "public" && only.readable
    );
    let Some(i) = cat.position_of(database, "public") else {
        return;
    };
    if !lone || cat.nodes[i].is_expanded() {
        return;
    }
    let cached = cat
        .tables
        .contains_key(&(database.to_owned(), "public".to_owned()));
    if !cached
        && !app
            .dbs
            .contains_key(&which_connection(app, profile, database))
    {
        return;
    }
    fetch_tables(app, tx, profile, database, "public");
}

/// Open a database's row onto what the disk cache had for it — its schemas,
/// or on a two-level engine its tables — if it is not open already.
fn show_cached_children(app: &mut App, profile: &str, database: &str) -> bool {
    let fold = app.fold_others;
    let cat = app.catalog_of(profile);
    let Some(i) = cat.position_of(database, database) else {
        return false;
    };
    if cat.nodes[i].is_expanded() {
        return false;
    }
    let kids = if let Some(schemas) = cat.schemas.get(database) {
        crate::ui::catalog::Catalog::schema_nodes(database, schemas)
    } else if let Some(tables) = cat.tables.get(&(database.to_owned(), database.to_owned())) {
        crate::ui::catalog::Catalog::table_nodes(database, database, tables)
    } else {
        return false;
    };
    cat.expand(database, database, kids, fold)
}

/// Load a qualifier's tables, from cache where they are already known.
///
/// `database` is not decoration: every Postgres database has a
/// `public`, and keyed by qualifier alone one database's tables land
/// under another's schema and pile up there.
fn fetch_tables(
    app: &mut App,
    tx: &mpsc::Sender<Msg>,
    profile: &str,
    database: &str,
    qualifier: &str,
) {
    let key = (database.to_owned(), qualifier.to_owned());
    let cached = app.catalog_of(profile).tables.get(&key).cloned();
    if let Some(tables) = cached {
        // the cached path folds too; it did not, which made the option
        // look broken for everything already loaded
        let fold = app.fold_others;
        let cat = app.catalog_of(profile);
        let kids = crate::ui::catalog::Catalog::table_nodes(database, qualifier, &tables);
        cat.expand(database, qualifier, kids, fold);
        // From the disk cache: shown, and asked for again if the
        // connection that can answer is open. If it is still opening,
        // `connected` asks once it is.
        let stale = cat
            .stale
            .contains(&crate::ui::catalog::level_key(database, qualifier));
        if stale
            && let Some(db) = app
                .dbs
                .get(&which_connection(app, profile, database))
                .cloned()
        {
            let origin = app.origin(profile);
            spawn_tables(&db, tx, database.to_owned(), qualifier.to_owned(), origin);
        }
        return;
    }
    // the connection bound to *that* database, which on Postgres is not
    // necessarily the profile's first one
    let conn = which_connection(app, profile, database);
    let Some(db) = app.dbs.get(&conn).cloned() else {
        app.status = format!("{database} is not open yet — ⏎ it first");
        return;
    };
    app.busy = true;
    app.status = format!("loading {qualifier}…");
    let origin = app.origin(profile);
    spawn_tables(&db, tx, database.to_owned(), qualifier.to_owned(), origin);
}

/// Refetch the catalog of the connection under the cursor.
fn reload(app: &mut App, tx: &mpsc::Sender<Msg>) {
    let Some((profile, _)) = cursor(app) else {
        app.status = "nothing selected".into();
        return;
    };
    let Some(db) = app.dbs.get(&profile).cloned() else {
        app.status = format!("{profile} is not open");
        return;
    };
    let cat = app.catalog_of(&profile);
    cat.loaded = false;
    // a refetch starts from nothing: the fresh list merges into what is
    // showing, and what is showing is exactly what `r` was pressed to doubt
    cat.nodes.clear();
    cat.epoch += 1;
    cat.tables.clear();
    cat.schemas.clear();
    cat.databases.clear();
    cat.stale.clear();
    cat.columns.clear();
    cat.requested.clear();
    app.busy = true;
    app.status = format!("reloading {profile}…");
    let origin = app.origin(&profile);
    spawn_databases(&db, tx, origin);
}

/// `⏎`: open a connection, expand a database, or load a table.
///
/// On a closed connection this connects — the tree *is* the interface,
/// and connecting is a side effect of opening a node exactly as
/// expanding a database is.
pub(super) fn open_row(app: &mut App, reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    // a group heading folds and unfolds; it opens nothing
    if let Some(crate::ui::workspace::RowKind::Group(g)) =
        app.workspace.row().map(|r| r.kind.clone())
    {
        app.workspace.toggle_group(&g);
        app.rebuild_workspace();
        return;
    }
    let Some((profile, idx)) = cursor(app) else {
        app.status = "nothing matches".into();
        return;
    };

    let Some(idx) = idx else {
        // a connection row
        if app.dbs.contains_key(&profile) {
            if app.workspace.is_expanded(&profile) {
                app.workspace.collapse(&profile);
            } else {
                app.workspace.expand(&profile);
            }
        } else {
            app.workspace.expand(&profile);
            // the tree as it was last time, while the connection opens
            seed_from_cache(app, &profile);
            request_switch(app, reg, tx, profile);
        }
        return;
    };

    let node = app
        .catalogs
        .get(&profile)
        .and_then(|c| c.nodes.get(idx))
        .cloned();
    match node {
        Some(n) if n.is_expanded() => app.catalog_of(&profile).collapse_at(idx),
        Some(Node::Database { name, .. }) => open_database(app, reg, tx, &profile, idx, name),
        Some(Node::Schema { database, name, .. }) => {
            fetch_tables(app, tx, &profile, &database, &name);
        }
        Some(Node::Table {
            database,
            qualifier,
            name,
            ..
        }) => go_to_table(app, tx, &profile, &database, &qualifier, &name),
        None => {}
    }
    app.rebuild_workspace();
}

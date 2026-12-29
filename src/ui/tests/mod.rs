//! Tests that need a whole `App`. Narrower ones live beside their
//! subject: tree shaping in `catalog`, scoring in `filter`, styles in
//! `theme`. The helpers here are shared by the files below.

mod browse;
mod cache;
mod completion;
mod connections;
mod editing;
mod errors;
mod failures;
mod filter;
mod flatten;
mod groups;
mod layout;
mod marks;
mod mouse_input;
mod paste;
mod performance;
mod picker;
mod profiles;
mod results;
mod second_database;
mod selection;
mod tabs;

use super::export::{selected_cell, selected_row, with_caveats, write_new};
use super::query::spawn_query;
use super::*;
use crate::conn::ProfileRow;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use edtui::{EditorMode, Lines};
use ratatui::{Terminal, backend::TestBackend};
/// One place to build an `App`, so adding a field does not mean finding every
/// literal in the file — which is how a duplicate field got in here once.
fn app_with(focus: Focus, mode: EditorMode, result: QueryResult) -> App {
    let mut editor = EditorState::new(Lines::from("SELECT 1"));
    editor.mode = mode;
    // the placeholder, which is adit's, as `build_app` makes it
    let ours = Some(text_of(&editor));
    let widths = draw::column_widths(&result);
    App {
        catalogs: HashMap::new(),
        completions: HashMap::new(),
        failed: HashMap::new(),
        pending_schemas: HashMap::new(),
        workspace: workspace::Workspace::default(),
        marks: crate::ui::marks::Marks::in_memory(),
        cache_dir: None,
        scope: Vec::new(),
        active: "ch-dev".into(),
        profiles: vec![
            ProfileRow {
                name: "ch-dev".into(),
                production: false,
                target: String::new(),
                group: None,
            },
            ProfileRow {
                name: "pg-prod".into(),
                production: true,
                target: String::new(),
                group: None,
            },
        ],
        epochs: HashMap::new(),
        dbs: std::iter::once(("ch-dev".to_string(), test_db())).collect(),
        access: Access::ReadOnly,
        theme: theme::Palette::default(),
        langmap: langmap::LangMap::default(),
        fold_others: false,
        focus_query: true,
        read_only_lock: false,
        picker: None,
        form: None,
        saving: false,
        saved_sql: String::new(),
        edit_config: false,
        index: HashMap::new(),
        failed_index: std::collections::HashSet::new(),
        index_notes: HashMap::new(),
        previews: HashMap::new(),
        preview_generation: 0,
        preview_fetching: None,
        history: history::History::default(),
        content: Content::Sql(Box::new(crate::ui::tabs::Sql { editor, ours })),
        tabs: HashMap::new(),
        events: EditorEventHandler::default(),
        skip_char: false,
        result,
        result_from: "ch-dev".into(),
        result_error: None,
        superseded: HashSet::new(),
        switch_seq: 0,
        switching_to: None,
        widths,
        col_offset: 0,
        row: 0,
        row_offset: 0,
        visible_rows: 20,
        result_epoch: 0,
        drawn: draw::Drawn::default(),
        mouse: mouse::State::default(),
        status: String::new(),
        focus,
        busy: false,
        running: None,
        confirm: None,
        menu: None,
        leader: false,
        quit: false,
    }
}
impl Content {
    fn editor(&mut self) -> &mut EditorState {
        &mut self.as_sql_mut().expect("SQL tab").editor
    }

    fn page(&self) -> &crate::ui::browse::Browse {
        let Content::Browse(page) = self else {
            panic!("expected a Browse tab")
        };
        page
    }
}

fn app(focus: Focus, mode: EditorMode) -> App {
    app_with(focus, mode, QueryResult::default())
}
/// A `ClickHouse` client that has asked the server nothing, so this never
/// touches the network.
fn test_db() -> Arc<Db> {
    Arc::new(Db::clickhouse_offline())
}
fn complete_tables(parent: Parent, relations: Vec<crate::db::Relation>) -> Work {
    Work::Tables(
        parent,
        TableList {
            relations,
            incomplete: false,
        },
    )
}

/// A query's reply, addressed as `spawn_query` addresses it.
fn query_reply(id: &str, tab: crate::ui::tabs::TabId, result: Result<QueryResult, String>) -> Work {
    Work::Query(Box::new(QueryReply {
        id: id.into(),
        tab,
        result: query::Outcome::Sql(result),
        still_running: false,
    }))
}
/// `apply` with a channel nothing reads: these tests assert state, and a
/// dropped receiver only makes the spawned sends no-ops.
fn apply_t(app: &mut App, msg: Msg) {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    apply(app, msg, &tx);
}
/// `\r` and `\u{1b}` in a test string mean the keys they look like.
/// They used to arrive as `Char('\r')`, which nothing matches — so a
/// test that "pressed ⏎" pressed nothing and could still pass for an
/// unrelated reason.
fn key_for(ch: char) -> KeyEvent {
    let code = match ch {
        '\u{1b}' => KeyCode::Esc,
        '\r' | '\n' => KeyCode::Enter,
        '\t' => KeyCode::Tab,
        c => KeyCode::Char(c),
    };
    KeyEvent::new(code, KeyModifiers::NONE)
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
fn render(app: &mut App, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).expect("test backend");
    t.draw(|f| draw::draw(f, app)).expect("draw");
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
#[derive(Clone, Default)]
struct Tap(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Tap {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("tap").extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Tap {
    fn take(&self) -> usize {
        let mut g = self.0.lock().expect("tap");
        let n = g.len();
        g.clear();
        n
    }
}
fn open_registry(a: &App) -> Arc<Mutex<Registry>> {
    let mut registry = Registry::new(crate::config::Config::default());
    for (name, db) in &a.dbs {
        registry.insert(name, db.clone());
    }
    Arc::new(Mutex::new(registry))
}

/// The event loop's own path — translate, quit-check, dispatch — so a test
/// about key handling exercises the sequence the application actually runs.
/// Returns whether the keys quit.
fn press(a: &mut App, keys: &str) -> bool {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = open_registry(a);
    for ch in keys.chars() {
        let k = key_for(ch);
        let t = keys::translate(a, k);
        if let Some(note) = t.note {
            a.status = note;
        }
        if keys::quits(a, &t.key) {
            return true;
        }
        keys::handle_key(a, t.key, &reg, &tx);
    }
    false
}

/// `press`, but for chords. Same path: translate, quit-check, dispatch.
fn press_keys(a: &mut App, keys: &[KeyEvent]) {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = open_registry(a);
    for k in keys {
        let t = keys::translate(a, *k);
        if let Some(note) = t.note {
            a.status = note;
        }
        keys::handle_key(a, t.key, &reg, &tx);
    }
}

fn press_catalog(a: &mut App, keys: &str) {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = open_registry(a);
    for ch in keys.chars() {
        keys::handle_key(a, key_for(ch), &reg, &tx);
    }
}

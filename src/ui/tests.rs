//! Tests that need a whole `App`. The narrower ones live next to their
//! subject: tree shaping in `catalog`, selection in `picker`.

use super::*;
use crate::conn::ProfileRow;
use crate::db::Creds;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use edtui::EditorMode;
use ratatui::{Terminal, backend::TestBackend};

/// One place to build an `App`, so adding a field does not mean finding every
/// literal in the file — which is how a duplicate field got in here once.
fn app_with(focus: Focus, mode: EditorMode, result: QueryResult) -> App {
    let mut editor = EditorState::new(Lines::from("SELECT 1"));
    editor.mode = mode;
    let widths = draw::column_widths(&result);
    App {
        catalogs: HashMap::new(),
        active: "ch-dev".into(),
        profiles: vec![
            ProfileRow {
                name: "ch-dev".into(),
                production: false,
            },
            ProfileRow {
                name: "pg-prod".into(),
                production: true,
            },
        ],
        previous: None,
        generation: Generation::FIRST,
        db: Some(test_db()),
        access: Access::ReadOnly,
        theme: theme::Palette::default(),
        editor,
        events: EditorEventHandler::default(),
        result,
        result_from: "ch-dev".into(),
        widths,
        col_offset: 0,
        row: 0,
        row_offset: 0,
        visible_rows: 20,
        result_epoch: 0,
        drawn: draw::Drawn::default(),
        status: String::new(),
        focus,
        busy: false,
        running: None,
        picker: None,
        confirm: None,
    }
}

fn app(focus: Focus, mode: EditorMode) -> App {
    app_with(focus, mode, QueryResult::default())
}

/// A read-write `ClickHouse` client does no IO to build, so this never touches
/// the network.
fn test_db() -> Arc<Db> {
    Arc::new(
        futures::executor::block_on(Db::clickhouse(
            "http://x",
            Creds::default(),
            Access::ReadWrite,
        ))
        .expect("building a ClickHouse client is offline"),
    )
}

/// `apply` with a channel nothing reads: these tests assert state, and a
/// dropped receiver only makes the spawned sends no-ops.
fn apply_t(app: &mut App, msg: Msg) {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    apply(app, msg, &tx);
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
    let f = keys::next_focus(f);
    assert!(matches!(f, Focus::Editor));
    let f = keys::next_focus(f);
    assert!(matches!(f, Focus::Results));
    assert!(matches!(keys::next_focus(f), Focus::Catalog));
}

/// Typing `q` must not quit — but only where it is being typed. In the
/// editor's Normal mode `q` is unbound in edtui and free, and the query
/// pane being the one you cannot leave with `q` is a surprise, not a
/// safeguard.
#[test]
fn q_quits_from_the_editor_only_in_normal_mode() {
    for mode in [EditorMode::Insert, EditorMode::Visual, EditorMode::Search] {
        assert!(
            !keys::quits(&app(Focus::Editor, mode), &key('q', false)),
            "q quit while typing in {mode:?}"
        );
    }
    assert!(keys::quits(
        &app(Focus::Editor, EditorMode::Normal),
        &key('q', false)
    ));
}

#[test]
fn q_quits_from_other_panes() {
    assert!(keys::quits(
        &app(Focus::Catalog, EditorMode::Normal),
        &key('q', false)
    ));
    assert!(keys::quits(
        &app(Focus::Results, EditorMode::Normal),
        &key('q', false)
    ));
}

/// `q` closes the picker rather than the application: an overlay that eats
/// the key that would otherwise quit is the least surprising behaviour.
#[test]
fn q_does_not_quit_while_the_picker_is_open() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.picker = Some(Picker::open(&a.profiles, &a.active));
    assert!(!keys::quits(&a, &key('q', false)));
    // ctrl-c still does
    assert!(keys::quits(&a, &key('c', true)));
}

/// Ctrl-C is the unconditional escape hatch, including mid-edit.
#[test]
fn ctrl_c_always_quits() {
    for focus in [Focus::Catalog, Focus::Editor, Focus::Results] {
        for mode in [EditorMode::Normal, EditorMode::Insert] {
            assert!(keys::quits(&app(focus, mode), &key('c', true)));
        }
    }
}

#[test]
fn sql_round_trips_through_the_editor_buffer() {
    let a = app(Focus::Editor, EditorMode::Normal);
    assert_eq!(a.sql(), "SELECT 1");
}

/// The reason generations exist. A catalog reply from the connection the user
/// has left must not land in the connection they moved to.
#[test]
fn a_reply_from_the_previous_connection_is_dropped() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let stale = a.generation;
    a.generation = a.generation.next();
    a.active = "pg-dev".into();

    apply_t(
        &mut a,
        Msg::Work(stale, Work::Databases(vec!["clickhouse_db".into()])),
    );
    assert!(
        a.catalogs.get("pg-dev").is_none_or(|c| c.nodes.is_empty()),
        "a reply from the old connection populated the new one's tree"
    );

    // the same reply at the current generation is accepted
    let g = a.generation;
    apply_t(&mut a, Msg::Work(g, Work::Databases(vec!["pg_db".into()])));
    assert_eq!(a.catalogs["pg-dev"].nodes.len(), 1);
}

/// Each profile keeps its own tree, so switching back does not re-query and,
/// more importantly, never shows the other engine's tables.
#[test]
fn catalogs_are_kept_per_profile() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["ch_only".into()])),
    );
    a.active = "pg-dev".into();
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["pg_only".into()])),
    );

    assert_eq!(a.catalogs["ch-dev"].nodes.len(), 1);
    assert_eq!(a.catalogs["pg-dev"].nodes.len(), 1);
    let catalog::Node::Database { name, .. } = &a.catalogs["ch-dev"].nodes[0] else {
        panic!("a database list must produce database nodes")
    };
    assert_eq!(name, "ch_only");
}

/// A grid belongs to the connection that produced it. Switching clears it
/// rather than leaving the previous engine's rows under the new profile.
#[tokio::test]
async fn switching_clears_the_result_grid() {
    let result = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["v".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, result);
    assert_eq!(a.result.rows.len(), 1);

    a.generation = a.generation.next();
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );

    assert_eq!(a.active, "pg-dev");
    assert_eq!(a.previous.as_deref(), Some("ch-dev"));
    assert!(a.result.rows.is_empty(), "the old grid survived the switch");
    assert!(a.widths.is_empty());
}

/// A catalog reply arriving mid-query used to clear `running`, after which
/// `esc` reported "nothing running" while the query carried on server-side.
#[test]
fn a_catalog_reply_does_not_discard_the_cancel_handle() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.running = Some(("q1".into(), CancellationToken::new()));
    a.busy = true;

    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Tables("db".into(), vec!["t".into()])),
    );
    assert!(a.running.is_some(), "the cancel handle was thrown away");
    assert!(
        a.busy,
        "the spinner stopped while a query was still running"
    );

    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Query(Box::new(Ok(QueryResult::default())))),
    );
    assert!(a.running.is_none());
    assert!(!a.busy);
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

/// Regression guard. A `Min` constraint per column made ratatui's layout
/// solver superlinear: 30 columns took 808 ms per frame and 40 never
/// returned, freezing the whole app inside a single `draw()`.
#[test]
fn wide_results_render_fast() {
    use std::time::{Duration, Instant};
    for cols in [10usize, 40, 120] {
        let r = QueryResult {
            columns: (0..cols)
                .map(|i| (format!("col_{i}"), "String".into()))
                .collect(),
            rows: (0..200)
                .map(|row| (0..cols).map(|c| format!("v{row}_{c}")).collect())
                .collect(),
            ..Default::default()
        };
        let mut a = app_with(Focus::Results, EditorMode::Normal, r);
        let t0 = Instant::now();
        let _ = render(&mut a, 160, 40);
        let took = t0.elapsed();
        assert!(
            took < Duration::from_millis(150),
            "{cols} columns took {took:?}; layout has regressed"
        );
    }
}

#[test]
fn wide_chars_are_clipped_to_the_column() {
    // column is 6 cells; 日本語日本語 is 6 chars = 12 cells
    let r = QueryResult {
        columns: vec![("c".into(), String::new())],
        rows: vec![vec!["日本語日本語".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.widths = vec![6];
    let out = render(&mut a, 60, 20);
    let line = out.lines().find(|l| l.contains('日')).unwrap_or("");
    let cjk = line
        .chars()
        .filter(|c| *c == '日' || *c == '本' || *c == '語')
        .count();
    assert!(cjk <= 3, "wrote {cjk} wide glyphs into a 6-cell column");
}

#[test]
fn long_ascii_is_clipped_to_the_column() {
    let r = QueryResult {
        columns: vec![("c".into(), String::new())],
        rows: vec![vec!["x".repeat(500)]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.widths = vec![10];
    let out = render(&mut a, 60, 20);
    let worst = out.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    assert!(
        worst <= 60,
        "a line ran to {worst} cells in a 60-cell terminal"
    );
}

/// A production profile has to be impossible to miss, in the picker and in
/// the status bar.
#[test]
fn production_is_marked_in_both_places() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-prod".into();
    assert!(render(&mut a, 100, 24).contains("PROD"));

    a.picker = Some(Picker::open(&a.profiles, &a.active));
    assert!(render(&mut a, 100, 24).contains("PROD"));
}

/// With one profile there is nothing to switch to, and the reason is almost
/// always that there is no config file. The picker says where to put one
/// rather than leaving a one-item list to explain itself.
#[test]
fn a_lone_profile_points_at_the_config_file() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "dev".into();
    a.profiles = vec![ProfileRow {
        name: "dev".into(),
        production: false,
    }];
    a.picker = Some(Picker::open(&a.profiles, &a.active));
    let out = render(&mut a, 120, 30);
    assert!(out.contains("no other profiles"), "no hint in:\n{out}");
    assert!(
        out.contains("config.toml"),
        "the hint does not name the file"
    );
}

/// With several, the hint would be noise.
#[test]
fn several_profiles_get_no_hint() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.picker = Some(Picker::open(&a.profiles, &a.active));
    assert!(!render(&mut a, 120, 30).contains("no other profiles"));
}

/// A swap is a new connection, so the badge only changes when one arrived.
#[test]
fn a_failed_swap_leaves_the_old_level_showing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.access = Access::ReadWrite;
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::ReopenFailed(Access::ReadOnly, "server said readonly=0".into()),
        ),
    );
    assert_eq!(
        a.access,
        Access::ReadWrite,
        "the badge changed on a failure"
    );
    assert!(a.status.contains("still read-write"), "{}", a.status);
}

/// The opposite of a profile switch: a swap keeps the grid. Same profile,
/// same database, same rows — only the write permission moved, and losing
/// your place over that is pure annoyance.
#[tokio::test]
async fn a_successful_swap_keeps_the_grid() {
    let result = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["v".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, result);
    a.access = Access::ReadWrite;
    a.col_offset = 1;
    a.row = 3;
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Reopened(Access::ReadOnly, test_db())),
    );
    assert_eq!(a.access, Access::ReadOnly);
    assert_eq!(a.result.rows.len(), 1, "the grid was thrown away");
    assert_eq!(a.widths.len(), 1, "the column widths were thrown away");
    assert_eq!(a.col_offset, 1, "the horizontal position was lost");
    assert_eq!(Some(a.row), Some(3), "the selected row was lost");
}

/// Tightening is never interrupted; loosening production is.
#[tokio::test]
async fn only_loosening_production_asks_first() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));

    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-prod".into();
    a.access = Access::ReadWrite;
    request_access(&mut a, &reg, &tx, Access::ReadOnly);
    assert!(a.confirm.is_none(), "tightening should not ask");

    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-prod".into();
    a.access = Access::ReadOnly;
    request_access(&mut a, &reg, &tx, Access::ReadWrite);
    let q = a
        .confirm
        .as_ref()
        .map(|c| c.question.clone())
        .unwrap_or_default();
    assert!(q.contains("PRODUCTION"), "no production warning: {q:?}");

    // answering no leaves it alone
    answer(&mut a, &reg, &tx, false);
    assert!(a.confirm.is_none());
    assert_eq!(a.access, Access::ReadOnly);

    // and a non-production profile is not interrupted at all
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.access = Access::ReadOnly;
    request_access(&mut a, &reg, &tx, Access::ReadWrite);
    assert!(a.confirm.is_none(), "a dev profile should not ask");
}

/// The prompt owns the keyboard: `q` must answer it, not quit the app.
#[test]
fn q_does_not_quit_while_a_question_is_pending() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.confirm = Some(Confirm {
        question: "make PRODUCTION x writable?  y / n".into(),
        access: Access::ReadWrite,
    });
    assert!(!keys::quits(&a, &key('q', false)));
    assert!(keys::quits(&a, &key('c', true)));
    assert!(render(&mut a, 100, 24).contains("PRODUCTION"));
}

/// The regression that shipped in the first version of profile switching:
/// `Connected` set `busy` but never started the fetch, so every profile
/// after the first showed an empty tree for ever. Asserting the flag is not
/// enough — the proof is that a request actually goes out.
#[tokio::test]
async fn switching_starts_the_new_catalog_load() {
    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.generation = a.generation.next();
    let g = a.generation;

    apply(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
        &tx,
    );
    assert!(a.busy, "nothing is loading");

    // the spawned fetch runs against an unroutable host and reports back;
    // receiving anything at all is the evidence it was started
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("no catalog request was ever made")
        .expect("channel closed");
    match got {
        Msg::Work(at, Work::Databases(_) | Work::Status(_)) => assert_eq!(at, g),
        _ => panic!("unexpected reply to the catalog request"),
    }
}

/// Switching back must not re-query a tree that is already on screen.
#[tokio::test]
async fn switching_back_reuses_a_loaded_catalog() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["ch_only".into()])),
    );
    assert!(a.catalogs["ch-dev"].loaded);

    a.generation = a.generation.next();
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    a.generation = a.generation.next();
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("ch-dev".into(), test_db())),
    );

    assert!(!a.busy, "a loaded catalog was fetched again");
    assert_eq!(a.catalogs["ch-dev"].nodes.len(), 1);
}

/// The bug behind the leftover glyphs. A raw TAB moves the terminal's cursor
/// to the next tab stop, so the rest of the line lands in cells ratatui does
/// not know it wrote; the diff never corrects them, and the mess survives
/// until a resize forces a full repaint. No control character may reach the
/// buffer.
#[test]
fn control_characters_never_reach_the_terminal() {
    let hostile = QueryResult {
        columns: vec![("na\tme".into(), "String".into())],
        rows: vec![
            vec!["line1\nline2\tline3".into()],
            vec!["esc\x1b[31mred".into()],
            vec!["cr\rback".into()],
            vec!["nul\0byte".into()],
        ],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, hostile);
    let out = render(&mut a, 90, 20);
    for (i, c) in out.chars().enumerate() {
        assert!(
            !c.is_control() || c == '\n',
            "control U+{:04X} reached the buffer at {i}",
            c as u32
        );
    }
    assert!(out.contains(r"\t"), "the tab was dropped rather than shown");
    assert!(
        out.contains(r"\n"),
        "the newline was dropped rather than shown"
    );
    assert!(
        out.contains(r"\u{1b}"),
        "the escape was dropped rather than shown"
    );
}

/// Widths are measured on what is drawn, or an escaped cell overflows its
/// column and the same desync happens a different way.
#[test]
fn widths_measure_the_escaped_form() {
    let r = QueryResult {
        columns: vec![("c".into(), String::new())],
        rows: vec![vec!["a\tb".into()]],
        ..Default::default()
    };
    // "a\tb" is 3 chars raw but renders as 4
    assert!(draw::column_widths(&r)[0] >= 4);
}

#[test]
fn ordinary_text_is_untouched_and_not_reallocated() {
    let s = "Ünïcödé — 日本語 — عربى 🙂";
    assert!(matches!(draw::display(s), std::borrow::Cow::Borrowed(_)));
    assert_eq!(draw::display(s), s);
}

/// An error message comes from the server too. The cells were escaped; the
/// status line rendered whatever the server said, straight through.
#[test]
fn an_error_message_cannot_write_escape_sequences() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Status("boom \x1b[2J\x07 and a \ttab".into())),
    );
    let out = render(&mut a, 120, 24);
    for c in out.chars() {
        assert!(
            !c.is_control() || c == '\n',
            "control U+{:04X} reached the buffer from an error message",
            c as u32
        );
    }
    assert!(out.contains(r"\u{1b}"), "the escape was dropped, not shown");
}

/// `SELECT 1, 1` and `SELECT 1 AS "", 2 AS ""` are legal. Columns are
/// positional here, so duplicates must stay distinct rather than collapsing.
#[test]
fn duplicate_and_empty_column_names_stay_separate() {
    let r = QueryResult {
        columns: vec![
            ("n".into(), "Int64".into()),
            ("n".into(), "Int64".into()),
            (String::new(), "Int64".into()),
        ],
        rows: vec![vec!["1".into(), "2".into(), "3".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    assert_eq!(a.widths.len(), 3, "a column was lost");
    let out = render(&mut a, 100, 16);
    let row = out
        .lines()
        .find(|l| l.contains('1') && l.contains('2') && l.contains('3'))
        .unwrap_or_default();
    assert!(!row.is_empty(), "the row did not render:\n{out}");
}

/// An empty result still has to describe its shape, or "no rows" and
/// "no columns" become indistinguishable.
#[test]
fn an_empty_result_keeps_its_columns() {
    let r = QueryResult {
        columns: vec![("id".into(), "Int64".into())],
        rows: Vec::new(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    assert_eq!(a.widths.len(), 1);
    assert!(render(&mut a, 60, 12).contains("id"));
}

/// Each pane owns its cursor, and coming back to a connection lands where
/// you left it — the thing nvim windows give for free and a single-process
/// TUI has to keep on purpose.
#[tokio::test]
async fn a_catalog_cursor_survives_leaving_and_returning() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["a".into(), "b".into(), "c".into()])),
    );
    a.catalog_mut().state.select(Some(2));

    // away to another profile and back
    a.generation = a.generation.next();
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    assert_eq!(
        a.catalog().and_then(|c| c.state.selected()),
        Some(0),
        "a tree never looked at should start at the top"
    );

    a.generation = a.generation.next();
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("ch-dev".into(), test_db())),
    );
    assert_eq!(
        a.catalog().and_then(|c| c.state.selected()),
        Some(2),
        "the catalog cursor was reset on return"
    );
}

/// The results cursor is separate from the catalog's: moving in one must
/// not move the other.
#[test]
fn the_two_panes_do_not_share_a_cursor() {
    let r = QueryResult {
        columns: vec![("c".into(), "Int".into())],
        rows: (0..5).map(|i| vec![i.to_string()]).collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["a".into(), "b".into()])),
    );
    a.catalog_mut().state.select(Some(1));
    a.row = 4;

    assert_eq!(a.catalog().and_then(|c| c.state.selected()), Some(1));
    assert_eq!(Some(a.row), Some(4));
}

/// An unfocused pane still shows where its cursor is, but differently, or
/// the chosen row and the focused row are indistinguishable.
#[test]
fn an_unfocused_cursor_is_drawn_more_quietly() {
    let p = theme::Palette::default();
    let focused = p.selection(true);
    let idle = p.selection(false);
    assert_ne!(focused, idle, "both panes claim the keyboard equally");
    assert_ne!(
        idle,
        ratatui::style::Style::default(),
        "the unfocused pane forgot where it was"
    );
}

/// The point of sanitising at render time: what is drawn is escaped, what
/// is copied is the value. A clipboard full of `\t` would be useless.
#[test]
fn a_copied_cell_is_the_value_not_what_was_drawn() {
    let raw = "line1\nline2\tline3";
    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec![raw.to_string()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.row = 0;

    assert_eq!(selected_cell(&a), Some(raw), "the escaped form was copied");
    // and the drawn form is still escaped
    assert!(render(&mut a, 80, 12).contains(r"\t"));
}

#[test]
fn copying_follows_the_horizontal_position() {
    let r = QueryResult {
        columns: vec![("a".into(), "T".into()), ("b".into(), "T".into())],
        rows: vec![vec!["first".into(), "second".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.row = 0;
    assert_eq!(selected_cell(&a), Some("first"));
    a.col_offset = 1;
    assert_eq!(selected_cell(&a), Some("second"));
}

/// Tab separated so it pastes into a spreadsheet and survives commas in the
/// data, which `torture` has.
#[test]
fn a_copied_row_is_tab_separated() {
    let r = QueryResult {
        columns: vec![("a".into(), "T".into()), ("b".into(), "T".into())],
        rows: vec![vec!["x,y".into(), "z".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.row = 0;
    assert_eq!(selected_row(&a).as_deref(), Some("x,y\tz"));
}

#[test]
fn copying_an_empty_result_says_so_rather_than_panicking() {
    let mut a = app(Focus::Results, EditorMode::Normal);
    assert_eq!(selected_cell(&a), None);
    assert_eq!(selected_row(&a), None);
    a.row = 5;
    assert_eq!(selected_cell(&a), None, "an out-of-range row was accepted");
}

/// A profile that will not open used to exit to the shell — the least
/// useful moment to be thrown out of the app. It now starts, says why, and
/// offers the picker.
#[test]
fn a_query_without_a_connection_says_so_rather_than_panicking() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.db = None;

    start_query(&mut a, &tx, "SELECT 1".into());
    assert!(
        a.running.is_none(),
        "a query was started with no connection"
    );
    assert!(a.status.contains("not connected"), "{}", a.status);
    assert!(!a.busy);
}

/// Connecting afterwards has to leave a usable app, not one still in the
/// failed state.
#[tokio::test]
async fn connecting_after_a_failed_start_recovers() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.db = None;
    a.generation = a.generation.next();
    let g = a.generation;

    apply(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
        &tx,
    );
    assert!(a.db.is_some(), "the connection did not take");
    assert_eq!(a.active, "pg-dev");
}

/// A frame must cost the same whether the query returned two hundred rows
/// or ten thousand. It did not: ratatui's `Table` materialises every row it
/// is handed, so building all of them cost 95 ms a frame in a debug build —
/// a keystroke you could watch arrive.
#[test]
fn a_frame_costs_the_same_however_much_came_back() {
    use std::time::Instant;

    fn frame_cost(rows: usize) -> std::time::Duration {
        let r = QueryResult {
            columns: (0..12)
                .map(|i| (format!("col_{i}"), "String".into()))
                .collect(),
            rows: (0..rows)
                .map(|n| (0..12).map(|c| format!("value_{n}_{c}")).collect())
                .collect(),
            ..Default::default()
        };
        let mut a = app_with(Focus::Editor, EditorMode::Insert, r);
        let _ = render(&mut a, 200, 50);
        let t0 = Instant::now();
        for _ in 0..5 {
            let _ = render(&mut a, 200, 50);
        }
        t0.elapsed() / 5
    }

    let small = frame_cost(200);
    let large = frame_cost(10_000);
    // generous, because this runs on whatever the machine is doing at the
    // time; the regression it guards was fiftyfold
    assert!(
        large < small * 4,
        "ten thousand rows cost {large:?} against {small:?} for two hundred: \
         the whole result is being drawn again"
    );
}

/// Scrolling past the window has to move it, or `G` on a long result shows
/// the top while claiming the bottom is selected.
#[test]
fn the_window_follows_the_cursor() {
    let r = QueryResult {
        columns: vec![("c".into(), "T".into())],
        rows: (0..100).map(|i| vec![i.to_string()]).collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.visible_rows = 10;

    a.select_row(50);
    assert!(
        a.row_offset <= 50 && 50 < a.row_offset + 10,
        "offset {}",
        a.row_offset
    );

    a.select_row(0);
    assert_eq!(a.row_offset, 0);

    // G, clamped to the last row rather than running off the end
    a.select_row(usize::MAX);
    assert_eq!(a.row, 99);
    assert!(a.row_offset <= 99 && 99 < a.row_offset + 10);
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

/// Typing must not pay for the results pane.
///
/// Both panes draw server-supplied text and so are re-sent whole rather
/// than diffed — see `always_redraw` — but doing that every frame meant an
/// idle frame emitted 2.7 kB and a keystroke in the editor nearly 2.8 kB,
/// almost all of it a grid nobody had touched. Each pane is now re-sent
/// only when its own appearance changed.
#[test]
fn a_keystroke_does_not_redraw_the_results_pane() {
    use ratatui::{Terminal, backend::CrosstermBackend};

    let r = QueryResult {
        columns: (0..12)
            .map(|i| (format!("col_{i}"), "String".into()))
            .collect(),
        rows: (0..2000)
            .map(|n| (0..12).map(|c| format!("v_{n}_{c}")).collect())
            .collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Editor, EditorMode::Insert, r);
    let tap = Tap::default();
    let mut t = Terminal::new(CrosstermBackend::new(tap.clone())).expect("backend");

    // the opening frame forces both panes; the keystroke after it pays once
    // to unmark them, which is the same cost as drawing them at all
    t.draw(|f| draw::draw(f, &mut a)).expect("open");
    for _ in 0..2 {
        let k = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        a.events.on_key_event(k, &mut a.editor);
        t.draw(|f| draw::draw(f, &mut a)).expect("warm");
    }
    let _ = tap.take();

    let k = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
    a.events.on_key_event(k, &mut a.editor);
    t.draw(|f| draw::draw(f, &mut a)).expect("keystroke");
    let typing = tap.take();

    t.draw(|f| draw::draw(f, &mut a)).expect("idle");
    let idle = tap.take();

    assert!(
        typing < 600,
        "a keystroke emitted {typing} bytes; the results pane is being re-sent"
    );
    assert!(idle < 100, "an unchanged frame emitted {idle} bytes");
}

/// ...but a pane that did change is still re-sent whole, or the trailing
/// half of a replaced wide glyph stays on screen.
#[test]
fn a_changed_pane_is_still_re_sent() {
    use ratatui::{Terminal, backend::CrosstermBackend};

    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: (0..200).map(|i| vec![format!("row {i}")]).collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    let tap = Tap::default();
    let mut t = Terminal::new(CrosstermBackend::new(tap.clone())).expect("backend");
    for _ in 0..3 {
        t.draw(|f| draw::draw(f, &mut a)).expect("warm");
    }
    let _ = tap.take();

    a.select_row(a.row + 1);
    t.draw(|f| draw::draw(f, &mut a)).expect("moved");
    assert!(
        tap.take() > 200,
        "moving the cursor did not re-send the pane, so a wide glyph could linger"
    );
}

/// What the query editor's vim keymap actually does, measured by feeding
/// keys to edtui 0.11.7 rather than reading its bindings.
///
/// The missing half is recorded in the editor roadmap: none of it can be added
/// from out here, because edtui exports the `Action` enum but not the
/// structs its variants hold, so `KeyEventHandler::insert` has nothing to
/// be handed. This test exists so an upgrade that fixes that gets noticed.
#[test]
fn the_editor_keymap_is_what_we_think_it_is() {
    fn ctrl(keys: &str, c: char) -> String {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        a.editor = EditorState::new(Lines::from("hello world"));
        for ch in keys.chars() {
            a.events.on_key_event(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut a.editor,
            );
        }
        a.events.on_key_event(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
            &mut a.editor,
        );
        a.sql()
    }

    fn after(keys: &str) -> (String, EditorMode) {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        a.editor = EditorState::new(Lines::from("hello world"));
        for ch in keys.chars() {
            let k = if ch.is_ascii_uppercase() {
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SHIFT)
            } else {
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
            };
            a.events.on_key_event(k, &mut a.editor);
        }
        (a.sql(), a.editor.mode)
    }

    // present, and expected to stay so
    assert_eq!(after("x").0, "ello world", "x");
    assert_eq!(after("dd").0, "", "dd");
    assert_eq!(after("D").0, "", "D");
    assert_eq!(after("A!").0, "hello world!", "A");
    assert_eq!(after("I!").0, "!hello world", "I");
    assert_eq!(after("v").1, EditorMode::Visual, "v");
    assert_eq!(after("o").1, EditorMode::Insert, "o");

    // redo is ^r, as in vim. edtui's README says plain `r` redoes; it does
    // not, which is what leaves `r` free for its vim meaning.
    assert_eq!(ctrl("xu", 'r'), "ello world", "^r no longer redoes");
    assert_eq!(
        after("xur").0,
        "hello world",
        "plain r started doing something"
    );

    // absent. Asserted so the day edtui grows them, this test fails and
    // says so, rather than the gap quietly outliving the reason for it.
    assert_eq!(after("rz").0, "hello world", "r gained a binding upstream");
    assert_eq!(after("R").1, EditorMode::Normal, "R gained a Replace mode");
    assert_eq!(after("C").0, "hello world", "C gained a binding upstream");
    assert_eq!(after("~").0, "hello world", "~ gained a binding upstream");
}

/// `/` narrows the tree, and everything that acts on a row has to map back
/// through the filtered view — the drawn list and the tree are no longer
/// the same thing.
#[test]
fn the_filter_narrows_the_tree_and_the_cursor_follows() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Databases(vec![
                "analytics".into(),
                "billing".into(),
                "user_events".into(),
            ]),
        ),
    );
    assert_eq!(a.catalog_mut().visible_len(), 3);

    press_catalog(&mut a, "/ue");
    assert_eq!(
        a.catalog_mut().visible_len(),
        1,
        "ue should find user_events"
    );
    // the cursor indexes the filtered view; the node it points at is the
    // one in the tree, not the first row of it
    let picked = a.catalog_mut().selected_node().expect("a match");
    match &a.catalog_mut().nodes[picked] {
        catalog::Node::Database { name, .. } => assert_eq!(name, "user_events"),
        catalog::Node::Table { .. } => panic!("expected a database"),
    }

    press_catalog(&mut a, "\u{1b}");
    assert_eq!(a.catalog_mut().visible_len(), 3, "esc should clear it");
}

/// A filter over only the databases that happen to be expanded looks
/// authoritative and is not, so the title says how many were opened.
#[test]
fn the_filter_says_what_it_could_not_search() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["a".into(), "b".into(), "c".into()])),
    );
    press_catalog(&mut a, "/x");
    let out = render(&mut a, 90, 20);
    assert!(
        out.contains("of 3 databases opened"),
        "no caveat in:\n{out}"
    );
}

/// Typing into the filter must not trigger the plain-key bindings.
#[test]
fn filter_text_does_not_reload_or_quit() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.generation;
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["reports".into()])),
    );

    press_catalog(&mut a, "/r");
    // `q` is a letter people search for; it must not quit while filtering
    assert!(!keys::quits(&a, &key('q', false)));
    press_catalog(&mut a, "e");
    assert_eq!(
        a.catalog_mut().filter.as_ref().map(|f| f.query.clone()),
        Some("re".to_string()),
        "a plain key was eaten by a binding instead of the filter"
    );
}

fn press_catalog(a: &mut App, keys: &str) {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    for ch in keys.chars() {
        let k = if ch == '\u{1b}' {
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
        } else {
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
        };
        keys::handle_key(a, k, &reg, &tx);
    }
}

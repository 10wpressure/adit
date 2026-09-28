//! Focus, quitting, and what the query editor's vim keymap actually does.

use super::*;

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

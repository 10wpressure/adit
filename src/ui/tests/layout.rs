//! Keys arriving from a non-Latin keyboard layout.
//!
//! All of these go through `press`, which is the event loop's own sequence.
//! A test that called `handle_key` directly would pass whether or not the
//! translation is wired in at all.

use super::*;

/// The report that started this: space then the h key, with a Cyrillic
/// layout active, did nothing at all.
#[test]
fn the_leader_map_works_from_a_cyrillic_layout() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " р");
    assert_eq!(a.focus, Focus::Catalog, "space then р should move left");

    press(&mut a, " д");
    assert_eq!(a.focus, Focus::Editor, "space then д should move right");
}

/// A quit key has to translate too, or the application cannot be left.
#[test]
fn q_quits_from_a_cyrillic_layout() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    assert!(press(&mut a, "й"));
}

/// The half of the rule that matters more: once a translated key has put
/// the editor into Insert, the next Cyrillic key is text and must arrive
/// unharmed. Otherwise adit would be unable to type Cyrillic at all.
#[test]
fn insert_mode_is_text_again_immediately() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, "ш");
    assert_eq!(a.editor.mode, EditorMode::Insert, "ш should be i");

    press(&mut a, "р");
    assert_eq!(a.editor.mode, EditorMode::Insert, "р should not be h here");
    assert!(
        a.sql().contains('р'),
        "р should have been typed, got {:?}",
        a.sql()
    );
}

/// Visual is a command mode, as in vim, where `langmap` covers Normal,
/// Visual and operator-pending but not Insert.
#[test]
fn visual_mode_is_commands() {
    let a = app(Focus::Editor, EditorMode::Visual);
    let t = keys::translate(&a, key('р', false));
    assert_eq!(t.key.code, KeyCode::Char('h'));
}

/// An overlay owns the keyboard even while the editor is left in Insert
/// underneath it, so the answer key still has to translate.
#[test]
fn a_confirm_takes_translated_keys_over_insert_mode() {
    let mut a = app(Focus::Editor, EditorMode::Insert);
    a.confirm = Some(Confirm {
        question: "make PRODUCTION pg-prod writable?  y / n".into(),
        access: Access::ReadWrite,
    });
    // `т` is the n key; answering no avoids reopening a connection, and
    // proves the same translation — an untranslated `т` leaves it open
    press(&mut a, "т");
    assert!(a.confirm.is_none(), "т should have answered the question");
}

/// The catalog filter is text, so a Cyrillic table name is searchable.
#[test]
fn the_filter_keeps_what_was_typed() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["события".into(), "orders".into()])),
    );
    press(&mut a, "/соб");
    assert_eq!(
        a.catalog_mut().filter.as_ref().map(|f| f.query.as_str()),
        Some("соб"),
        "the filter must take the letters, not commands"
    );
    assert_eq!(a.catalog_mut().visible_len(), 1);
}

/// A layout with no table used to be indistinguishable from a broken
/// application. Option-h on a US Mac lands here too, which is why the
/// message asks rather than asserts.
#[test]
fn an_unreadable_key_says_so() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, "λ");
    assert!(
        a.status.contains("keyboard layout?"),
        "expected a hint, got {:?}",
        a.status
    );
    // and nothing happened besides
    assert_eq!(a.focus, Focus::Editor);
}

/// A US layout must be untouched: `.` is a real key on the Windows
/// Cyrillic layout, and translating it would open the filter for everyone.
#[test]
fn an_ascii_key_is_never_rewritten() {
    let a = app(Focus::Results, EditorMode::Normal);
    for c in ['.', '/', 'h', 'q', '0'] {
        let t = keys::translate(&a, key(c, false));
        assert_eq!(t.key.code, KeyCode::Char(c));
        assert!(t.note.is_none());
    }
}

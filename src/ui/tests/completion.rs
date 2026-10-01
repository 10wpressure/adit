//! The completion menu, through the real key path.

use super::*;
use crate::ui::complete;

/// An app in the editor, mid-insert, with a catalog that knows one
/// database, two tables and one table's columns.
fn editing(sql: &str) -> App {
    let mut a = app(Focus::Editor, EditorMode::Insert);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["adit_dev".into()])),
    );
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Tables("adit_dev".into(), vec!["orders".into(), "users".into()]),
        ),
    );
    let cat = a.catalog_of("ch-dev");
    cat.columns.insert(
        ("adit_dev".into(), "orders".into()),
        vec!["id".into(), "amount".into(), "currency".into()],
    );
    a.editor.lines = Lines::from(sql);
    let (row, col) = complete::position_of(sql, sql.chars().count());
    a.editor.cursor = edtui::Index2::new(row, col);
    a.editor.mode = EditorMode::Insert;
    a
}

fn ctrl(c: char) -> KeyEvent {
    key(c, true)
}

fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn offered(a: &App) -> Vec<String> {
    a.menu
        .as_ref()
        .map(|m| m.items.iter().map(|c| c.text.clone()).collect())
        .unwrap_or_default()
}

#[test]
fn ctrl_n_after_from_offers_tables_and_not_keywords() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[ctrl('n')]);
    let items = offered(&a);
    assert!(items.contains(&"orders".to_string()), "got {items:?}");
    assert!(items.contains(&"users".to_string()), "got {items:?}");
    assert!(
        !items.contains(&"SELECT".to_string()),
        "no keywords after FROM"
    );
}

#[test]
fn accepting_inserts_the_choice_and_closes_the_menu() {
    let mut a = editing("SELECT * FROM ord");
    press_keys(&mut a, &[ctrl('n'), plain(KeyCode::Enter)]);
    assert_eq!(a.sql(), "SELECT * FROM orders");
    assert!(a.menu.is_none(), "the menu should have closed");
    // and the cursor sits after what was inserted, ready to keep typing
    assert_eq!(a.editor.cursor.col, "SELECT * FROM orders".chars().count());
}

/// The case the whole feature is for: the FROM is already written.
#[test]
fn a_dot_after_an_alias_offers_that_tables_columns() {
    let mut a = editing("SELECT o");
    // typing the dot is the one automatic trigger
    a.editor.lines = Lines::from("SELECT o FROM orders o");
    a.editor.cursor = edtui::Index2::new(0, "SELECT o".chars().count());
    press_keys(&mut a, &[plain(KeyCode::Char('.'))]);
    assert_eq!(
        a.sql(),
        "SELECT o. FROM orders o",
        "the dot must be typed too"
    );
    let items = offered(&a);
    assert_eq!(items, ["id", "amount", "currency"], "got {items:?}");
}

/// An open menu is not an overlay. If it were, `is_text` would call this
/// a command context and the langmap would turn a Cyrillic keystroke into
/// a Latin one — making the editor unable to type Cyrillic while the menu
/// happens to be open.
#[test]
fn typing_cyrillic_with_the_menu_open_stays_cyrillic() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[ctrl('n')]);
    assert!(
        a.menu.is_some(),
        "the menu must be open for this to mean anything"
    );

    press_keys(&mut a, &[plain(KeyCode::Char('р'))]);
    assert!(a.sql().ends_with('р'), "got {:?}", a.sql());
    assert_eq!(
        a.editor.mode,
        EditorMode::Insert,
        "р must not have been read as h"
    );
}

/// Dismissing a suggestion should cost one keystroke, not two.
#[test]
fn esc_closes_the_menu_without_leaving_insert() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[ctrl('n')]);
    assert!(a.menu.is_some());
    press_keys(&mut a, &[plain(KeyCode::Esc)]);
    assert!(a.menu.is_none(), "esc should close the menu");
    assert_eq!(a.editor.mode, EditorMode::Insert, "and leave insert alone");
}

/// Accepting writes `lines` directly, because edtui's action structs are
/// private. That is exactly the kind of edit that can desynchronise an
/// undo stack, so it is checked rather than assumed.
#[test]
fn undo_after_accepting_does_not_corrupt_the_buffer() {
    let mut a = editing("SELECT * FROM ord");
    press_keys(&mut a, &[ctrl('n'), plain(KeyCode::Enter)]);
    assert_eq!(a.sql(), "SELECT * FROM orders");

    a.editor.mode = EditorMode::Normal;
    press(&mut a, "u");
    // whatever undo does with a directly-written buffer, it must leave
    // something coherent rather than a panic or a mangled line
    let after = a.sql();
    assert!(
        after == "SELECT * FROM orders" || after == "SELECT * FROM ord",
        "undo produced {after:?}"
    );
}

/// The behaviour that makes this feel like completion rather than a
/// command: no chord at all. Two characters of a word and the menu is
/// there, which is Helix's `completion-trigger-len` default.
#[test]
fn typing_two_characters_opens_the_menu_by_itself() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[plain(KeyCode::Char('o'))]);
    assert!(a.menu.is_none(), "one character is too eager");

    press_keys(&mut a, &[plain(KeyCode::Char('r'))]);
    let items = offered(&a);
    assert_eq!(items, ["orders"], "two should open it, narrowed: {items:?}");
}

/// And it narrows as the word grows, rather than vanishing.
#[test]
fn typing_on_narrows_the_list_instead_of_closing_it() {
    let mut a = editing("SELECT * FROM ");
    press_keys(
        &mut a,
        &[plain(KeyCode::Char('u')), plain(KeyCode::Char('s'))],
    );
    assert_eq!(offered(&a), ["users"]);

    press_keys(&mut a, &[plain(KeyCode::Char('e'))]);
    assert_eq!(offered(&a), ["users"], "it should still be open");
    assert_eq!(a.sql(), "SELECT * FROM use");
}

/// Deleting back below the trigger length puts it away again.
#[test]
fn backspacing_below_the_trigger_closes_it() {
    let mut a = editing("SELECT * FROM ");
    press_keys(
        &mut a,
        &[plain(KeyCode::Char('o')), plain(KeyCode::Char('r'))],
    );
    assert!(a.menu.is_some());
    press_keys(&mut a, &[plain(KeyCode::Backspace)]);
    assert!(a.menu.is_none(), "one character left, so no menu");
}

/// Tab is what most people reach for, and it is free here: the menu
/// takes it before the pane switch does.
#[test]
fn tab_accepts_as_well_as_enter() {
    let mut a = editing("SELECT * FROM ");
    press_keys(
        &mut a,
        &[
            plain(KeyCode::Char('o')),
            plain(KeyCode::Char('r')),
            plain(KeyCode::Tab),
        ],
    );
    assert_eq!(a.sql(), "SELECT * FROM orders");
    assert_eq!(a.focus, Focus::Editor, "tab must not have switched panes");
}

/// Completion now runs on every keystroke, so a table's columns must be
/// asked for once and not once per character.
#[tokio::test]
async fn columns_are_requested_once_not_per_keystroke() {
    let mut a = editing("SELECT * FROM users u WHERE u");
    a.editor.cursor = edtui::Index2::new(0, a.sql().chars().count());
    for c in ['.', 'n', 'a', 'm'] {
        press_keys(&mut a, &[plain(KeyCode::Char(c))]);
    }
    let asked = &a.catalog_of("ch-dev").requested;
    assert_eq!(asked.len(), 1, "one table, one query — got {asked:?}");
}

/// ^P is Profiles everywhere else. In insert mode it belongs to
/// completion, and must not open the picker over a half-typed query.
#[test]
fn ctrl_p_in_insert_mode_is_completion_not_the_profile_picker() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[ctrl('p')]);
    assert!(a.picker.is_none(), "the profile picker took the key");
    assert!(a.menu.is_some(), "completion should have opened");
}

/// ...and outside insert it is now nothing at all. `^P` was an alias for
/// `␣p` that never worked inside tmux or Zellij anyway; keeping it only
/// so completion had something to take over from would have been silly.
#[test]
fn ctrl_p_outside_insert_is_no_longer_bound() {
    let mut a = editing("SELECT 1");
    a.editor.mode = EditorMode::Normal;
    press_keys(&mut a, &[ctrl('p')]);
    assert!(a.picker.is_none(), "^P should no longer open the picker");
    assert!(a.menu.is_none(), "nor completion, outside insert");

    // the leader is how you get there now
    press_keys(
        &mut a,
        &[
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
        ],
    );
    assert!(a.picker.is_some(), "␣p must open the picker");
}

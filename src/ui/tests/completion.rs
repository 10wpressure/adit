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

/// Typing on past the menu must rebuild it, not leave a stale list.
#[test]
fn typing_closes_the_stale_menu() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[ctrl('n')]);
    assert!(a.menu.is_some());
    press_keys(&mut a, &[plain(KeyCode::Char('o'))]);
    assert!(
        a.menu.is_none(),
        "the old list no longer matches what is typed"
    );
    assert!(a.sql().ends_with('o'));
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

/// ...but it still is Profiles in normal mode.
#[test]
fn ctrl_p_outside_insert_still_opens_the_picker() {
    let mut a = editing("SELECT 1");
    a.editor.mode = EditorMode::Normal;
    press_keys(&mut a, &[ctrl('p')]);
    assert!(a.picker.is_some(), "normal mode must keep the legacy chord");
}

/// The menu has to appear on screen, which no test above checks: they
/// all assert on state. A popup that is built correctly and drawn
/// nowhere is the same as no popup.
#[test]
fn the_menu_is_actually_drawn() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[ctrl('n')]);
    assert!(a.menu.is_some(), "nothing to draw");

    let screen = render(&mut a, 100, 30);
    // the block's own title, not the word in the hint bar, and not
    // `orders` in the catalog pane behind it
    assert!(
        screen.contains("┌ complete "),
        "the menu's border is not on screen:\n{screen}"
    );
    assert!(
        screen.contains("orders  adit_dev"),
        "the candidate and its detail are not on screen:\n{screen}"
    );
}

/// And it has to go away again.
#[test]
fn the_menu_leaves_no_residue_when_closed() {
    let mut a = editing("SELECT * FROM ");
    press_keys(&mut a, &[ctrl('n')]);
    let _ = render(&mut a, 100, 30);
    press_keys(&mut a, &[plain(KeyCode::Esc)]);
    let screen = render(&mut a, 100, 30);
    assert!(
        !screen.contains("┌ complete "),
        "the menu is still drawn after esc:\n{screen}"
    );
}

/// A context whose columns are not cached yet must still show something.
/// Drawing nothing until the reply lands is indistinguishable from the
/// key not having worked — which is exactly how this read in use.
#[tokio::test]
async fn a_pending_fetch_says_it_is_fetching() {
    let mut a = editing("SELECT u. FROM users u");
    // `users` columns were deliberately not cached by `editing`
    a.editor.cursor = edtui::Index2::new(0, "SELECT u.".chars().count());
    press_keys(&mut a, &[ctrl('n')]);

    let menu = a
        .menu
        .as_ref()
        .expect("a menu, even with nothing in it yet");
    assert!(menu.items.is_empty(), "columns should not be cached");
    assert!(!menu.pending.is_empty(), "it should be waiting on a fetch");

    let screen = render(&mut a, 100, 30);
    assert!(
        screen.contains("fetching columns"),
        "a waiting menu must say so:\n{screen}"
    );
}

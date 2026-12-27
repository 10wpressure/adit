//! A paste is text, and never keys.
//!
//! The first test is the bug as it was: the same text arriving as keys is
//! rewritten by the completion menu. Everything after it pastes through
//! `handle_paste`, which is what `Event::Paste` reaches.

use super::completion::editing;
use super::*;
use crate::ui::picker::Picker;

const QUERY: &str = "SELECT * FROM us\nWHERE id = 1";

fn paste(a: &mut App, text: &str) {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    keys::handle_paste(a, text, &tx);
}

/// Why this exists: as keys, the newline accepts the menu `us` opened.
#[test]
fn as_keys_the_same_text_is_rewritten() {
    let mut a = editing("");
    press(&mut a, QUERY);
    assert_eq!(a.sql(), "SELECT * FROM usersWHERE id = 1");
}

#[test]
fn a_paste_in_insert_mode_is_exactly_what_was_copied() {
    let mut a = editing("");
    paste(&mut a, QUERY);
    assert_eq!(a.sql(), QUERY);
    assert!(a.menu.is_none(), "a paste opened the completion menu");
    assert_eq!(a.content.editor().mode, EditorMode::Insert);
    // and typing carries on after it
    assert_eq!(
        (a.content.editor().cursor.row, a.content.editor().cursor.col),
        (1, "WHERE id = 1".len())
    );
}

/// The menu was already open when the paste came, and a newline in the
/// paste must not accept it.
#[test]
fn a_paste_closes_an_open_menu_without_accepting_it() {
    let mut a = editing("SELECT * FROM us");
    press_keys(&mut a, &[key('n', true)]);
    assert!(a.menu.is_some(), "the test needs the menu open");
    paste(&mut a, "\nWHERE id = 1");
    assert_eq!(a.sql(), QUERY);
    assert!(a.menu.is_none());
}

#[test]
fn windows_and_old_mac_line_endings_become_newlines() {
    let mut a = editing("");
    paste(&mut a, "SELECT 1\r\nFROM a\rWHERE b");
    assert_eq!(a.sql(), "SELECT 1\nFROM a\nWHERE b");
}

/// In normal mode every letter of `dd x u p` is a command. Pasted, they
/// are text, the mode stays normal, and one `u` takes the paste back.
#[test]
fn a_paste_in_normal_mode_runs_no_commands_and_undoes_in_one_step() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.content.editor().cursor = edtui::Index2::new(0, 7); // on the `1`
    paste(&mut a, " dd x\nu p");
    assert_eq!(a.sql(), "SELECT 1 dd x\nu p");
    assert_eq!(a.content.editor().mode, EditorMode::Normal);
    press(&mut a, "u");
    assert_eq!(a.sql(), "SELECT 1", "one u should remove the whole paste");
}

/// In insert mode too, the paste is its own step: undo takes it back and
/// leaves what was typed before it.
#[test]
fn a_paste_in_insert_mode_is_one_undo_step_of_its_own() {
    let mut a = editing("");
    press(&mut a, "SELECT ");
    paste(&mut a, "a,\nb");
    press(&mut a, "\u{1b}u");
    assert_eq!(a.sql(), "SELECT ");
}

#[test]
fn a_paste_in_visual_mode_replaces_the_selection() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    // `SELECT 1`, with `1` selected
    press(&mut a, "$v");
    paste(&mut a, "2");
    assert_eq!(a.sql(), "SELECT 2");
    assert_eq!(a.content.editor().mode, EditorMode::Normal);
    press(&mut a, "u");
    assert_eq!(a.sql(), "SELECT 1");
}

/// `V` selects whole lines, and what replaces them is lines too: the row
/// after the selection must not be joined onto the paste.
#[test]
fn a_paste_over_whole_lines_keeps_the_next_line_its_own() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.content = Content::sql("first\nsecond");
    press_keys(
        &mut a,
        &[KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT)],
    );
    paste(&mut a, "x");
    assert_eq!(a.sql(), "x\nsecond");
    press(&mut a, "u");
    assert_eq!(a.sql(), "first\nsecond");

    // and on the last line, where nothing follows
    a.content = Content::sql("first\nsecond");
    press(&mut a, "j");
    press_keys(
        &mut a,
        &[KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT)],
    );
    paste(&mut a, "x");
    assert_eq!(a.sql(), "first\nx");

    // and over the only line there is
    a.content = Content::sql("only");
    press_keys(
        &mut a,
        &[KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT)],
    );
    paste(&mut a, "x");
    assert_eq!(a.sql(), "x");
}

/// Typed in normal mode, `р` is the h key. Pasted, it is a letter, and
/// the cursor counts it as one.
#[test]
fn a_cyrillic_paste_is_text_even_where_a_typed_letter_is_a_key() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.content = Content::sql("");
    paste(&mut a, "привет");
    assert_eq!(a.sql(), "привет");
    assert_eq!(
        a.content.editor().cursor.col,
        5,
        "on the last of six letters"
    );
}

/// A paste into a preview adit wrote makes it the user's query, which
/// opening a table must then not replace.
#[tokio::test]
async fn a_paste_into_a_preview_survives_opening_a_table() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.content = Content::sql("SELECT *\nFROM `db`.`old`\nLIMIT 200");
    a.wrote();
    paste(&mut a, " -- mine");
    keys::open_table(&mut a, &tx, "`db`.`new`");
    // the name goes in at the cursor, as it does into any written query,
    // and the buffer with the paste in it is kept
    let sql = a.sql();
    assert!(
        sql.contains("FROM `db`.`old`") && sql.contains("`db`.`new`"),
        "the paste was replaced: {sql}"
    );
}

#[test]
fn a_paste_fills_the_forms_url_field_on_one_line() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.form = Some(crate::ui::form::Form::adding());
    let f = a.form.as_mut().unwrap();
    while f.current() != crate::ui::form::Field::Url {
        f.next();
    }
    paste(&mut a, "http://localhost:18123\n");
    let f = a.form.as_ref().unwrap();
    // a copied line usually ends in its newline, which is not a space
    assert_eq!(
        f.value(crate::ui::form::Field::Url),
        "http://localhost:18123"
    );
}

#[test]
fn a_paste_goes_into_the_pickers_prompt() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.picker = Some(Picker::new(Vec::new(), 0));
    paste(&mut a, "ord\ners");
    assert_eq!(a.picker.as_ref().unwrap().query(), "ord ers");
    assert_eq!(a.sql(), "SELECT 1", "the editor under the picker changed");
}

#[test]
fn a_paste_goes_into_an_open_filter() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "/");
    paste(&mut a, "dev\r\n");
    assert_eq!(a.workspace.filter.as_ref().unwrap().query, "dev");
}

/// In the tree every letter is a binding; a paste there does nothing, and
/// says so rather than leaving the user to wonder where it went.
#[test]
fn a_paste_in_the_tree_changes_nothing_and_says_so() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let before = a.workspace.len();
    paste(&mut a, "dd\nq");
    assert_eq!(a.workspace.len(), before);
    assert!(a.form.is_none() && a.picker.is_none() && !a.quit);
    assert_eq!(a.sql(), "SELECT 1");
    assert!(a.status.contains("paste ignored"), "status: {}", a.status);
}

/// A pending question is answered with y or n, and a paste holding a `y`
/// must not answer it.
#[test]
fn a_paste_never_answers_a_question() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.confirm = Some(Confirm {
        question: "make PRODUCTION x writable?  y / n".into(),
        action: Pending::Reopen(Access::ReadWrite),
    });
    paste(&mut a, "y");
    assert!(a.confirm.is_some(), "the paste answered the question");
    assert_eq!(a.sql(), "SELECT 1");
}

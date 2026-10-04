//! `␣t`, `␣w` and `␣1`-`␣9` through the real key path.
//!
//! `ui::tabs` tests the bookkeeping in isolation; these test that the keys
//! reach it, that the title says where you are, and that the grid does not
//! outlive the query that produced it. Deleting the `app.tab(…)` arms in
//! `run_leader` breaks every test here and none of the ones beside `Tabs`.

use super::*;

/// Replace the buffer, keeping the mode. `EditorState::new` starts in
/// normal mode, so assigning `a.editor` directly silently un-set insert
/// mode — which is what made the insert-mode test below pass a leader
/// sequence into the editor on its first writing.
fn set_buffer(a: &mut App, text: &str) {
    let mode = a.editor.mode;
    a.editor = EditorState::new(Lines::from(text));
    a.editor.mode = mode;
}

/// The whole point: two queries on one connection, both kept.
#[test]
fn a_new_tab_is_blank_and_the_first_one_comes_back() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    assert_eq!(a.sql(), "SELECT 1");

    press(&mut a, " t");
    assert_eq!(a.sql(), "", "a new tab should not inherit the text");
    set_buffer(&mut a, "SELECT 2");

    press(&mut a, " 1");
    assert_eq!(a.sql(), "SELECT 1", "tab 1's query was lost");
    press(&mut a, " 2");
    assert_eq!(a.sql(), "SELECT 2", "tab 2's query was lost");
}

/// The count is the only thing on screen that says tabs exist, so it has
/// to appear the moment there is more than one — and stay out of the way
/// when there is not.
#[test]
fn the_title_counts_the_tabs_only_once_there_are_two() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let one = render(&mut a, 100, 30);
    assert!(one.contains("query · NORMAL"), "{one}");
    assert!(!one.contains("query 1/1"), "one tab should not be counted");

    press(&mut a, " t");
    let two = render(&mut a, 100, 30);
    assert!(two.contains("query 2/2 · NORMAL"), "{two}");

    press(&mut a, " 1");
    let back = render(&mut a, 100, 30);
    assert!(back.contains("query 1/2 · NORMAL"), "{back}");
}

/// A grid belongs to the query that produced it, and that query is on
/// another tab now — the same rule as switching connections.
#[test]
fn switching_tabs_clears_the_result_grid() {
    let result = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["from-tab-one".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Editor, EditorMode::Normal, result);
    a.row = 0;
    assert!(render(&mut a, 100, 30).contains("from-tab-one"));

    press(&mut a, " t");
    assert!(a.result.rows.is_empty(), "the grid outlived its query");
    assert!(!render(&mut a, 100, 30).contains("from-tab-one"));
}

/// Closing the only tab would leave the connection with nowhere to type.
/// The buffer has to survive the refusal, which is what the live-buffer
/// handoff in `App::tab` is for.
#[test]
fn the_last_tab_will_not_close_and_keeps_its_text() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " w");
    assert_eq!(a.sql(), "SELECT 1", "the refusal ate the buffer");
    assert!(a.status.contains("last tab"), "{}", a.status);
}

#[test]
fn closing_a_tab_lands_on_its_neighbour() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    set_buffer(&mut a, "SELECT 2");

    press(&mut a, " w");
    assert_eq!(a.sql(), "SELECT 1", "closing tab 2 should land on tab 1");
    assert!(render(&mut a, 100, 30).contains("query · NORMAL"));
}

/// A number nobody has opened is a typo, not a request to open it: `␣5`
/// with two tabs should not quietly create three more.
#[test]
fn a_number_with_no_tab_behind_it_does_nothing() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " 5");
    assert_eq!(a.sql(), "SELECT 1", "the buffer moved anyway");
    assert_eq!(a.tab_position(), (1, 1));
    assert!(a.status.contains("no tab 5"), "{}", a.status);
}

/// Bounded, so a stuck key cannot allocate for ever — and the ceiling is
/// reported rather than silently ignored.
#[test]
fn the_ceiling_is_reported_and_the_buffer_survives_it() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    for _ in 1..crate::ui::tabs::MAX {
        press(&mut a, " t");
    }
    assert_eq!(
        a.tab_position(),
        (crate::ui::tabs::MAX, crate::ui::tabs::MAX)
    );
    set_buffer(&mut a, "SELECT 9");

    press(&mut a, " t");
    assert_eq!(a.sql(), "SELECT 9", "the refusal ate the buffer");
    assert!(a.status.contains("limit"), "{}", a.status);
}

/// Tabs belong to a connection. Swapping to another server shows that
/// server's buffers, not this one's, and coming back restores the tab you
/// were on rather than its tab 1.
#[test]
fn tabs_are_per_connection() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    set_buffer(&mut a, "SELECT ch_two");
    assert_eq!(a.tab_position(), (2, 2));

    a.swap_buffer("pg-dev");
    a.active = "pg-dev".into();
    assert_eq!(
        a.tab_position(),
        (1, 1),
        "the other connection inherited ch-dev's tabs"
    );
    assert_eq!(
        a.sql(),
        "SELECT ch_two",
        "a connection never visited should inherit the text on screen"
    );

    a.swap_buffer("ch-dev");
    a.active = "ch-dev".into();
    assert_eq!(a.tab_position(), (2, 2), "we came back to the wrong tab");
    assert_eq!(a.sql(), "SELECT ch_two");
}

/// The leader is normal-mode only, as in vim: `␣` in insert mode is a
/// space. A `t` that opened a tab mid-word would be unusable.
#[test]
fn space_t_in_insert_mode_types_a_space_and_a_t() {
    let mut a = app(Focus::Editor, EditorMode::Insert);
    set_buffer(&mut a, "");
    press(&mut a, " t");
    assert_eq!(a.sql(), " t");
    assert_eq!(a.tab_position(), (1, 1), "a tab was opened while typing");
}

/// Asking for a tab is asking to be in it. From the results pane the only
/// visible effect would otherwise be the title changing.
#[test]
fn a_tab_command_takes_focus_to_the_editor() {
    let mut a = app(Focus::Results, EditorMode::Normal);
    press(&mut a, " t");
    assert_eq!(a.focus, Focus::Editor);

    a.focus = Focus::Catalog;
    press(&mut a, " 1");
    assert_eq!(a.focus, Focus::Editor);
}

/// But a refusal does not move you: `␣5` with one tab open is a typo, and
/// answering a typo by jumping panes is worse than ignoring it.
#[test]
fn a_refused_tab_command_leaves_focus_alone() {
    let mut a = app(Focus::Results, EditorMode::Normal);
    press(&mut a, " 5");
    assert_eq!(a.focus, Focus::Results);
    press(&mut a, " w");
    assert_eq!(a.focus, Focus::Results);
}

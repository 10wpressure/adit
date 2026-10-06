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
    assert!(two.contains("query  1  2  · NORMAL"), "{two}");

    // and every tab is drawn, not just where you are: a query parked in
    // another tab was invisible, which is what made `␣w` feel like it had
    // eaten one
    press(&mut a, " t");
    let three = render(&mut a, 100, 30);
    assert!(three.contains("query  1  2  3  · NORMAL"), "{three}");

    press(&mut a, " 1");
    let back = render(&mut a, 100, 30);
    assert!(back.contains("query  1  2  3  · NORMAL"), "{back}");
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
    press(&mut a, " x");
    assert_eq!(a.sql(), "SELECT 1", "the refusal ate the buffer");
    assert!(a.status.contains("last tab"), "{}", a.status);
}

#[test]
fn closing_a_tab_lands_on_its_neighbour() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    set_buffer(&mut a, "SELECT 2");

    press(&mut a, " x");
    press(&mut a, "y"); // tab 2 has a query in it, so it asks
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
    press(&mut a, " x");
    assert_eq!(a.focus, Focus::Results);
}

/// `History` keeps one cursor and one draft for the whole app, so a walk
/// left open when a buffer is parked would deliver *this* buffer's stashed
/// draft into whichever buffer is live when `␣]` next steps off the end of
/// the ring. Same class as the dropped buffer above: text the user wrote,
/// landing somewhere they did not write it.
#[test]
fn a_history_walk_does_not_leak_a_draft_into_another_tab() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.history.remember("SELECT older", "ch-dev");

    press(&mut a, " t");
    set_buffer(&mut a, "draft on tab two");
    press(&mut a, " [");
    assert_eq!(a.sql(), "SELECT older", "the walk did not happen");

    press(&mut a, " 1");
    assert_eq!(a.sql(), "SELECT 1");
    press(&mut a, " ]");
    assert_eq!(
        a.sql(),
        "SELECT 1",
        "tab two's draft was installed over tab one"
    );
}

/// Leaving a walk keeps whatever the user wrote. They typed a draft, walked
/// away from it, and nothing else holds it — so parking the walked-to entry
/// over it would lose it.
#[test]
fn leaving_a_walk_parks_the_draft_rather_than_the_entry_walked_to() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.history.remember("SELECT older", "ch-dev");

    press(&mut a, " t");
    set_buffer(&mut a, "draft on tab two");
    press(&mut a, " [");
    press(&mut a, " 1");
    press(&mut a, " 2");
    assert_eq!(
        a.sql(),
        "draft on tab two",
        "the draft was lost leaving the walk"
    );
}

/// But an *edited* entry is the text they want. The draft is superseded,
/// which is the assumption `History::remember` already makes when a new
/// query ends a walk.
#[test]
fn an_edited_entry_wins_over_the_draft_it_replaced() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.history.remember("SELECT older", "ch-dev");

    press(&mut a, " t");
    set_buffer(&mut a, "draft on tab two");
    press(&mut a, " [");
    set_buffer(&mut a, "SELECT older WHERE id = 1");
    press(&mut a, " 1");
    press(&mut a, " 2");
    assert_eq!(a.sql(), "SELECT older WHERE id = 1", "the edit was lost");
}

/// A query started on tab one finishes after `␣t`. The grid is shared in
/// this stage, so the result does land — but it must say where it came
/// from, by the rule the connection case already follows: never let one
/// tab's grid pass for another's.
#[test]
fn a_result_from_another_tab_says_so() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    // started on tab two, not tab one: `result_tab` starts at 1, so a test
    // that ran its query from tab one would pass without the assignment
    // that carries the starting tab to the result
    press(&mut a, " t");
    let origin = a.invalidate(&a.active.clone());
    a.query_tab = a.tab_position().0;

    press(&mut a, " 1");
    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["late".into()]],
        ..Default::default()
    };
    apply_t(&mut a, Msg::Work(origin, Work::Query(Box::new(Ok(r)))));

    let screen = render(&mut a, 100, 30);
    assert!(screen.contains("late"), "the result was thrown away");
    assert!(
        screen.contains("from tab 2"),
        "the grid passes for tab one's own: {screen}"
    );
}

/// And on the tab that asked for it, the usual row and column counts.
#[test]
fn a_result_on_its_own_tab_is_not_labelled() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let origin = a.invalidate(&a.active.clone());
    a.query_tab = a.tab_position().0;

    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["mine".into()]],
        ..Default::default()
    };
    apply_t(&mut a, Msg::Work(origin, Work::Query(Box::new(Ok(r)))));

    let screen = render(&mut a, 100, 30);
    assert!(screen.contains("rows 1-1/1"), "{screen}");
    assert!(!screen.contains("from tab"), "{screen}");
}

/// The walk leak is not only a tabs bug: `swap_buffer` parks a buffer the
/// same way, so it shipped with query history and went to the other connection's
/// editor instead of the other tab's. Both paths go through
/// `App::take_live`, so one fix covers both — and this is the test that
/// says so.
#[test]
fn a_history_walk_does_not_leak_a_draft_into_another_connection() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.history.remember("SELECT older", "ch-dev");

    // pg-dev needs a buffer of its own, or it carries ch-dev's text over
    // and the assertion below cannot tell a leak from the carry
    a.swap_buffer("pg-dev");
    a.active = "pg-dev".into();
    set_buffer(&mut a, "SELECT on pg");
    a.swap_buffer("ch-dev");
    a.active = "ch-dev".into();

    set_buffer(&mut a, "draft on ch-dev");
    press(&mut a, " [");
    assert_eq!(a.sql(), "SELECT older", "the walk did not happen");

    a.swap_buffer("pg-dev");
    a.active = "pg-dev".into();
    assert_eq!(a.sql(), "SELECT on pg");

    press(&mut a, " ]");
    assert_eq!(
        a.sql(),
        "SELECT on pg",
        "ch-dev's stashed draft was installed over pg-dev's buffer"
    );

    a.swap_buffer("ch-dev");
    a.active = "ch-dev".into();
    assert_eq!(a.sql(), "draft on ch-dev", "ch-dev's own draft was lost");
}

/// Reported from use: type a query, `␣t`, `␣w`, and the query is gone.
///
/// Written to mimic the real sequence rather than the unit one: the
/// editor focused, a query typed in insert mode, escape back to normal,
/// then the two leader commands.
#[test]
fn the_reported_sequence_brings_the_query_back() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    set_buffer(&mut a, "");
    press(&mut a, "i");
    assert_eq!(a.editor.mode, EditorMode::Insert);
    press(&mut a, "SELECT mine");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    assert_eq!(a.sql(), "SELECT mine");

    press(&mut a, " t");
    assert_eq!(a.tab_position(), (2, 2), "the new tab did not open");
    assert_eq!(a.sql(), "");

    press(&mut a, " x");
    assert_eq!(a.tab_position(), (1, 1), "the tab did not close");
    assert_eq!(a.sql(), "SELECT mine", "the query was lost");
}

/// The other reading of the report, and the one that is a real fault:
/// the query was typed *after* `␣t`, and `␣w` threw it away without
/// asking. vim will not close a modified buffer silently either.
#[test]
fn closing_a_tab_with_a_query_in_it_asks_first() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    set_buffer(&mut a, "SELECT the one I just wrote");

    press(&mut a, " x");
    assert!(
        a.confirm.is_some(),
        "it closed the tab and dropped the query without asking"
    );
    assert_eq!(a.tab_position(), (2, 2), "it closed before the answer");
    assert_eq!(a.sql(), "SELECT the one I just wrote");
}

/// An empty tab is not worth a question.
#[test]
fn closing_an_empty_tab_does_not_ask() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    press(&mut a, " x");
    assert!(a.confirm.is_none(), "it asked about a blank tab");
    assert_eq!(a.tab_position(), (1, 1));
}

/// Closing a tab is not losing the query: the ring already holds every
/// buffer you have had, so the closed one joins it and `␣[` brings it
/// back. That is most of what persisting queries would buy, without the
/// decision about writing SQL to disk.
#[test]
fn a_closed_tab_s_query_is_recoverable_from_the_history() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    set_buffer(&mut a, "SELECT the abandoned one");

    press(&mut a, " x");
    press(&mut a, "y");
    assert_eq!(a.tab_position(), (1, 1), "it did not close");
    assert_eq!(a.sql(), "SELECT 1", "we should be back on tab 1");

    press(&mut a, " [");
    assert_eq!(
        a.sql(),
        "SELECT the abandoned one",
        "the closed tab's query is not in the history"
    );
}

/// And the keys say what they mean: in vim `:w` writes.
#[test]
fn space_w_writes_and_space_x_closes() {
    use crate::ui::leader::{Cmd, lookup};
    assert_eq!(lookup('w'), Some(Cmd::WriteQuery));
    assert_eq!(lookup('x'), Some(Cmd::CloseTab));
}

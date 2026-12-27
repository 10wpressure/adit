//! `␣t`, `␣w` and `␣1`-`␣9` through the real key path.
//!
//! `ui::tabs` tests the bookkeeping in isolation; these test that the keys
//! reach it, that the title says where you are, and that the grid does not
//! outlive the query that produced it. Deleting the `app.tab(…)` arms in
//! `run_leader` breaks every test here and none of the ones beside `Tabs`.

use super::*;

/// Replace the buffer, keeping the mode. `EditorState::new` starts in
/// normal mode, so assigning `a.content` directly silently un-set insert
/// mode — which is what made the insert-mode test below pass a leader
/// sequence into the editor on its first writing.
fn set_buffer(a: &mut App, text: &str) {
    let mode = a.content.editor().mode;
    a.content = Content::sql(text);
    a.content.editor().mode = mode;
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

/// The point of a second tab: two queries, two results, both kept.
///
/// Switching used to clear the grid — correct by the rule that a grid
/// belongs to the query that produced it, and useless for the thing
/// people open a second tab to do.
#[test]
fn each_tab_keeps_its_own_result() {
    let first = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["from-tab-one".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Editor, EditorMode::Normal, first);
    assert!(render(&mut a, 100, 30).contains("from-tab-one"));

    press(&mut a, " t");
    assert!(
        !render(&mut a, 100, 30).contains("from-tab-one"),
        "tab one's rows followed us to tab two"
    );

    // a result of tab two's own
    let origin = a.invalidate(&a.active.clone());
    let tab = a.current_tab_id();
    let second = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["from-tab-two".into()]],
        ..Default::default()
    };
    apply_t(
        &mut a,
        Msg::Work(origin, query_reply("q1", tab, Ok(second))),
    );
    assert!(render(&mut a, 100, 30).contains("from-tab-two"));

    press(&mut a, " 1");
    let back = render(&mut a, 100, 30);
    assert!(
        back.contains("from-tab-one"),
        "tab one's result was cleared:\n{back}"
    );
    assert!(
        !back.contains("from-tab-two"),
        "tab two's result leaked:\n{back}"
    );

    press(&mut a, " 2");
    assert!(
        render(&mut a, 100, 30).contains("from-tab-two"),
        "tab two's result was lost"
    );
}

/// The scroll position is part of the result, not of the pane: coming
/// back to a tab should find it where you left it.
#[test]
fn a_tab_keeps_where_it_was_scrolled_to() {
    let wide = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: (0..50).map(|i| vec![format!("row-{i}")]).collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, wide);
    a.row = 30;
    a.row_offset = 25;

    press(&mut a, " t");
    assert_eq!(a.row, 0, "a new tab starts at the top");

    press(&mut a, " 1");
    assert_eq!(a.row, 30, "the selection moved while the tab was parked");
    assert_eq!(a.row_offset, 25, "the scroll moved");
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

/// A query started on tab two finishes after you have moved to tab one.
///
/// It used to land on whatever tab you were looking at, labelled
/// `results · from tab 2`. Now it is parked in the tab that asked, and is
/// there when you go back — which is what the label was apologising for.
#[test]
fn a_late_result_waits_in_the_tab_that_asked_for_it() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    let origin = a.invalidate(&a.active.clone());
    assert_eq!(a.tab_position().0, 2);
    let tab = a.current_tab_id();

    press(&mut a, " 1");
    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["late".into()]],
        ..Default::default()
    };
    apply_t(&mut a, Msg::Work(origin, query_reply("q1", tab, Ok(r))));

    let here = render(&mut a, 100, 30);
    assert!(
        !here.contains("late"),
        "tab two's result landed on tab one:\n{here}"
    );
    assert!(
        a.status.contains("tab 2"),
        "it did not say where: {}",
        a.status
    );

    press(&mut a, " 2");
    let there = render(&mut a, 100, 30);
    assert!(there.contains("late"), "the result was lost:\n{there}");
}

/// A tab closed while its query was running has nowhere to put the rows.
/// They are dropped, and the status line says so: shown where you are,
/// they would be labelled as some other tab's.
#[test]
fn a_result_for_a_tab_that_is_gone_is_dropped_and_said() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let origin = a.invalidate(&a.active.clone());
    let tab = 7; // never opened

    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["orphan".into()]],
        ..Default::default()
    };
    apply_t(&mut a, Msg::Work(origin, query_reply("q1", tab, Ok(r))));
    assert!(
        !render(&mut a, 100, 30).contains("orphan"),
        "a closed tab's rows were shown here"
    );
    assert!(a.status.contains("dropped"), "{}", a.status);
}

/// Run a query in tab 2, close the tab, open a new one: it is tab 2 again,
/// and the old query's rows used to be filed into it, "in tab 2", as if
/// the new tab had asked for them.
#[test]
fn a_late_result_does_not_land_in_a_tab_that_took_its_number() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " t");
    let origin = a.invalidate(&a.active.clone());
    let closed = a.current_tab_id();
    a.close_tab();
    press(&mut a, " t");
    assert_eq!(a.tab_position().0, 2, "the number is reused");
    press(&mut a, " 1");

    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["stale".into()]],
        ..Default::default()
    };
    apply_t(&mut a, Msg::Work(origin, query_reply("q1", closed, Ok(r))));
    assert!(a.status.contains("dropped"), "{}", a.status);

    press(&mut a, " 2");
    let there = render(&mut a, 100, 30);
    assert!(
        !there.contains("stale"),
        "the closed tab's result is in the new tab 2:\n{there}"
    );
}

/// And on the tab that asked for it, the usual row and column counts.
#[test]
fn a_result_on_its_own_tab_is_not_labelled() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let origin = a.invalidate(&a.active.clone());
    let tab = a.current_tab_id();

    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["mine".into()]],
        ..Default::default()
    };
    apply_t(&mut a, Msg::Work(origin, query_reply("q1", tab, Ok(r))));

    let screen = render(&mut a, 100, 30);
    assert!(screen.contains("rows 1-1/1"), "{screen}");
    assert!(!screen.contains("from tab"), "{screen}");
}

/// The walk leak is not only a tabs bug: `swap_buffer` parks a buffer the
/// same way, so it shipped with the history ring and went to the other
/// connection's editor instead of the other tab's. Both paths go through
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
    assert_eq!(a.content.editor().mode, EditorMode::Insert);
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

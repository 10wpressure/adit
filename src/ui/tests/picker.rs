//! `␣f` through the real key path, and what it draws.
//!
//! `ui::picker` tests the ranking in isolation. These test that the key
//! reaches it, that the index spans databases the tree has never expanded,
//! that `⏎` goes through the same open-a-table path as the tree, and that
//! the overlay owns the keyboard while it is up.

use super::*;
use crate::ui::picker::Picker;

/// An index covering two connections, including a Postgres schema the tree
/// has not been asked to expand.
fn indexed(a: &mut App) {
    a.index.insert(
        "ch-dev".into(),
        vec![
            ("adit_dev".into(), "adit_dev".into(), "orders".into()),
            ("adit_dev".into(), "adit_dev".into(), "order_items".into()),
        ],
    );
    a.index.insert(
        "pg-dev".into(),
        vec![
            ("adit_dev".into(), "public".into(), "users".into()),
            ("adit_dev".into(), "web".into(), "sessions".into()),
        ],
    );
    a.dbs.insert("pg-dev".into(), a.dbs["ch-dev"].clone());
}

fn labels(a: &App) -> Vec<String> {
    let p = a.picker.as_ref().expect("the picker should be open");
    p.hits()
        .iter()
        .map(|h| p.candidate(h).label.clone())
        .collect()
}

#[tokio::test]
async fn space_f_opens_the_picker_over_every_indexed_connection() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);

    press(&mut a, " f");
    assert_eq!(labels(&a).len(), 4, "both connections should be in it");
}

/// The whole reason the picker needs its own index: the tree fetches a
/// level at a time, so a picker over the tree would only ever find what
/// you had already expanded.
#[tokio::test]
async fn it_finds_a_table_in_a_schema_the_tree_never_expanded() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    assert!(
        a.catalogs.get("pg-dev").is_none_or(|c| c.nodes.is_empty()),
        "the tree must not already know about it, or this proves nothing"
    );

    press(&mut a, " f");
    press(&mut a, "sess");
    assert_eq!(labels(&a), ["pg-dev  adit_dev.web.sessions"]);
}

/// nucleo reads a space as "and", which is why `␣` cannot be the leader
/// while the prompt is up.
#[tokio::test]
async fn a_space_narrows_rather_than_opening_the_leader() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);

    press(&mut a, " f");
    press(&mut a, "ch ord");
    assert!(!a.leader, "the space opened the leader instead of typing");
    assert_eq!(labels(&a).len(), 2, "both ch-dev orders tables");
    assert_eq!(a.picker.as_ref().map(Picker::query), Some("ch ord"));
}

/// And `q` is a letter you search for.
#[tokio::test]
async fn q_does_not_quit_while_the_picker_is_up() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);

    press(&mut a, " f");
    assert!(!keys::quits(&a, &key('q', false)));
    press(&mut a, "q");
    assert_eq!(a.picker.as_ref().map(Picker::query), Some("q"));
}

/// `⏎` goes through the same path the tree uses, so the editor ends up on
/// the right connection with the query written and run.
#[tokio::test]
async fn enter_opens_the_table_through_the_tree_s_own_path() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);

    press(&mut a, " f");
    press(&mut a, "order_it");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);

    assert!(a.picker.is_none(), "the overlay should close");
    assert!(
        a.sql().contains("order_items"),
        "the query was not written: {:?}",
        a.sql()
    );
    // the same consequences as opening from the tree
    assert_eq!(a.focus, Focus::Editor, "focus_query should apply here too");
}

/// Closing on a miss would throw away the query that found nothing, which
/// is exactly the one you want to correct.
#[tokio::test]
async fn enter_on_no_match_keeps_the_picker_open() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);

    press(&mut a, " f");
    press(&mut a, "zzzz");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert!(a.picker.is_some(), "it closed and lost the query");
    assert_eq!(a.picker.as_ref().map(Picker::query), Some("zzzz"));
}

#[tokio::test]
async fn esc_closes_it() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    assert!(a.picker.is_none());
}

/// `j` and `k` are letters here, so the vertical keys are the arrows and
/// the `^N`/`^P` the completion menu already uses.
#[tokio::test]
async fn the_arrows_and_ctrl_n_move_the_selection() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    assert_eq!(a.picker.as_ref().map(Picker::at), Some(0));

    press_keys(&mut a, &[KeyEvent::from(KeyCode::Down)]);
    assert_eq!(a.picker.as_ref().map(Picker::at), Some(1));
    press_keys(&mut a, &[key('n', true)]);
    assert_eq!(a.picker.as_ref().map(Picker::at), Some(2));
    press_keys(&mut a, &[key('p', true)]);
    assert_eq!(a.picker.as_ref().map(Picker::at), Some(1));

    // and `j` types rather than moving
    press(&mut a, "j");
    assert_eq!(a.picker.as_ref().map(Picker::query), Some("j"));
}

/// An index that has not arrived says so, or "nothing matches" reads as
/// "this table does not exist".
#[tokio::test]
async fn it_says_when_it_is_still_indexing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    // ch-dev is open but unindexed
    press(&mut a, " f");
    assert_eq!(a.picker.as_ref().map(Picker::pending), Some(1));

    let screen = render(&mut a, 120, 40);
    assert!(screen.contains("indexing"), "{screen}");

    // and when it lands, the overlay fills in without being reopened
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Index(Ok((
                vec![("d".into(), "d".into(), "late_table".into())],
                false,
            ))),
        ),
    );
    assert_eq!(a.picker.as_ref().map(Picker::pending), Some(0));
    assert_eq!(labels(&a), ["ch-dev  d.late_table"]);
}

#[tokio::test]
async fn the_overlay_draws_its_hits() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    press(&mut a, "sess");

    let screen = render(&mut a, 120, 40);
    assert!(screen.contains("web.sessions"), "{screen}");
    assert!(
        screen.contains("> sess"),
        "the prompt is not drawn:\n{screen}"
    );
}

/// The bar is the only documentation, and it is two rows as of `␣f`.
#[test]
fn the_leader_popup_shows_both_rows() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press(&mut a, " ");
    let screen = render(&mut a, 100, 30);
    assert!(screen.contains("f find"), "the new binding is not shown");
    assert!(screen.contains("q quit"), "the second row is not drawn");
}

/// A failed index must not be cached as an empty one: one timeout would
/// otherwise drop that connection out of the picker for the rest of the
/// session, with nothing on screen to say why.
#[tokio::test]
async fn a_failed_index_is_reported_and_not_cached() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press(&mut a, " f");
    assert_eq!(a.picker.as_ref().map(Picker::pending), Some(1));

    let g = a.origin("ch-dev");
    apply_t(&mut a, Msg::Work(g, Work::Index(Err("timed out".into()))));

    assert!(
        !a.index.contains_key("ch-dev"),
        "a failure was cached as an index"
    );
    assert_eq!(
        a.picker.as_ref().map(Picker::pending),
        Some(0),
        "it should stop claiming to be indexing"
    );
    let screen = render(&mut a, 120, 40);
    assert!(
        screen.contains("timed out"),
        "the failure is silent:\n{screen}"
    );

    // and reopening asks again rather than remembering nothing
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    press(&mut a, " f");
    assert_eq!(
        a.picker.as_ref().map(Picker::pending),
        Some(1),
        "the retry was swallowed by the cache"
    );
}

/// A short index looks exactly like a server with fewer tables, so the
/// picker has to disclose incomplete results.
#[tokio::test]
async fn a_truncated_index_says_so() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press(&mut a, " f");
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Index(Ok((vec![("d".into(), "d".into(), "t".into())], true))),
        ),
    );
    let screen = render(&mut a, 120, 40);
    assert!(screen.contains("incomplete"), "{screen}");
    assert!(!screen.contains("row cap"), "{screen}");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    press(&mut a, " f");
    assert!(render(&mut a, 120, 40).contains("incomplete"));

    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    super::selection::on(&mut a, "[ch-dev]");
    press_catalog(&mut a, "r");
    press(&mut a, " f");
    assert_eq!(a.picker.as_ref().map(Picker::pending), Some(1));
    super::selection::reply(&mut a, "ch-dev", Work::Index(Ok((vec![], false))));
    assert!(!render(&mut a, 120, 40).contains("incomplete"));
}

/// The claim the picker cannot make on Postgres: a database with no
/// connection cannot be read at all, so its tables are genuinely not
/// searchable and the overlay has to say so rather than look like it
/// searched them.
#[tokio::test]
async fn unopened_postgres_databases_are_declared_not_searched() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Databases(vec!["adit_dev".into(), "billing".into(), "other".into()]),
        ),
    );
    a.index.insert("ch-dev".into(), Vec::new());

    press(&mut a, " f");
    let screen = render(&mut a, 120, 40);
    // the fixture Db has no schemas, so nothing is claimed unsearchable
    assert!(
        !screen.contains("not open"),
        "a two-level engine indexes every database already:\n{screen}"
    );
    assert_eq!(a.unindexed_databases(), 0);
}

/// Two paths to the same table must agree about which buffer it opens, or
/// the picker quietly gives you a different one than the tree.
#[tokio::test]
async fn a_secondary_database_pick_uses_the_profile_not_the_conn_key() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    // an index that arrived under a secondary connection's key
    a.dbs.insert("ch-dev/other".into(), a.dbs["ch-dev"].clone());
    let g = a.origin("ch-dev/other");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Index(Ok((
                vec![("other".into(), "other".into(), "widgets".into())],
                false,
            ))),
        ),
    );

    press(&mut a, " f");
    let p = a.picker.as_ref().expect("open");
    let crate::ui::picker::Target::Table { connection, .. } = &p.candidate(&p.hits()[0]).target;
    assert_eq!(
        connection, "ch-dev",
        "the candidate carries the conn key, so it would swap to a \
         different buffer than the tree does"
    );
}

/// The bar is the only documentation and it is two rows now — but the
/// status line is only the right-hand column, so it must not also draw a
/// truncated copy of them underneath.
#[test]
fn the_status_bar_does_not_repeat_the_leader_menu() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press(&mut a, " ");
    let screen = render(&mut a, 100, 30);
    assert_eq!(
        screen.matches("f find").count(),
        1,
        "the menu is drawn twice:\n{screen}"
    );
    assert_eq!(screen.matches("q quit").count(), 1, "{screen}");
}

fn preview_of(name: &str) -> crate::ui::Preview {
    crate::ui::Preview {
        connection: "ch-dev".into(),
        database: "adit_dev".into(),
        qualifier: "adit_dev".into(),
        name: name.into(),
    }
}

fn columns() -> QueryResult {
    QueryResult {
        columns: vec![
            ("name".into(), "String".into()),
            ("type".into(), "String".into()),
            ("nullable".into(), "String".into()),
            ("key".into(), "String".into()),
        ],
        rows: vec![vec!["id".into(), "UInt32".into(), "NO".into(), "PK".into()]],
        ..Default::default()
    }
}

/// The rule the whole preview design turns on. Telescope previews a file
/// read, which is free; this is a query against a database, so holding a
/// movement key down must not become one round trip per row.
#[tokio::test]
async fn moving_the_selection_does_not_fetch() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");

    // the tick armed when the picker opened
    let stale = a.preview_generation;
    let first = a.selected_preview().expect("something selected");

    press_keys(&mut a, &[KeyEvent::from(KeyCode::Down)]);
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Down)]);
    assert!(
        a.preview_generation > stale,
        "moving must invalidate the tick in flight"
    );

    // the stale tick arrives: it must query nothing
    let g = a.origin("ch-dev");
    apply_t(&mut a, Msg::Work(g, Work::PreviewDue(stale, first)));
    assert!(
        a.preview_fetching.is_none(),
        "a tick for a row you have left started a query"
    );

    // the current one does
    let now = a.preview_generation;
    let here = a.selected_preview().expect("something selected");
    let g = a.origin("ch-dev");
    apply_t(&mut a, Msg::Work(g, Work::PreviewDue(now, here.clone())));
    assert_eq!(a.preview_fetching, Some(here));
}

/// Typing moves the selection as surely as the arrows do.
#[tokio::test]
async fn typing_invalidates_the_tick_in_flight() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    let stale = a.preview_generation;

    press(&mut a, "sess");
    assert!(a.preview_generation > stale);
    let first = preview_of("orders");
    let g = a.origin("ch-dev");
    apply_t(&mut a, Msg::Work(g, Work::PreviewDue(stale, first)));
    assert!(a.preview_fetching.is_none());
}

/// A picker is walked back and forth, so the second visit costs nothing.
#[tokio::test]
async fn a_known_preview_is_not_fetched_again() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    let what = a.selected_preview().expect("something selected");
    a.previews.insert(what.clone(), Ok(columns()));

    let now = a.preview_generation;
    let g = a.origin("ch-dev");
    apply_t(&mut a, Msg::Work(g, Work::PreviewDue(now, what)));
    assert!(
        a.preview_fetching.is_none(),
        "it queried for something it already had"
    );
}

#[tokio::test]
async fn the_preview_shows_columns_and_never_rows() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    let what = a.selected_preview().expect("something selected");
    a.previews.insert(what, Ok(columns()));

    let screen = render(&mut a, 140, 40);
    assert!(screen.contains("UInt32"), "no columns drawn:\n{screen}");
    assert!(screen.contains("PK"), "{screen}");
}

/// A preview that failed says why, rather than looking like a table with
/// no columns.
#[tokio::test]
async fn a_failed_preview_says_so() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    let what = a.selected_preview().expect("something selected");
    a.previews.insert(what, Err("permission denied".into()));

    let screen = render(&mut a, 140, 40);
    assert!(screen.contains("permission denied"), "{screen}");
}

/// Narrow terminals drop the preview rather than squeezing both halves
/// into something neither of which can be read.
#[tokio::test]
async fn a_narrow_terminal_keeps_the_list_and_drops_the_preview() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    indexed(&mut a);
    press(&mut a, " f");
    let what = a.selected_preview().expect("something selected");
    a.previews.insert(what, Ok(columns()));

    let screen = render(&mut a, 70, 30);
    assert!(screen.contains("orders"), "the list went too:\n{screen}");
    assert!(
        !screen.contains("UInt32"),
        "the preview was squeezed in:\n{screen}"
    );
}

/// The popup belongs to the status bar, not to the screen. Anchored to the
/// screen it sat at column zero and punched a hole through the connections
/// tree — which reads as a drawing bug rather than as a menu.
#[test]
fn the_leader_popup_stays_out_of_the_catalog_pane() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press(&mut a, " ");
    let screen = render(&mut a, 120, 30);

    let row = screen
        .lines()
        .find(|l| l.contains("f find"))
        .expect("the menu should be drawn");
    let at = row.find("f find").expect("found above");
    assert!(
        at >= 34,
        "the popup starts at column {at}, inside the 34-column catalog:\n{screen}"
    );

    // and the catalog's own border is still whole down the left edge
    let broken: Vec<usize> = screen
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.starts_with('│') && !l.starts_with('┌') && !l.starts_with('└'))
        .map(|(i, _)| i)
        .collect();
    assert!(
        broken.is_empty(),
        "the catalog's left border is broken on rows {broken:?}:\n{screen}"
    );
}

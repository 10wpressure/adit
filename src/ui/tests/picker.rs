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
            Work::Index(vec![("d".into(), "d".into(), "late_table".into())]),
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

//! The `/` filter over the catalog tree.

use super::*;

/// `/` narrows the tree, and everything that acts on a row has to map back
/// through the filtered view — the drawn list and the tree are no longer
/// the same thing.
#[test]
fn the_filter_narrows_the_tree_and_the_cursor_follows() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Databases(vec![
                "analytics".into(),
                "billing".into(),
                "user_events".into(),
            ]),
        ),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
    // two connection rows — the other profile is listed too — plus
    // ch-dev's three databases
    assert_eq!(a.workspace.len(), 5);

    press_catalog(&mut a, "/ue");
    // the match, plus the connection it hangs from
    assert_eq!(a.workspace.len(), 2, "ue should find user_events");
    let row = a
        .workspace
        .rows()
        .iter()
        .find(|r| matches!(r.kind, crate::ui::workspace::RowKind::Node(_)))
        .expect("a match");
    let crate::ui::workspace::RowKind::Node(i) = row.kind else {
        unreachable!()
    };
    match &a.catalogs[&row.profile].nodes[i] {
        catalog::Node::Database { name, .. } => assert_eq!(name, "user_events"),
        other => panic!("expected a database, got {other:?}"),
    }

    press_catalog(&mut a, "\u{1b}");
    assert_eq!(a.workspace.len(), 5, "esc should clear it");
}
/// A filter over only the databases that happen to be expanded looks
/// authoritative and is not, so the title says how many were opened.
#[test]
fn the_filter_says_what_it_could_not_search() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["a".into(), "b".into(), "c".into()])),
    );
    a.workspace.expand("ch-dev");
    press_catalog(&mut a, "/x");
    let out = render(&mut a, 90, 20);
    assert!(
        out.contains("of 3 databases opened"),
        "no caveat in:\n{out}"
    );
}
/// Typing into the filter must not trigger the plain-key bindings.
#[test]
fn filter_text_does_not_reload_or_quit() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["reports".into()])),
    );

    press_catalog(&mut a, "/r");
    // `q` is a letter people search for; it must not quit while filtering
    assert!(!keys::quits(&a, &key('q', false)));
    press_catalog(&mut a, "e");
    assert_eq!(
        a.workspace.filter.as_ref().map(|f| f.query.clone()),
        Some("re".to_string()),
        "a plain key was eaten by a binding instead of the filter"
    );
}

/// Set up a ch-dev tree with one table, and put the cursor on it.
fn with_a_table(a: &mut App) {
    let g = a.origin("ch-dev");
    apply_t(a, Msg::Work(g, Work::Databases(vec!["adit_dev".into()])));
    let g = a.origin("ch-dev");
    apply_t(
        a,
        Msg::Work(
            g,
            Work::Tables(
                "adit_dev".into(),
                "adit_dev".into(),
                vec!["orders".into(), "order_items".into()],
            ),
        ),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
}

fn select_table(a: &mut App) {
    let at =
        a.workspace
            .rows()
            .iter()
            .position(|r| match r.kind {
                crate::ui::workspace::RowKind::Node(i) => {
                    matches!(a.catalogs[&r.profile].nodes[i], catalog::Node::Table { .. })
                }
                crate::ui::workspace::RowKind::Connection
                | crate::ui::workspace::RowKind::Group(_) => false,
            })
            .expect("a table row");
    a.workspace.state.select(Some(at));
}

/// The reported bug. Filtering and typing are two states, and conflating
/// them meant that once you had opened the table you searched for, `␣` was
/// still a character in the query — so the leader was unreachable and the
/// only way out, `Esc`, threw the narrowing away with it.
#[tokio::test]
async fn opening_a_table_hands_the_keys_back_but_keeps_the_narrowing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);

    press_catalog(&mut a, "/ord");
    select_table(&mut a);
    let narrowed = a.workspace.len();
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);

    assert!(
        a.workspace.filter.as_ref().is_some_and(|f| !f.typing),
        "the filter should be held, not typing and not gone"
    );
    assert_eq!(
        a.workspace.len(),
        narrowed,
        "the narrowing was thrown away with the keyboard"
    );

    // the whole point: the leader works again
    press(&mut a, " ");
    assert!(a.leader, "␣ was eaten by the filter");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Tab)]);
    assert_ne!(a.focus, Focus::Catalog, "␣⇥ did not move pane");
    assert_eq!(
        a.workspace.filter.as_ref().map(|f| f.query.clone()),
        Some("ord".into()),
        "the query text should survive the pane move"
    );
}

/// `q` is a letter people search for, so it must not quit while typing —
/// but once the filter is held it is a key again, not a character.
#[tokio::test]
async fn q_quits_again_once_the_filter_is_held() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);

    press_catalog(&mut a, "/ord");
    assert!(!keys::quits(&a, &key('q', false)), "q quit while typing");

    select_table(&mut a);
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert!(
        keys::quits(&a, &key('q', false)),
        "q is still being swallowed by a held filter"
    );
}

/// `/` on a held filter carries on with the query already there, rather
/// than making you retype what the title is still showing.
#[tokio::test]
async fn slash_resumes_a_held_filter_rather_than_clearing_it() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);

    press_catalog(&mut a, "/ord");
    select_table(&mut a);
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    // opening a table moves to the query pane, so getting back to the
    // tree is part of resuming the filter — and `␣h` only works at all
    // because the filter let go of the keyboard
    press(&mut a, " h");
    assert_eq!(a.focus, Focus::Catalog);

    press_catalog(&mut a, "/");
    assert!(a.workspace.filter.as_ref().is_some_and(|f| f.typing));
    press_catalog(&mut a, "e");
    assert_eq!(
        a.workspace.filter.as_ref().map(|f| f.query.clone()),
        Some("orde".into()),
        "`/` restarted the query instead of resuming it"
    );
}

/// `Esc` is still the one key that clears, from either state.
#[tokio::test]
async fn esc_clears_a_held_filter() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);

    press_catalog(&mut a, "/ord");
    select_table(&mut a);
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    press(&mut a, " h");

    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    assert!(a.workspace.filter.is_none(), "esc did not clear");
}

/// Expanding a schema or a connection is still browsing, and browsing is
/// when you want to carry on narrowing.
#[test]
fn expanding_a_connection_does_not_hold_the_filter() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);

    press_catalog(&mut a, "/ord");
    a.workspace.state.select(Some(0));
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert!(
        a.workspace.filter.as_ref().is_some_and(|f| f.typing),
        "a connection row should not hold the filter"
    );
}

/// The title is the only thing that says where typing goes.
#[tokio::test]
async fn the_title_shows_a_cursor_only_while_the_filter_takes_keys() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);

    press_catalog(&mut a, "/ord");
    assert!(render(&mut a, 90, 20).contains("/ord▏"), "no cursor shown");

    select_table(&mut a);
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    let held = render(&mut a, 90, 20);
    assert!(held.contains("/ord"), "the query vanished from the title");
    assert!(
        !held.contains("/ord▏"),
        "a held filter still shows a cursor"
    );
}

/// `⏎` on a table writes a query and runs it, and what you want next is
/// almost always to edit it. The pane that just changed should be the pane
/// you are in.
#[tokio::test]
async fn opening_a_table_goes_to_the_query_pane() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);
    select_table(&mut a);

    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert_eq!(a.focus, Focus::Editor);
}

/// Off restores the old behaviour, asserted rather than assumed — the
/// flag is only worth having if it is read.
#[tokio::test]
async fn focus_query_off_leaves_you_in_the_tree() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.focus_query = false;
    with_a_table(&mut a);
    select_table(&mut a);

    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert_eq!(a.focus, Focus::Catalog);
}

/// Expanding a database or a schema does not fill the editor, so it must
/// not move focus either way: you are still browsing, and being thrown
/// into an unchanged query pane mid-browse is worse than the problem the
/// setting fixes.
#[tokio::test]
async fn expanding_a_node_never_moves_focus() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    with_a_table(&mut a);

    // the connection row, then the database row
    a.workspace.state.select(Some(0));
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert_eq!(a.focus, Focus::Catalog, "a connection row moved focus");

    let db_row =
        a.workspace
            .rows()
            .iter()
            .position(|r| match r.kind {
                crate::ui::workspace::RowKind::Node(i) => matches!(
                    a.catalogs[&r.profile].nodes[i],
                    catalog::Node::Database { .. }
                ),
                crate::ui::workspace::RowKind::Connection
                | crate::ui::workspace::RowKind::Group(_) => false,
            })
            .expect("a database row");
    a.workspace.state.select(Some(db_row));
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert_eq!(a.focus, Focus::Catalog, "a database row moved focus");
}

/// What a row is, drawn beside its name: a view and a table read the
/// same until one of them refuses an `UPDATE`.
#[test]
fn the_tree_marks_views_and_partitioned_tables() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Databases(vec!["adit_dev".into()])),
    );
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Tables(
                "adit_dev".into(),
                "adit_dev".into(),
                vec![
                    "orders".into(),
                    crate::db::Relation {
                        name: "recent_orders".into(),
                        kind: crate::db::Kind::View,
                        readable: true,
                    },
                    crate::db::Relation {
                        name: "events".into(),
                        kind: crate::db::Kind::Partitioned { parts: 12 },
                        readable: true,
                    },
                ],
            ),
        ),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();

    let screen = render(&mut a, 100, 20);
    assert!(screen.contains("recent_orders  view"), "{screen}");
    assert!(screen.contains("events  12 parts"), "{screen}");
    // a plain table carries nothing
    let orders = screen
        .lines()
        .find(|l| l.contains("orders") && !l.contains("recent"))
        .unwrap_or("");
    assert!(
        !orders.contains("view") && !orders.contains("parts"),
        "{orders}"
    );

    // and narrow terminals still draw rather than panic
    for (w, h) in [(40, 12), (20, 8), (12, 5)] {
        render(&mut a, w, h);
    }
}

/// A schema or table this role cannot read is drawn closed, before anyone
/// sends a query to find out. The case from use: a table without `SELECT`
/// listed like any other, and the only sign was the query failing.
#[test]
fn the_tree_marks_what_this_role_cannot_read() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Databases(vec!["adit_dev".into()])),
    );
    apply_t(
        &mut a,
        Msg::Work(
            g.clone(),
            Work::Schemas(
                "adit_dev".into(),
                vec![
                    "public".into(),
                    crate::db::Schema {
                        name: "audit".into(),
                        readable: false,
                    },
                ],
            ),
        ),
    );
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Tables(
                "adit_dev".into(),
                "public".into(),
                vec![
                    "orders".into(),
                    crate::db::Relation {
                        name: "efx_mappings".into(),
                        kind: crate::db::Kind::Table,
                        readable: false,
                    },
                ],
            ),
        ),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();

    let screen = render(&mut a, 100, 20);
    assert!(screen.contains("audit  no access"), "{screen}");
    assert!(screen.contains("efx_mappings  no access"), "{screen}");
    let orders = screen.lines().find(|l| l.contains(" orders")).unwrap_or("");
    assert!(!orders.contains("no access"), "{orders}");
}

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
    assert_eq!(a.catalog_mut().visible_len(), 3);

    press_catalog(&mut a, "/ue");
    assert_eq!(
        a.catalog_mut().visible_len(),
        1,
        "ue should find user_events"
    );
    // the cursor indexes the filtered view; the node it points at is the
    // one in the tree, not the first row of it
    let picked = a.catalog_mut().selected_node().expect("a match");
    match &a.catalog_mut().nodes[picked] {
        catalog::Node::Database { name, .. } => assert_eq!(name, "user_events"),
        catalog::Node::Table { .. } => panic!("expected a database"),
    }

    press_catalog(&mut a, "\u{1b}");
    assert_eq!(a.catalog_mut().visible_len(), 3, "esc should clear it");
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
        a.catalog_mut().filter.as_ref().map(|f| f.query.clone()),
        Some("re".to_string()),
        "a plain key was eaten by a binding instead of the filter"
    );
}

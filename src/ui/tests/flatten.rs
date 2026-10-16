//! A database whose only schema is `public` draws its tables directly.
//!
//! Only the drawing changes. The schema node stays in the catalog, so a
//! table's qualifier, its SQL, completion and every lookup by
//! `(database, qualifier)` are what they were.

use super::*;
use crate::ui::catalog::Node;
use crate::ui::workspace::RowKind;

/// `adit_dev` with these schemas, and a second database beside it.
fn listed(schemas: &[&str]) -> App {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["adit_dev".into(), "other".into()])),
    );
    a.workspace.expand("ch-dev");
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Schemas(
                "adit_dev".into(),
                schemas.iter().map(|s| (*s).into()).collect(),
            ),
        ),
    );
    a
}

fn tables(a: &mut App, schema: &str, names: &[&str]) {
    let g = a.origin("ch-dev");
    apply_t(
        a,
        Msg::Work(
            g,
            Work::Tables(
                "adit_dev".into(),
                schema.into(),
                names.iter().map(|n| (*n).into()).collect(),
            ),
        ),
    );
    a.rebuild_workspace();
}

/// What each node row is, as `kind:name`, in drawn order.
fn drawn(a: &App) -> Vec<String> {
    let cat = &a.catalogs["ch-dev"];
    a.workspace
        .rows()
        .iter()
        .filter_map(|r| match r.kind {
            RowKind::Node(i) => Some(match &cat.nodes[i] {
                Node::Database { name, .. } => format!("db:{name}"),
                Node::Schema { name, .. } => format!("schema:{name}"),
                Node::Table { name, .. } => format!("table:{name}"),
            }),
            _ => None,
        })
        .collect()
}

/// How far right `word` starts on screen, relative to `anchor`.
fn indent_of(a: &mut App, word: &str, anchor: &str) -> usize {
    let screen = render(a, 100, 30);
    let col = |w: &str| {
        screen
            .lines()
            .find_map(|l| l.find(w).map(|b| l[..b].chars().count()))
            .unwrap_or_else(|| panic!("{w} is not on screen:\n{screen}"))
    };
    col(word) - col(anchor)
}

#[tokio::test]
async fn a_lone_public_is_left_out_and_its_tables_move_up_a_level() {
    let mut a = listed(&["public"]);
    tables(&mut a, "public", &["orders", "users"]);
    assert_eq!(
        drawn(&a),
        ["db:adit_dev", "table:orders", "table:users", "db:other"]
    );
    // where a schema row would have been: two in from the database's
    // name, as a two-level engine's tables are, not four
    assert_eq!(indent_of(&mut a, "orders", "adit_dev"), 3);

    // and the model under it is untouched
    let cat = a.catalog_of("ch-dev");
    assert!(cat.position_of("adit_dev", "public").is_some());
    assert_eq!(
        cat.tables_visible(None)["public"],
        ["orders", "users"],
        "completion keys on the schema still"
    );
}

#[tokio::test]
async fn a_lifted_table_still_opens_as_schema_dot_table() {
    let mut a = listed(&["public"]);
    tables(&mut a, "public", &["orders"]);
    let row = a
        .workspace
        .rows()
        .iter()
        .position(|r| matches!(r.kind, RowKind::Node(i) if matches!(&a.catalogs["ch-dev"].nodes[i], Node::Table { .. })))
        .expect("a table row");
    a.workspace.state.select(Some(row));
    press_catalog(&mut a, "\r");
    assert!(
        a.sql().contains("`public`.`orders`"),
        "the qualifier changed: {}",
        a.sql()
    );
}

/// Two schemas, or one with another name: the level says something there.
#[tokio::test]
async fn any_other_shape_keeps_the_schema_level() {
    let mut a = listed(&["public", "reporting"]);
    tables(&mut a, "public", &["orders"]);
    assert_eq!(
        drawn(&a),
        [
            "db:adit_dev",
            "schema:public",
            "table:orders",
            "schema:reporting",
            "db:other"
        ]
    );
    assert_eq!(indent_of(&mut a, "orders", "adit_dev"), 5);

    let mut a = listed(&["app"]);
    tables(&mut a, "app", &["orders"]);
    assert_eq!(
        drawn(&a),
        ["db:adit_dev", "schema:app", "table:orders", "db:other"]
    );
}

/// Until its tables are in, the row stays: it is what says they are
/// loading. And a schema created later brings the level back.
#[tokio::test]
async fn the_row_shows_while_loading_and_comes_back_with_a_second_schema() {
    let mut a = listed(&["public"]);
    a.rebuild_workspace();
    assert_eq!(drawn(&a), ["db:adit_dev", "schema:public", "db:other"]);

    tables(&mut a, "public", &["orders"]);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Schemas("adit_dev".into(), vec!["public".into(), "new".into()]),
        ),
    );
    a.rebuild_workspace();
    assert_eq!(
        drawn(&a),
        [
            "db:adit_dev",
            "schema:public",
            "table:orders",
            "schema:new",
            "db:other"
        ]
    );
}

/// With the tables already known, the schema reply opens `public` itself:
/// nobody has to press ⏎ on a row they cannot see.
#[tokio::test]
async fn known_tables_open_with_the_database() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.catalog_of("ch-dev")
        .tables
        .insert(("adit_dev".into(), "public".into()), vec!["orders".into()]);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["adit_dev".into()])),
    );
    a.workspace.expand("ch-dev");
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Schemas("adit_dev".into(), vec!["public".into()])),
    );
    a.rebuild_workspace();
    assert_eq!(drawn(&a), ["db:adit_dev", "table:orders"]);

    // closed and opened again, from what is known, the same
    let row = a
        .workspace
        .rows()
        .iter()
        .position(|r| matches!(r.kind, RowKind::Node(0)))
        .expect("the database row");
    a.workspace.state.select(Some(row));
    press_catalog(&mut a, "\r");
    assert_eq!(drawn(&a), ["db:adit_dev"], "it did not close");
    press_catalog(&mut a, "\r");
    assert_eq!(drawn(&a), ["db:adit_dev", "table:orders"], "reopened");
}

/// A `public` someone hid with `-` keeps its row under `H`, so it can be
/// put back.
#[tokio::test]
async fn a_hidden_public_is_not_lifted() {
    let mut a = listed(&["public"]);
    tables(&mut a, "public", &["orders"]);
    a.marks
        .toggle(
            crate::ui::marks::Mark::Hidden,
            "ch-dev",
            &["adit_dev".into(), "public".into()],
        )
        .expect("an in-memory mark");
    a.workspace.show_hidden = true;
    a.rebuild_workspace();
    assert_eq!(
        drawn(&a),
        ["db:adit_dev", "schema:public", "table:orders", "db:other"]
    );
}

/// Tables drawn from the disk cache say `cached` on the row they hang
/// from. With that row left out, the database says it for them.
#[tokio::test]
async fn the_database_says_cached_for_a_lifted_public() {
    let mut a = listed(&["public"]);
    tables(&mut a, "public", &["orders"]);
    let line = |a: &mut App| {
        render(a, 100, 30)
            .lines()
            .find(|l| l.contains("adit_dev"))
            .expect("the database row")
            .to_owned()
    };
    assert!(!line(&mut a).contains("cached"), "{}", line(&mut a));
    a.catalog_of("ch-dev")
        .stale
        .insert(vec!["adit_dev".into(), "public".into()]);
    assert!(line(&mut a).contains("cached"), "{}", line(&mut a));
}

/// The `/` filter works on the drawn rows, so the schema left out stays
/// out and the table it finds is still drawn lifted.
#[tokio::test]
async fn the_filter_finds_a_lifted_table_without_bringing_public_back() {
    let mut a = listed(&["public"]);
    tables(&mut a, "public", &["orders", "users"]);
    press_catalog(&mut a, "/ord");
    assert_eq!(drawn(&a), ["table:orders"]);
    assert!(
        a.workspace
            .rows()
            .iter()
            .any(|r| r.lifted && matches!(r.kind, RowKind::Node(_))),
        "the match lost its place in the tree"
    );
}

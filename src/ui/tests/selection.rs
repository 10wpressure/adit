//! The tree cursor stays on the row it is on while the list changes under
//! it.
//!
//! The list is rebuilt every frame, and a background reply can add or take
//! rows above the cursor. Holding on to the row's number moved the cursor
//! to whatever slid into that place, and `⏎`, `e`, `x` and `dd` then acted
//! on a connection nobody had pointed at.

use super::*;
use crate::ui::workspace::RowKind;

/// What the cursor is on, by name: `[profile]` for a connection, the node's
/// key for a node, `<group>` for a heading.
pub(super) fn under_cursor(a: &App) -> String {
    let row = a.workspace.row().expect("a row under the cursor");
    match row.kind {
        RowKind::Group(ref g) => format!("<{g}>"),
        RowKind::Connection => format!("[{}]", row.profile),
        RowKind::Node(i) => format!(
            "{}:{}",
            row.profile,
            a.catalogs[&row.profile].nodes[i].key().join(".")
        ),
    }
}

pub(super) fn on(a: &mut App, what: &str) {
    for at in 0..a.workspace.len() {
        a.workspace.state.select(Some(at));
        if under_cursor(a) == what {
            return;
        }
    }
    panic!("{what} is not in the tree");
}

pub(super) fn reply(a: &mut App, profile: &str, work: Work) {
    let g = a.origin(profile);
    apply_t(a, Msg::Work(g, work));
    a.rebuild_workspace();
}

fn databases(names: &[&str]) -> Work {
    Work::Databases(names.iter().map(|n| (*n).to_string()).collect())
}

fn tables(database: &str, names: &[&str]) -> Work {
    Work::Tables(
        database.into(),
        database.into(),
        names.iter().map(|n| (*n).into()).collect(),
    )
}

/// The reproduction: ch-dev is expanded and still listing, the cursor is on
/// pg-prod below it, and the listing lands.
#[test]
fn a_reply_above_the_cursor_does_not_move_it_to_another_connection() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
    on(&mut a, "[pg-prod]");

    reply(&mut a, "ch-dev", databases(&["alpha", "beta"]));

    assert_eq!(under_cursor(&a), "[pg-prod]");
    assert_eq!(
        a.active, "ch-dev",
        "the cursor is not the active connection"
    );
    // and what acts on the row acts on that one: `x` on ch-dev's row
    // would have closed ch-dev
    press_catalog(&mut a, "x");
    assert!(a.dbs.contains_key("ch-dev"), "{}", a.status);
    assert!(a.status.contains("pg-prod is not open"), "{}", a.status);
}

#[test]
fn rows_taken_away_above_the_cursor_do_not_move_it() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    // a row after pg-prod, so clamping the old number cannot land on it
    a.profiles.push(profile("sqlite-dev", None));
    a.workspace.expand("ch-dev");
    reply(&mut a, "ch-dev", databases(&["alpha", "beta", "gamma"]));
    on(&mut a, "[pg-prod]");

    reply(&mut a, "ch-dev", databases(&["alpha"]));

    assert_eq!(under_cursor(&a), "[pg-prod]");
}

/// ch-dev expanded on alpha, beta and gamma, beta holding two tables.
fn tree() -> App {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.workspace.expand("ch-dev");
    reply(&mut a, "ch-dev", databases(&["alpha", "beta", "gamma"]));
    reply(&mut a, "ch-dev", tables("beta", &["b_one", "b_two"]));
    a
}

/// A row the filter found is the row you wanted; clearing the filter must
/// not hand you whatever has its number in the whole tree.
#[test]
fn esc_on_a_filter_keeps_the_row_it_found() {
    let mut a = tree();
    press_catalog(&mut a, "/gam");
    press_keys(&mut a, &[KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)]);
    assert_eq!(under_cursor(&a), "ch-dev:gamma");

    press_catalog(&mut a, "\u{1b}");

    assert!(a.workspace.filter.is_none());
    assert_eq!(under_cursor(&a), "ch-dev:gamma");
}

/// A filter can keep a database's tables and leave the database out; the
/// cursor goes down to them rather than up to the connection.
#[test]
fn a_filter_that_drops_the_row_keeps_the_cursor_on_what_it_kept_below() {
    let mut a = tree();
    on(&mut a, "ch-dev:beta");

    a.workspace.filter = Some(crate::ui::filter::Filter::default());
    for c in "b_two".chars() {
        a.workspace.filter.as_mut().expect("a filter").push(c);
    }
    a.rebuild_workspace();

    assert_eq!(under_cursor(&a), "ch-dev:beta.b_two");
}

#[test]
fn a_favourite_takes_the_cursor_with_it() {
    let mut a = tree();
    on(&mut a, "ch-dev:gamma");
    press_catalog(&mut a, "m");
    assert_eq!(
        a.workspace.rows()[1].id,
        a.workspace.row().expect("a row").id,
        "gamma should be first in its level"
    );
    assert_eq!(under_cursor(&a), "ch-dev:gamma");
}

/// So `-` pressed down a list hides one row after another.
#[test]
fn hiding_a_row_moves_the_cursor_to_the_next_one() {
    let mut a = tree();
    on(&mut a, "ch-dev:beta");
    press_catalog(&mut a, "-");
    assert_eq!(under_cursor(&a), "ch-dev:gamma", "past beta's tables");

    // and the last one in its level hands it back up the list
    press_catalog(&mut a, "-");
    assert_eq!(under_cursor(&a), "ch-dev:alpha");
}

/// A closed lone `public` is drawn, and its tables arriving take its row
/// away: the cursor goes to the first of them, where it was drawn.
#[tokio::test]
async fn a_schema_its_tables_replace_hands_the_cursor_to_the_first() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.workspace.expand("ch-dev");
    reply(&mut a, "ch-dev", databases(&["adit_dev", "other"]));
    reply(
        &mut a,
        "ch-dev",
        Work::Schemas("adit_dev".into(), vec!["public".into()]),
    );
    on(&mut a, "ch-dev:adit_dev.public");

    reply(
        &mut a,
        "ch-dev",
        Work::Tables(
            "adit_dev".into(),
            "public".into(),
            vec!["orders".into(), "users".into()],
        ),
    );

    assert_eq!(under_cursor(&a), "ch-dev:adit_dev.public.orders");
}

#[test]
fn a_table_that_is_gone_hands_the_cursor_to_a_sibling_then_its_database() {
    let mut a = tree();
    on(&mut a, "ch-dev:beta.b_two");

    reply(&mut a, "ch-dev", tables("beta", &["b_one"]));
    assert_eq!(under_cursor(&a), "ch-dev:beta.b_one");

    reply(&mut a, "ch-dev", tables("beta", &[]));
    assert_eq!(under_cursor(&a), "ch-dev:beta");
}

fn profile(name: &str, group: Option<&str>) -> crate::conn::ProfileRow {
    crate::conn::ProfileRow {
        name: name.into(),
        production: false,
        target: String::new(),
        group: group.map(|g| crate::conn::GroupRow {
            name: g.into(),
            rank: usize::from(g != "dev"),
            production: false,
            read_only: false,
        }),
    }
}

/// A profile taken out of the config by a reload, or by `E`, goes to the
/// one beside it in its group, not to the next group's heading that slid
/// into its place.
#[test]
fn a_connection_that_is_gone_hands_the_cursor_to_its_neighbour() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.profiles = vec![
        profile("ch-dev", Some("dev")),
        profile("pg-dev", Some("dev")),
        profile("pg-prod", Some("prod")),
    ];
    a.rebuild_workspace();
    on(&mut a, "[pg-dev]");

    a.profiles.retain(|p| p.name != "pg-dev");
    a.rebuild_workspace();

    assert_eq!(under_cursor(&a), "[ch-dev]");
}

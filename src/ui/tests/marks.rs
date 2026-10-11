//! `-`, `m` and `H` in the tree, through the real key path.

use super::*;

/// ch-dev expanded with three databases, the second holding two tables,
/// and the cursor on the database called `name`.
fn tree(a: &mut App) {
    let g = a.origin("ch-dev");
    apply_t(
        a,
        Msg::Work(
            g.clone(),
            Work::Databases(vec!["alpha".into(), "beta".into(), "gamma".into()]),
        ),
    );
    apply_t(
        a,
        Msg::Work(
            g,
            Work::Tables(
                "beta".into(),
                "beta".into(),
                vec!["b_one".into(), "b_two".into()],
            ),
        ),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
}

fn on(a: &mut App, name: &str) {
    let at =
        a.workspace
            .rows()
            .iter()
            .position(|r| match r.kind {
                crate::ui::workspace::RowKind::Node(i) => a.catalogs[&r.profile].nodes[i]
                    .key()
                    .last()
                    .is_some_and(|n| n == name),
                crate::ui::workspace::RowKind::Connection
                | crate::ui::workspace::RowKind::Group(_) => false,
            })
            .unwrap_or_else(|| panic!("{name} is not in the tree"));
    a.workspace.state.select(Some(at));
}

/// The names of ch-dev's rows, in drawn order.
fn drawn(a: &App) -> Vec<String> {
    a.workspace
        .rows()
        .iter()
        .filter(|r| r.profile == "ch-dev")
        .filter_map(|r| match r.kind {
            crate::ui::workspace::RowKind::Node(i) => {
                a.catalogs[&r.profile].nodes[i].key().last().cloned()
            }
            crate::ui::workspace::RowKind::Connection | crate::ui::workspace::RowKind::Group(_) => {
                None
            }
        })
        .collect()
}

#[test]
fn minus_hides_a_database_and_everything_under_it() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    tree(&mut a);
    on(&mut a, "beta");
    press_catalog(&mut a, "-");
    assert_eq!(
        drawn(&a),
        ["alpha", "gamma"],
        "beta and its tables should go"
    );
    assert!(a.status.contains("H shows hidden"), "{}", a.status);
}

/// `H` is how a hidden row is found again, and `-` on it puts it back.
#[test]
fn h_shows_hidden_rows_so_one_can_be_put_back() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    tree(&mut a);
    on(&mut a, "beta");
    press_catalog(&mut a, "-");

    press_catalog(&mut a, "H");
    assert_eq!(drawn(&a), ["alpha", "beta", "b_one", "b_two", "gamma"]);
    let screen = render(&mut a, 100, 20);
    assert!(screen.contains("beta  hidden"), "{screen}");

    on(&mut a, "beta");
    press_catalog(&mut a, "-");
    press_catalog(&mut a, "H");
    assert_eq!(
        drawn(&a),
        ["alpha", "beta", "b_one", "b_two", "gamma"],
        "unhidden, it stays when hidden rows are hidden again"
    );
}

/// A favourite comes first in its level and brings its subtree with it;
/// the rest keep their order.
#[test]
fn m_puts_a_favourite_first_with_its_children() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    tree(&mut a);
    on(&mut a, "gamma");
    press_catalog(&mut a, "m");
    assert_eq!(drawn(&a), ["gamma", "alpha", "beta", "b_one", "b_two"]);

    on(&mut a, "b_two");
    press_catalog(&mut a, "m");
    assert_eq!(
        drawn(&a),
        ["gamma", "alpha", "beta", "b_two", "b_one"],
        "a favourite table rises within its database, not above it"
    );
    assert!(render(&mut a, 100, 20).contains("gamma  ★"));

    // and ⏎ on a reordered row still acts on the node it shows
    on(&mut a, "gamma");
    let row = a.workspace.row().expect("a row").clone();
    let crate::ui::workspace::RowKind::Node(i) = row.kind else {
        panic!("not a node")
    };
    assert_eq!(a.catalogs["ch-dev"].nodes[i].key(), ["gamma"]);
}

#[test]
fn a_connection_row_cannot_be_marked() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    tree(&mut a);
    a.workspace.state.select(Some(0));
    press_catalog(&mut a, "-");
    assert!(a.status.contains("cannot be hidden"), "{}", a.status);
}

/// Hidden means not drawn in the tree, nothing more: the picker reads the
/// index, and still offers what the tree has stopped showing.
#[tokio::test]
async fn the_picker_still_finds_a_hidden_table() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    tree(&mut a);
    a.index.insert(
        "ch-dev".into(),
        vec![("beta".into(), "beta".into(), "b_one".into())],
    );
    on(&mut a, "beta");
    press_catalog(&mut a, "-");
    assert!(!drawn(&a).contains(&"b_one".to_string()));

    press(&mut a, " f");
    let p = a.picker.as_ref().expect("the picker should be open");
    let found: Vec<&str> = p
        .hits()
        .iter()
        .map(|h| p.candidate(h).label.as_str())
        .collect();
    assert!(found.iter().any(|l| l.contains("b_one")), "{found:?}");
}

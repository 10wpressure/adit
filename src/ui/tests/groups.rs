//! `[groups]` in the tree, through the real draw and key paths.

use super::*;
use crate::conn::GroupRow;

fn group(name: &str, rank: usize, read_only: bool, production: bool) -> GroupRow {
    GroupRow {
        name: name.into(),
        rank,
        production,
        read_only,
    }
}

/// prod (read-only, production) before dev by `group_order`, and one
/// connection in no group, which comes last.
fn grouped(a: &mut App) {
    let row = |name: &str, g: Option<GroupRow>| ProfileRow {
        name: name.into(),
        production: g.as_ref().is_some_and(|g| g.production),
        target: String::new(),
        group: g,
    };
    a.profiles = vec![
        row("ch-dev", Some(group("dev", 1, false, false))),
        row("orders-live", Some(group("prod", 0, true, true))),
        row("scratch", None),
        row("users-live", Some(group("prod", 0, true, true))),
    ];
    a.rebuild_workspace();
}

fn shape(a: &App) -> Vec<String> {
    a.workspace
        .rows()
        .iter()
        .map(|r| match &r.kind {
            crate::ui::workspace::RowKind::Group(g) => format!("<{g}>"),
            crate::ui::workspace::RowKind::Connection if r.group.is_some() => {
                format!("  {}", r.profile)
            }
            crate::ui::workspace::RowKind::Connection => r.profile.clone(),
            crate::ui::workspace::RowKind::Node(_) => "node".into(),
        })
        .collect()
}

#[test]
fn groups_are_headings_in_their_order_and_the_rest_come_last() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    grouped(&mut a);
    assert_eq!(
        shape(&a),
        [
            "<prod>",
            "  orders-live",
            "  users-live",
            "<dev>",
            "  ch-dev",
            "scratch"
        ]
    );
    let screen = render(&mut a, 80, 16);
    let prod = screen.lines().find(|l| l.contains("▾ prod")).unwrap_or("");
    assert!(
        prod.contains('2') && prod.contains("ro") && prod.contains("prod"),
        "{prod}"
    );
    assert!(
        screen.contains("    orders-live") || screen.contains("  · orders-live"),
        "members are set in:\n{screen}"
    );
}

/// ⏎ on a heading folds it, and nothing is opened by it.
#[test]
fn enter_on_a_heading_folds_it() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    grouped(&mut a);
    a.workspace.state.select(Some(0));
    press_catalog(&mut a, "\r");
    assert_eq!(shape(&a), ["<prod>", "<dev>", "  ch-dev", "scratch"]);
    assert!(render(&mut a, 80, 16).contains("▸ prod"));
    press_catalog(&mut a, "\r");
    assert_eq!(shape(&a).len(), 6, "a second ⏎ unfolds it");
}

/// The group's name is part of what a connection matches, so typing it
/// finds everything in the group, under its heading.
#[test]
fn filtering_by_group_name_keeps_the_heading_and_its_members() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    grouped(&mut a);
    press_catalog(&mut a, "/prod");
    assert_eq!(shape(&a), ["<prod>", "  orders-live", "  users-live"]);
}

/// ␣r cannot loosen a read-only group, and says why rather than reopening
/// a connection that would only come back read-only.
#[tokio::test]
async fn space_r_will_not_loosen_a_read_only_group() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    grouped(&mut a);
    a.active = "orders-live".into();
    a.access = Access::ReadOnly;
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    request_access(&mut a, &reg, &tx, Access::ReadWrite);
    assert!(a.status.contains("read-only group prod"), "{}", a.status);
    assert!(a.confirm.is_none(), "it asked instead of refusing");
}

#[test]
fn picker_labels_carry_the_group() {
    let c = crate::ui::picker::Candidate::table("orders-live", "app", "public", "orders")
        .in_group(Some("prod"));
    assert!(c.label.starts_with("prod/orders-live"), "{}", c.label);
}

/// A scope you forget you are in is the failure, so it is on the status
/// bar for as long as it holds.
#[test]
fn the_status_bar_says_what_the_run_is_limited_to() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.scope = vec!["demo".into(), "dev".into()];
    assert!(render(&mut a, 120, 16).contains("demo+dev only"));
    a.scope.clear();
    assert!(!render(&mut a, 120, 16).contains(" only "));
}

/// Inside `-g dev`, a new profile starts in dev — or it would leave the
/// session the moment it was saved.
#[test]
fn a_new_profile_starts_in_the_scope() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.scope = vec!["dev".into()];
    press_catalog(&mut a, "a");
    assert_eq!(a.form.as_ref().map(|f| f.draft.group.as_str()), Some("dev"));
}

/// A profile edited out of the group leaves the session, and says so.
#[test]
fn a_profile_moved_out_of_the_scope_says_where_it_went() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    grouped(&mut a);
    a.scope = vec!["prod".into()];
    let rows: Vec<ProfileRow> = a
        .profiles
        .iter()
        .filter(|p| p.name != "users-live")
        .cloned()
        .collect();
    let g = a.origin("ch-dev");
    apply_t(&mut a, Msg::Work(g, Work::Profiles(rows)));
    assert!(
        a.status
            .contains("users-live left this session: no longer in prod"),
        "{}",
        a.status
    );
}

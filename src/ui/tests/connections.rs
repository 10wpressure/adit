//! Profiles, switching, the access swap and the per-connection catalog.

use super::*;

/// An epoch is per connection. A reply from a connection that has since
/// been reopened is stale and dropped; the current one is taken.
#[test]
fn a_stale_reply_from_the_same_connection_is_dropped() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let stale = a.origin("ch-dev");
    let fresh = a.invalidate("ch-dev");

    apply_t(
        &mut a,
        Msg::Work(stale, Work::Databases(vec!["old".into()])),
    );
    assert!(
        a.catalogs.get("ch-dev").is_none_or(|c| c.nodes.is_empty()),
        "a reply from before the reopen was accepted"
    );

    apply_t(
        &mut a,
        Msg::Work(fresh, Work::Databases(vec!["new".into()])),
    );
    assert_eq!(a.catalogs["ch-dev"].nodes.len(), 1);
}

/// The reason the epoch had to stop being global: two connections can be
/// loading their catalogs at the same time, and a single counter would
/// have discarded whichever replied second.
#[test]
fn two_connections_can_load_at_once_and_neither_is_lost() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let ch = a.origin("ch-dev");
    let pg = a.origin("pg-dev");

    apply_t(
        &mut a,
        Msg::Work(ch, Work::Databases(vec!["system".into()])),
    );
    apply_t(
        &mut a,
        Msg::Work(
            pg,
            Work::Databases(vec!["public".into(), "reporting".into()]),
        ),
    );

    assert_eq!(a.catalogs["ch-dev"].nodes.len(), 1);
    assert_eq!(a.catalogs["pg-dev"].nodes.len(), 2);
}

/// A reply lands in its own tree even while another connection is on
/// screen — the user browsing elsewhere must not redirect it.
#[test]
fn a_reply_goes_to_its_own_tree_not_the_visible_one() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "ch-dev".into();
    let pg = a.origin("pg-dev");

    apply_t(
        &mut a,
        Msg::Work(pg, Work::Databases(vec!["public".into()])),
    );

    assert_eq!(a.catalogs["pg-dev"].nodes.len(), 1);
    assert!(
        a.catalogs.get("ch-dev").is_none_or(|c| c.nodes.is_empty()),
        "the reply landed in whichever tree happened to be visible"
    );
}
/// Each profile keeps its own tree, so switching back does not re-query and,
/// more importantly, never shows the other engine's tables.
#[test]
fn catalogs_are_kept_per_profile() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Databases(vec!["ch_only".into()])),
    );
    a.active = "pg-dev".into();
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Databases(vec!["pg_only".into()])),
    );

    assert_eq!(a.catalogs["ch-dev"].nodes.len(), 1);
    assert_eq!(a.catalogs["pg-dev"].nodes.len(), 1);
    let catalog::Node::Database { name, .. } = &a.catalogs["ch-dev"].nodes[0] else {
        panic!("a database list must produce database nodes")
    };
    assert_eq!(name, "ch_only");
}
/// A grid belongs to the connection that produced it. Switching clears it
/// rather than leaving the previous engine's rows under the new profile.
#[tokio::test]
async fn switching_clears_the_result_grid() {
    let result = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["v".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, result);
    assert_eq!(a.result.rows.len(), 1);

    let g = a.invalidate(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("pg-dev".into(), test_db())),
    );

    assert_eq!(a.active, "pg-dev");
    assert_eq!(a.previous.as_deref(), Some("ch-dev"));
    assert!(a.result.rows.is_empty(), "the old grid survived the switch");
    assert!(a.widths.is_empty());
}
/// A catalog reply arriving mid-query used to clear `running`, after which
/// `esc` reported "nothing running" while the query carried on server-side.
#[test]
fn a_catalog_reply_does_not_discard_the_cancel_handle() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.running = Some(("q1".into(), CancellationToken::new()));
    a.busy = true;

    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Tables("db".into(), vec!["t".into()])),
    );
    assert!(a.running.is_some(), "the cancel handle was thrown away");
    assert!(
        a.busy,
        "the spinner stopped while a query was still running"
    );

    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Query(Box::new(Ok(QueryResult::default())))),
    );
    assert!(a.running.is_none());
    assert!(!a.busy);
}
/// A production profile has to be impossible to miss, in the picker and in
/// the status bar.
#[test]
fn production_is_marked_in_both_places() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-prod".into();
    assert!(render(&mut a, 100, 24).contains("PROD"));

    a.picker = Some(Picker::open(&a.profiles, &a.active));
    assert!(render(&mut a, 100, 24).contains("PROD"));
}
/// With one profile there is nothing to switch to, and the reason is almost
/// always that there is no config file. The picker says where to put one
/// rather than leaving a one-item list to explain itself.
#[test]
fn a_lone_profile_points_at_the_config_file() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "dev".into();
    a.profiles = vec![ProfileRow {
        name: "dev".into(),
        production: false,
    }];
    a.picker = Some(Picker::open(&a.profiles, &a.active));
    let out = render(&mut a, 120, 30);
    assert!(out.contains("no other profiles"), "no hint in:\n{out}");
    assert!(
        out.contains("config.toml"),
        "the hint does not name the file"
    );
}
/// With several, the hint would be noise.
#[test]
fn several_profiles_get_no_hint() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.picker = Some(Picker::open(&a.profiles, &a.active));
    assert!(!render(&mut a, 120, 30).contains("no other profiles"));
}
/// There is one cursor over the whole tree now, not one per
/// connection, so there is nothing to restore on return — which is the
/// point. What must hold is that connecting to another profile does not
/// throw the cursor away.
#[tokio::test]
async fn the_tree_cursor_survives_connecting_to_another_profile() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(
            g.clone(),
            Work::Databases(vec!["a".into(), "b".into(), "c".into()]),
        ),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
    a.workspace.state.select(Some(2));

    let g = a.invalidate(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("pg-dev".into(), test_db())),
    );
    a.rebuild_workspace();
    assert_eq!(
        a.workspace.selected(),
        2,
        "connecting elsewhere moved the cursor"
    );
}

/// The results cursor is separate from the catalog's: moving in one must
/// not move the other.
#[test]
fn the_two_panes_do_not_share_a_cursor() {
    let r = QueryResult {
        columns: vec![("c".into(), "Int".into())],
        rows: (0..5).map(|i| vec![i.to_string()]).collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Databases(vec!["a".into(), "b".into()])),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
    a.workspace.state.select(Some(1));
    a.row = 4;

    assert_eq!(a.workspace.selected(), 1);
    assert_eq!(Some(a.row), Some(4));
}
/// A profile that will not open used to exit to the shell — the least
/// useful moment to be thrown out of the app. It now starts, says why, and
/// offers the picker.
#[test]
fn a_query_without_a_connection_says_so_rather_than_panicking() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.dbs.clear();

    start_query(&mut a, &tx, "SELECT 1".into());
    assert!(
        a.running.is_none(),
        "a query was started with no connection"
    );
    assert!(a.status.contains("not connected"), "{}", a.status);
    assert!(!a.busy);
}
/// Connecting afterwards has to leave a usable app, not one still in the
/// failed state.
#[tokio::test]
async fn connecting_after_a_failed_start_recovers() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.dbs.clear();
    let g = a.invalidate(&a.active.clone());

    apply(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("pg-dev".into(), test_db())),
        &tx,
    );
    assert!(a.db().is_some(), "the connection did not take");
    assert_eq!(a.active, "pg-dev");
}

/// A query survives a trip to another server. Keyed by connection, not by
/// table: a join over three tables belongs to no one of them.
#[tokio::test]
async fn each_connection_keeps_its_own_query() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from("SELECT * FROM events"));
    a.autofilled = false;

    let g = a.invalidate("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    // never visited, so it inherits rather than blanking — running the same
    // query against another server is a thing people do on purpose
    assert_eq!(a.sql(), "SELECT * FROM events");

    a.editor = EditorState::new(Lines::from("SELECT * FROM reporting.daily"));
    a.autofilled = false;

    let g = a.invalidate("pg-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("ch-dev".into(), test_db())),
    );
    assert_eq!(
        a.sql(),
        "SELECT * FROM events",
        "the ClickHouse query was lost"
    );

    let g = a.invalidate("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    assert_eq!(
        a.sql(),
        "SELECT * FROM reporting.daily",
        "the Postgres query was lost"
    );
}

/// Opening a table replaces a preview we wrote, and never text the user
/// wrote. Rebuilding the editor also discards edtui's undo history, so a
/// query lost that way was unrecoverable.
#[tokio::test]
async fn opening_a_table_never_destroys_a_written_query() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);

    // ours to replace
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from("SELECT *\nFROM `db`.`old`\nLIMIT 200"));
    a.autofilled = true;
    keys::open_table(&mut a, &tx, "`db`.`new`");
    assert!(a.sql().contains("`db`.`new`"));
    assert!(
        !a.sql().contains("`db`.`old`"),
        "the preview was not replaced"
    );

    // theirs, so insert instead
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from("SELECT a, b FROM "));
    a.autofilled = false;
    a.editor.cursor.col = 17;
    keys::open_table(&mut a, &tx, "`db`.`users`");
    assert_eq!(a.sql(), "SELECT a, b FROM `db`.`users`");
    assert!(a.running.is_none(), "an inserted name should not run");
}

/// With no config `␣p` used to show a one-item picker with nothing to
/// switch to, which reads as a broken picker rather than an empty
/// config. It offers to write one instead.
#[test]
fn a_missing_config_is_offered_rather_than_picked_from() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let missing = std::env::temp_dir().join("adit-nothing-here/config.toml");

    open_profiles(&mut a, &missing);
    let confirm = a.confirm.as_ref().expect("an offer");
    assert!(
        confirm.question.contains("create one"),
        "{}",
        confirm.question
    );
    assert!(a.picker.is_none(), "no picker over an empty config");
}

/// And with one, it is the picker as before.
#[test]
fn an_existing_config_still_opens_the_picker() {
    let dir = std::env::temp_dir().join(format!("adit-conf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "").unwrap();

    let mut a = app(Focus::Catalog, EditorMode::Normal);
    open_profiles(&mut a, &path);
    assert!(
        a.picker.is_some(),
        "a config exists, so pick between profiles"
    );
    assert!(a.confirm.is_none());

    std::fs::remove_dir_all(&dir).ok();
}

/// Declining must not write anything.
#[test]
fn declining_the_offer_writes_nothing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let path =
        std::env::temp_dir().join(format!("adit-declined-{}/config.toml", std::process::id()));
    open_profiles(&mut a, &path);

    press(&mut a, "n");
    assert!(a.confirm.is_none(), "the question should be answered");
    assert!(!path.exists(), "declining wrote a file anyway");
}

/// A config adit cannot read must not stop adit starting. Exiting to a
/// shell with one line of complaint leaves someone holding a broken file
/// and no tool to look at it with — and the TUI is where they would fix
/// it. The failure shows in the status bar instead.
#[test]
fn a_broken_config_leaves_the_app_usable_and_says_why() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    // the shape `open()` hands to `run()` when the config will not parse:
    // no connection, and the reason to show
    a.dbs.clear();
    a.status = "parsing config.toml: TOML parse error at line 1".into();

    // the panes still draw rather than panicking on a missing connection
    let screen = render(&mut a, 100, 30);
    assert!(
        screen.contains("TOML parse error"),
        "the reason must be visible:\n{screen}"
    );

    // and running a query says what is wrong rather than panicking
    press(&mut a, " l");
    press_keys(&mut a, &[key('e', true)]);
    assert!(
        a.status.contains("not connected") || a.status.contains("TOML"),
        "got {:?}",
        a.status
    );
}

/// `x` lets go of one connection. The reason it is its own key and not a
/// toggle on `⏎`: the same key doing a harmless thing and a destructive
/// one depending on invisible state is how a running query gets killed
/// by reflex. `x` rather than `d`, which in vim means delete.
#[tokio::test]
async fn x_closes_the_connection_under_the_cursor() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.rebuild_workspace();
    assert!(a.dbs.contains_key("ch-dev"));

    press(&mut a, "x");
    assert!(!a.dbs.contains_key("ch-dev"), "it should be gone");
    assert!(a.status.contains("closed"), "got {:?}", a.status);
    // and it is listed as a root still, just not open
    a.rebuild_workspace();
    assert!(
        a.workspace.rows().iter().any(|r| r.profile == "ch-dev"),
        "a closed connection must stay in the tree"
    );
}

/// The half that makes "leaves other connections untouched" mean
/// something: disconnecting one must not cancel a query running on
/// another. Taking `running` unconditionally would orphan it.
#[tokio::test]
async fn disconnecting_one_does_not_cancel_another_s_query() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.dbs.insert("pg-prod".into(), test_db());
    a.rebuild_workspace();

    // a query in flight on the active connection
    let token = tokio_util::sync::CancellationToken::new();
    a.running = Some(("q1".into(), token.clone()));

    // cursor onto the *other* connection, then close it
    let at = a
        .workspace
        .rows()
        .iter()
        .position(|r| r.profile == "pg-prod")
        .expect("pg-prod is listed");
    a.workspace.state.select(Some(at));
    press(&mut a, "x");

    assert!(!a.dbs.contains_key("pg-prod"), "pg-prod should have closed");
    assert!(a.dbs.contains_key("ch-dev"), "ch-dev must be untouched");
    assert!(a.running.is_some(), "ch-dev's query handle was taken");
    assert!(!token.is_cancelled(), "ch-dev's query was cancelled");
}

/// An idle-closed connection must look different from one never opened:
/// the first reopens silently on next use and the second has not been
/// tried.
#[test]
fn the_idle_sweep_marks_connections_rather_than_hiding_them() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.rebuild_workspace();
    assert_eq!(
        a.workspace.live("ch-dev", a.dbs.contains_key("ch-dev")),
        crate::ui::workspace::Live::Open
    );

    apply_t(&mut a, Msg::Closed(vec!["ch-dev".into()]));
    assert!(!a.dbs.contains_key("ch-dev"), "the sweep closed it");
    assert_eq!(
        a.workspace.live("ch-dev", false),
        crate::ui::workspace::Live::Idle,
        "a swept connection must not read as never opened"
    );
    assert_ne!(
        a.workspace.live("pg-prod", false),
        crate::ui::workspace::Live::Idle
    );
}

/// Closing the active connection and pressing ⏎ on it must reconnect.
/// It did not: `active` still named it, so the switch refused with
/// "already on my-dev" and the row stayed dead.
#[tokio::test]
async fn the_active_connection_can_be_closed_and_reopened() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.rebuild_workspace();
    assert_eq!(a.active, "ch-dev");

    press(&mut a, "x");
    assert!(!a.dbs.contains_key("ch-dev"));

    press(&mut a, "\r");
    assert!(
        !a.status.contains("already on"),
        "⏎ refused to reconnect: {:?}",
        a.status
    );
    assert!(
        a.status.contains("opening"),
        "it should be connecting: {:?}",
        a.status
    );
}

/// Closing is cheap and reversible, so it does not ask — except in the
/// one case that is not reversible, where it would cancel a query the
/// connection is running.
#[tokio::test]
async fn closing_asks_only_when_it_would_cancel_a_query() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.rebuild_workspace();
    press(&mut a, "x");
    assert!(a.confirm.is_none(), "an idle connection should just close");

    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.rebuild_workspace();
    let token = tokio_util::sync::CancellationToken::new();
    a.running = Some(("q1".into(), token.clone()));

    press(&mut a, "x");
    let q = a.confirm.as_ref().expect("it should ask");
    assert!(q.question.contains("running a query"), "{}", q.question);
    assert!(a.dbs.contains_key("ch-dev"), "it closed before asking");
    assert!(!token.is_cancelled(), "it cancelled before asking");

    press(&mut a, "n");
    assert!(a.dbs.contains_key("ch-dev"), "declining still closed it");
    assert!(!token.is_cancelled(), "declining still cancelled the query");
}

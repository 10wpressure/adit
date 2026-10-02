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
/// A swap is a new connection, so the badge only changes when one arrived.
#[test]
fn a_failed_swap_leaves_the_old_level_showing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.access = Access::ReadWrite;
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::ReopenFailed(Access::ReadOnly, "server said readonly=0".into()),
        ),
    );
    assert_eq!(
        a.access,
        Access::ReadWrite,
        "the badge changed on a failure"
    );
    assert!(a.status.contains("still read-write"), "{}", a.status);
}
/// The opposite of a profile switch: a swap keeps the grid. Same profile,
/// same database, same rows — only the write permission moved, and losing
/// your place over that is pure annoyance.
#[tokio::test]
async fn a_successful_swap_keeps_the_grid() {
    let result = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["v".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, result);
    a.access = Access::ReadWrite;
    a.col_offset = 1;
    a.row = 3;
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Reopened(Access::ReadOnly, test_db())),
    );
    assert_eq!(a.access, Access::ReadOnly);
    assert_eq!(a.result.rows.len(), 1, "the grid was thrown away");
    assert_eq!(a.widths.len(), 1, "the column widths were thrown away");
    assert_eq!(a.col_offset, 1, "the horizontal position was lost");
    assert_eq!(Some(a.row), Some(3), "the selected row was lost");
}
/// Tightening is never interrupted; loosening production is.
#[tokio::test]
async fn only_loosening_production_asks_first() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));

    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-prod".into();
    a.access = Access::ReadWrite;
    request_access(&mut a, &reg, &tx, Access::ReadOnly);
    assert!(a.confirm.is_none(), "tightening should not ask");

    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-prod".into();
    a.access = Access::ReadOnly;
    request_access(&mut a, &reg, &tx, Access::ReadWrite);
    let q = a
        .confirm
        .as_ref()
        .map(|c| c.question.clone())
        .unwrap_or_default();
    assert!(q.contains("PRODUCTION"), "no production warning: {q:?}");

    // answering no leaves it alone
    answer(&mut a, &reg, &tx, false);
    assert!(a.confirm.is_none());
    assert_eq!(a.access, Access::ReadOnly);

    // and a non-production profile is not interrupted at all
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.access = Access::ReadOnly;
    request_access(&mut a, &reg, &tx, Access::ReadWrite);
    assert!(a.confirm.is_none(), "a dev profile should not ask");
}
/// The regression that shipped in the first version of profile switching:
/// `Connected` set `busy` but never started the fetch, so every profile
/// after the first showed an empty tree for ever. Asserting the flag is not
/// enough — the proof is that a request actually goes out.
#[tokio::test]
async fn switching_starts_the_new_catalog_load() {
    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.invalidate(&a.active.clone());

    apply(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("pg-dev".into(), test_db())),
        &tx,
    );
    assert!(a.busy, "nothing is loading");

    // the spawned fetch runs against an unroutable host and reports back;
    // receiving anything at all is the evidence it was started
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("no catalog request was ever made")
        .expect("channel closed");
    match got {
        // addressed to the connection that was switched to, not to the one
        // whose Connected message triggered the load
        Msg::Work(at, Work::Databases(_) | Work::Status(_)) => {
            assert_eq!(at.profile, "pg-dev", "the load was addressed elsewhere");
        }
        _ => panic!("unexpected reply to the catalog request"),
    }
}
/// Switching back must not re-query a tree that is already on screen.
#[tokio::test]
async fn switching_back_reuses_a_loaded_catalog() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Databases(vec!["ch_only".into()])),
    );
    assert!(a.catalogs["ch-dev"].loaded);

    let g = a.invalidate(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("pg-dev".into(), test_db())),
    );
    let g = a.invalidate(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("ch-dev".into(), test_db())),
    );

    assert!(!a.busy, "a loaded catalog was fetched again");
    assert_eq!(a.catalogs["ch-dev"].nodes.len(), 1);
}
/// Each pane owns its cursor, and coming back to a connection lands where
/// you left it — the thing nvim windows give for free and a single-process
/// TUI has to keep on purpose.
#[tokio::test]
async fn a_catalog_cursor_survives_leaving_and_returning() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(
            g.clone(),
            Work::Databases(vec!["a".into(), "b".into(), "c".into()]),
        ),
    );
    a.catalog_mut().state.select(Some(2));

    // away to another profile and back
    let g = a.invalidate(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("pg-dev".into(), test_db())),
    );
    assert_eq!(
        a.catalog().and_then(|c| c.state.selected()),
        Some(0),
        "a tree never looked at should start at the top"
    );

    let g = a.invalidate(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("ch-dev".into(), test_db())),
    );
    assert_eq!(
        a.catalog().and_then(|c| c.state.selected()),
        Some(2),
        "the catalog cursor was reset on return"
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
    a.catalog_mut().state.select(Some(1));
    a.row = 4;

    assert_eq!(a.catalog().and_then(|c| c.state.selected()), Some(1));
    assert_eq!(Some(a.row), Some(4));
}
/// A profile that will not open used to exit to the shell — the least
/// useful moment to be thrown out of the app. It now starts, says why, and
/// offers the picker.
#[test]
fn a_query_without_a_connection_says_so_rather_than_panicking() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.db = None;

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
    a.db = None;
    let g = a.invalidate(&a.active.clone());

    apply(
        &mut a,
        Msg::Work(g.clone(), Work::Connected("pg-dev".into(), test_db())),
        &tx,
    );
    assert!(a.db.is_some(), "the connection did not take");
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
    a.db = None;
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

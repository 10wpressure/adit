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
    assert!(a.result.rows.is_empty(), "the old grid survived the switch");
    assert!(a.widths.is_empty(), "stale column widths: {:?}", a.widths);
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
        Msg::Work(
            g.clone(),
            Work::Tables("db".into(), "db".into(), vec!["t".into()]),
        ),
    );
    assert!(a.running.is_some(), "the cancel handle was thrown away");
    assert!(
        a.busy,
        "the spinner stopped while a query was still running"
    );

    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), query_reply("q1", 1, Ok(QueryResult::default()))),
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
/// leaves the tree to open another.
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

/// The way out a hint names has to be one that works. Both used to say
/// `^P`, which outside Insert has done nothing since the leader keys
/// replaced it; a connection opens from its row in the tree.
#[test]
fn not_connected_hints_name_a_key_that_works() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.dbs.clear();
    start_query(&mut a, &tx, "SELECT 1".into());
    let failed = crate::ui::build_app(
        "pg-dev",
        crate::ui::Settings::default(),
        &[],
        None,
        Some("connecting to pg-dev: refused"),
    );
    for said in [&a.status, &failed.status] {
        assert!(!said.contains("^P"), "{said}");
        assert!(said.contains("⏎") && said.contains("in the tree"), "{said}");
    }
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
    a.ours = None;

    let g = a.invalidate("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    // never visited, so it inherits rather than blanking — running the same
    // query against another server is a thing people do on purpose
    assert_eq!(a.sql(), "SELECT * FROM events");

    a.editor = EditorState::new(Lines::from("SELECT * FROM reporting.daily"));
    a.ours = None;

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
    a.wrote();
    keys::open_table(&mut a, &tx, "`db`.`new`");
    assert!(a.sql().contains("`db`.`new`"));
    assert!(
        !a.sql().contains("`db`.`old`"),
        "the preview was not replaced"
    );

    // theirs, so insert instead
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from("SELECT a, b FROM "));
    a.ours = None;
    a.editor.cursor.col = 17;
    keys::open_table(&mut a, &tx, "`db`.`users`");
    assert_eq!(a.sql(), "SELECT a, b FROM `db`.`users`");
    assert!(a.running.is_none(), "an inserted name should not run");
}

/// A preview adit wrote, with nothing running.
fn preview() -> App {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    keys::open_table(&mut a, &tx, "`db`.`old`");
    a.running = None;
    a
}

const NEW: &str = "SELECT *\nFROM `db`.`new`\nLIMIT 200";

/// A preview the user has edited is theirs. It used to stay adit's until
/// something remembered to say otherwise, and only a recall and a paste
/// did, so a `WHERE` typed into a preview vanished, undo history and
/// all, the moment another table was opened.
#[tokio::test]
async fn a_typed_edit_to_a_preview_survives_opening_a_table() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = preview();
    press(&mut a, "i-- mine\n\u{1b}");
    keys::open_table(&mut a, &tx, "`db`.`new`");
    let sql = a.sql();
    assert!(
        sql.contains("-- mine") && sql.contains("`db`.`old`"),
        "{sql}"
    );
    assert!(sql.contains("`db`.`new`"), "the name should go in: {sql}");
}

/// A normal-mode edit, which no typing hook would have seen.
#[tokio::test]
async fn a_deleted_line_in_a_preview_stays_deleted() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = preview();
    press(&mut a, "dd");
    assert_eq!(a.sql(), "FROM `db`.`old`\nLIMIT 200");
    keys::open_table(&mut a, &tx, "`db`.`new`");
    let sql = a.sql();
    assert!(!sql.starts_with("SELECT"), "the dd was undone: {sql}");
    assert!(
        sql.contains("`db`.`old`") && sql.contains("`db`.`new`"),
        "{sql}"
    );
}

/// Through a tab and back, both ways round: an edited preview is still
/// the user's, and an untouched one is still adit's. The second is what
/// shows the parked buffer carries what adit wrote.
#[tokio::test]
async fn a_parked_preview_keeps_whose_it_is() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = preview();
    press(&mut a, "i-- mine\n\u{1b}");
    press(&mut a, " t");
    press(&mut a, " 1");
    keys::open_table(&mut a, &tx, "`db`.`new`");
    assert!(a.sql().contains("-- mine"), "lost across tabs: {}", a.sql());

    let mut a = preview();
    press(&mut a, " t");
    press(&mut a, " 1");
    keys::open_table(&mut a, &tx, "`db`.`new`");
    assert_eq!(a.sql(), NEW, "an untouched preview became the user's");
}

/// Text carried to a connection never visited is adit's doing, so a table
/// opened there replaces it until it is edited, as it always could.
#[tokio::test]
async fn carried_text_is_replaced_by_a_table_opened_on_the_new_connection() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from("SELECT * FROM events"));
    a.ours = None;
    let g = a.invalidate("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    assert_eq!(a.sql(), "SELECT * FROM events");
    keys::open_table(&mut a, &tx, "`db`.`new`");
    assert_eq!(a.sql(), NEW);
}

/// The comparison is with the text, so undoing back to exactly what adit
/// wrote makes it adit's again, and replaceable.
#[tokio::test]
async fn a_preview_undone_back_to_itself_is_replaced() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    keys::open_table(&mut a, &tx, "`db`.`old`");
    press(&mut a, "dd");
    press(&mut a, "u");
    assert_eq!(a.sql(), "SELECT *\nFROM `db`.`old`\nLIMIT 200");
    keys::open_table(&mut a, &tx, "`db`.`new`");
    assert_eq!(a.sql(), NEW);
}

/// With no config `␣p` used to show a one-item picker with nothing to
/// switch to, which reads as a broken picker rather than an empty
/// config. It offers to write one instead.
#[test]
fn a_missing_config_is_offered_rather_than_picked_from() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let missing = std::env::temp_dir().join("adit-nothing-here/config.toml");

    offer_config(&mut a, &missing);
    let confirm = a.confirm.as_ref().expect("an offer");
    assert!(
        confirm.question.contains("create one"),
        "{}",
        confirm.question
    );
}

/// Declining must not write anything.
#[test]
fn declining_the_offer_writes_nothing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let path =
        std::env::temp_dir().join(format!("adit-declined-{}/config.toml", std::process::id()));
    offer_config(&mut a, &path);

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

/// A cancel that fails while switching away says so, and leaves the
/// spinner going for the switch still under way.
#[tokio::test]
async fn a_failed_cancel_on_a_switch_leaves_the_switch_busy() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    a.running = Some(("q1".into(), tokio_util::sync::CancellationToken::new()));
    let (tx, mut rx) = mpsc::channel::<Msg>(8);

    request_switch(&mut a, &reg, &tx, "pg-prod".into());
    assert!(a.busy);

    // two replies are on their way: the switch's and the cancel's
    let said = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("a message");
            if let Msg::Work(_, Work::Aside(_)) = msg {
                return msg;
            }
        }
    })
    .await
    .expect("nothing was said about the cancel");
    apply(&mut a, said, &tx);
    assert!(a.status.contains("q1"), "{}", a.status);
    assert!(a.busy, "the switch is still on its way");
}

/// Tightening is never interrupted; loosening production is. The prompt is
/// the one guard between a keystroke and a writable production session.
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
    assert!(a.status.contains("reopening"), "{}", a.status);

    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-prod".into();
    a.access = Access::ReadOnly;
    request_access(&mut a, &reg, &tx, Access::ReadWrite);
    let q = a.confirm.as_ref().map_or_default(|c| c.question.clone());
    assert!(q.contains("PRODUCTION"), "no production warning: {q:?}");
    assert!(!a.busy, "it started reopening before asking");

    // answering no leaves it alone
    answer(&mut a, &reg, &tx, false);
    assert!(a.confirm.is_none());
    assert_eq!(a.access, Access::ReadOnly);
    assert!(!a.busy, "declining still reopened it");

    // and a non-production profile is not interrupted at all
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.access = Access::ReadOnly;
    request_access(&mut a, &reg, &tx, Access::ReadWrite);
    assert!(a.confirm.is_none(), "a dev profile should not ask");
    assert!(a.status.contains("reopening"), "{}", a.status);
}

/// The opposite of a profile switch: a swap keeps the grid. Same profile,
/// same database, same rows — only the write permission moved, and losing
/// your place over that is pure annoyance.
#[tokio::test]
async fn a_successful_swap_keeps_the_grid() {
    let result = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec!["v".into()]; 5],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, result);
    a.access = Access::ReadWrite;
    a.col_offset = 1;
    a.row = 3;
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g, Work::Reopened(Access::ReadOnly, test_db())),
    );
    assert_eq!(a.access, Access::ReadOnly);
    assert_eq!(a.result.rows.len(), 5, "the grid was thrown away");
    assert_eq!(a.widths.len(), 1, "the column widths were thrown away");
    assert_eq!(a.col_offset, 1, "the horizontal position was lost");
    assert_eq!(a.row, 3, "the selected row was lost");
}

/// The regression that shipped in the first version of profile switching:
/// `Connected` set `busy` but never started the fetch, so every profile
/// after the first showed an empty tree for ever. Asserting the flag is not
/// enough — the proof is that a request actually goes out.
#[tokio::test]
async fn switching_starts_the_new_catalog_load() {
    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.invalidate("pg-dev");

    apply(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
        &tx,
    );
    assert!(a.busy, "nothing is loading");

    // the spawned fetch runs against an unroutable host and reports back;
    // receiving anything at all is the evidence it was started
    let got = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("no catalog request was ever made")
        .expect("channel closed");
    // addressed to the connection that was switched to, not to the one
    // that was on screen when it was asked for
    let Msg::Work(at, _) = got else {
        panic!("unexpected reply to the catalog request")
    };
    assert_eq!(at.profile, "pg-dev", "the load was addressed elsewhere");
}

/// Switching back must not re-query a tree that is already on screen.
#[tokio::test]
async fn switching_back_reuses_a_loaded_catalog() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["ch_only".into()])),
    );
    assert!(a.catalogs["ch-dev"].loaded);

    let g = a.invalidate("pg-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    let g = a.invalidate("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("ch-dev".into(), test_db())),
    );

    assert_eq!(a.active, "ch-dev");
    assert!(!a.busy, "a loaded catalog was fetched again");
    assert_eq!(a.catalogs["ch-dev"].nodes.len(), 1);
}

/// pg-dev and its second database `other`, open in the app and in a
/// registry the keys share, with the cursor on pg-dev's row.
async fn two_databases() -> (App, Arc<Mutex<crate::conn::Registry>>) {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.profiles.push(ProfileRow {
        name: "pg-dev".into(),
        production: false,
        target: String::new(),
        group: None,
    });
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    for name in ["pg-dev", "pg-dev/other"] {
        let db = test_db();
        a.dbs.insert(name.into(), db.clone());
        reg.lock().await.insert(name, db);
    }
    a.rebuild_workspace();
    let at = a
        .workspace
        .rows()
        .iter()
        .position(|r| r.profile == "pg-dev")
        .expect("pg-dev is listed");
    a.workspace.state.select(Some(at));
    (a, reg)
}

/// `x` on a profile lets go of all of it. A second Postgres database is a
/// connection of its own, and closing only the profile's left it open
/// with nothing in the tree to show it.
#[tokio::test]
async fn x_closes_every_database_of_the_profile() {
    let (mut a, reg) = two_databases().await;
    let (tx, _rx) = mpsc::channel::<Msg>(8);

    keys::handle_key(&mut a, key_for('x'), &reg, &tx);

    assert!(!a.dbs.contains_key("pg-dev"), "{:?}", a.dbs.keys());
    assert!(!a.dbs.contains_key("pg-dev/other"), "{:?}", a.dbs.keys());
    assert!(a.dbs.contains_key("ch-dev"), "another profile was closed");
    // the registry lets go in the background
    let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let r = reg.lock().await;
            if !r.is_open("pg-dev") && !r.is_open("pg-dev/other") {
                break;
            }
            drop(r);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(closed.is_ok(), "still open in the registry");
}

/// Only the second database open, the profile's own connection closed or
/// never made: `x` on the profile still has something to close.
#[tokio::test]
async fn x_closes_a_second_database_left_open_on_its_own() {
    let (mut a, reg) = two_databases().await;
    a.dbs.remove("pg-dev");
    let (tx, _rx) = mpsc::channel::<Msg>(8);

    keys::handle_key(&mut a, key_for('x'), &reg, &tx);

    assert!(!a.dbs.contains_key("pg-dev/other"), "{}", a.status);
}

/// A closed connection's parked results are memory spent on nothing: `x`
/// frees them, for its second databases too. The text stays, for when it
/// is opened again.
#[tokio::test]
async fn x_frees_the_grids_parked_in_the_profile_s_tabs() {
    let (mut a, reg) = two_databases().await;
    for conn in ["pg-dev", "pg-dev/other", "ch-dev"] {
        let mut t = crate::ui::tabs::Tabs::default();
        t.park(crate::ui::tabs::Parked {
            editor: EditorState::new(Lines::from("SELECT kept")),
            ours: None,
            grid: crate::ui::tabs::Grid::default(),
        });
        let held = crate::ui::tabs::Grid {
            result: QueryResult {
                columns: vec![("c".into(), "String".into())],
                rows: vec![vec!["parked".into()]; 3],
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(t.put_grid_parked(t.current_id(), held).is_ok());
        a.tabs.insert(conn.into(), t);
    }
    let rows = |a: &App, conn: &str| -> usize {
        a.tabs[conn]
            .parked()
            .map(|p| p.grid.result.rows.len())
            .sum()
    };
    let (tx, _rx) = mpsc::channel::<Msg>(8);

    keys::handle_key(&mut a, key_for('x'), &reg, &tx);

    assert_eq!(rows(&a, "pg-dev"), 0, "pg-dev's grids were kept");
    assert_eq!(
        rows(&a, "pg-dev/other"),
        0,
        "its second database's were kept"
    );
    assert_eq!(rows(&a, "ch-dev"), 3, "another profile's grids went too");
    let text: String = a.tabs["pg-dev"]
        .parked()
        .flat_map(|p| p.editor.lines.flatten(&Some('\n')))
        .collect();
    assert_eq!(text, "SELECT kept", "the query text went with the grids");
}

/// A query running on the profile's second database is cancelled on that
/// connection, and a cancel that cannot be confirmed says so on the status
/// line. It went to stderr, under the TUI, where nobody could read it.
#[tokio::test]
async fn a_failed_cancel_on_x_is_on_the_status_line() {
    let (mut a, reg) = two_databases().await;
    // the profile's own connection already closed, so a cancel sent there
    // rather than where the query runs finds nothing to send it on
    a.dbs.remove("pg-dev");
    a.active = "pg-dev/other".into();
    let token = tokio_util::sync::CancellationToken::new();
    a.running = Some(("q1".into(), token.clone()));
    let (tx, mut rx) = mpsc::channel::<Msg>(8);

    keys::handle_key(&mut a, key_for('x'), &reg, &tx);
    assert!(a.confirm.is_some(), "it should ask before cancelling");
    keys::handle_key(&mut a, key_for('y'), &reg, &tx);
    assert!(!a.dbs.contains_key("pg-dev/other"));

    // the offline client cannot reach a server to kill the query on
    let msg = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("nothing was said about the cancel")
        .expect("a message");
    apply(&mut a, msg, &tx);
    assert!(token.is_cancelled());
    assert!(
        a.status.contains("cancel") && a.status.contains("q1"),
        "{}",
        a.status
    );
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

    apply_t(&mut a, Msg::Closed(vec!["ch-dev".into()], ClosedBy::Idle));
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

/// Stateless connections ask only when closing would cancel a query.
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

/// A connection that will not open stays a row and says why on it. The
/// status line said it once and the next keystroke erased it, which
/// left a dead row with no explanation attached.
#[tokio::test]
async fn a_connection_that_will_not_open_says_so_on_its_row() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("pg-prod");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::SwitchFailed(
                "pg-prod".into(),
                "connection refused".into(),
                crate::db::ServerError::default(),
            ),
        ),
    );
    a.rebuild_workspace();

    let screen = render(&mut a, 100, 24);
    assert!(
        screen.contains("connection refused"),
        "the reason is not on the row:\n{screen}"
    );

    // and it goes away when the connection opens
    let g = a.origin("pg-prod");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-prod".into(), test_db())),
    );
    let screen = render(&mut a, 100, 24);
    assert!(
        !screen.contains("connection refused"),
        "a stale failure survived a successful connect:\n{screen}"
    );
}

/// Postgres has three levels where the others have two, and the level
/// that matters — tables — must not drift further out of reach because
/// of it. The connected database opens on arrival.
#[tokio::test]
async fn a_postgres_database_opens_itself_so_tables_stay_one_keypress_away() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Databases(vec!["adit_dev".into(), "postgres".into()]),
        ),
    );
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Schemas("adit_dev".into(), vec!["public".into(), "reporting".into()]),
        ),
    );

    let cat = a.catalog_of("ch-dev");
    assert!(
        cat.position_of("adit_dev", "public").is_some(),
        "the schemas are not in the tree: {:?}",
        cat.nodes
    );
    // and the database says it is open, so the arrow is not lying
    let db = cat
        .position_of("adit_dev", "adit_dev")
        .expect("the database");
    assert!(cat.nodes[db].is_expanded());
}

/// A table's qualifier is what qualifies it in SQL — the schema on
/// Postgres. Using the database would produce `"adit_dev"."orders"`,
/// which Postgres rejects as a cross-database reference.
#[test]
fn a_table_under_a_schema_is_qualified_by_the_schema() {
    let mut cat = crate::ui::catalog::Catalog::default();
    cat.set_databases(vec!["adit_dev".into()]);
    cat.expand_at(
        0,
        crate::ui::catalog::Catalog::schema_nodes("adit_dev", &["public".into()]),
    );
    let kids = crate::ui::catalog::Catalog::table_nodes("adit_dev", "public", &["orders".into()]);
    cat.expand_at(1, kids);

    match cat.nodes.last().expect("a table") {
        crate::ui::catalog::Node::Table {
            database,
            qualifier,
            name,
            ..
        } => {
            assert_eq!(qualifier, "public", "the SQL qualifier must be the schema");
            assert_eq!(database, "adit_dev", "but it still knows its database");
            assert_eq!(name, "orders");
        }
        other => panic!("expected a table, got {other:?}"),
    }
}

/// Folding has to work for a database whose tables are already
/// cached, which is most of them after a minute's use. It first
/// shipped folding only on the reply, so the option looked broken for
/// everything already loaded.
#[test]
fn folding_works_for_an_already_cached_database() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.fold_others = true;
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["a".into(), "b".into()])),
    );
    // both loaded and expanded by their replies
    for db in ["a", "b"] {
        let g = a.origin("ch-dev");
        apply_t(
            &mut a,
            Msg::Work(
                g,
                Work::Tables(
                    db.into(),
                    db.into(),
                    vec![format!("{db}_t").as_str().into()],
                ),
            ),
        );
    }
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();

    // `b` was opened last, so `a` should already be folded
    let cat = a.catalog_of("ch-dev");
    let a_at = cat.position_of("a", "a").expect("a");
    assert!(
        !cat.nodes[a_at].is_expanded(),
        "a stayed open: {:?}",
        cat.nodes
    );

    // now re-open `a` from cache — `b` must fold
    let at = a
        .workspace
        .rows()
        .iter()
        .position(|r| {
            matches!(r.kind, crate::ui::workspace::RowKind::Node(i)
            if matches!(&a.catalogs["ch-dev"].nodes[i],
                crate::ui::catalog::Node::Database { name, .. } if name == "a"))
        })
        .expect("a's row");
    a.workspace.state.select(Some(at));
    press(&mut a, "\r");

    let cat = a.catalog_of("ch-dev");
    let b_at = cat.position_of("b", "b").expect("b");
    assert!(
        !cat.nodes[b_at].is_expanded(),
        "b should have folded when a was re-opened from cache: {:?}",
        cat.nodes
    );
}

/// `␣r` under `--read-only` has nothing to offer, and saying nothing would
/// read as a broken key.
#[tokio::test]
async fn space_r_refuses_to_loosen_a_locked_run() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.read_only_lock = true;
    a.access = crate::db::Access::ReadOnly;

    press(&mut a, " r");
    assert!(
        a.status.contains("--read-only"),
        "it said nothing useful: {:?}",
        a.status
    );
    assert!(a.confirm.is_none(), "it should not even ask");
    assert_eq!(a.access, crate::db::Access::ReadOnly);
}

/// And the bar says so, because `ro` on its own looks like a choice you
/// could change.
#[test]
fn the_bar_says_when_the_run_is_locked() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.access = crate::db::Access::ReadOnly;
    assert!(!render(&mut a, 120, 20).contains("locked"));

    a.read_only_lock = true;
    assert!(
        render(&mut a, 120, 20).contains("ro locked"),
        "{}",
        render(&mut a, 120, 20)
    );
}

/// A misspelled key: the screen shows which, and what was meant.
#[test]
fn a_misspelled_key_shows_the_one_that_was_meant() {
    let text = "[profiles.x]\nbackend = \"postgres\"\nurl = \"u\"\nreadonly = true\n";
    let e = toml::from_str::<crate::config::Config>(text).expect_err("refused");
    let why = crate::config::parse_failure(
        std::path::Path::new("/Users/someone/.config/adit/config.toml"),
        text,
        e.span(),
        e.message(),
    );
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.dbs.clear();
    a.status = crate::ui::whole(&why);
    let screen = render(&mut a, 100, 30);
    assert!(
        screen.contains("read_only"),
        "the suggestion is not on screen:\n{screen}"
    );
}

/// A reload that closes the connection you are on has to say so. The
/// close was sent first and "N profiles loaded" landed on top of it, so
/// the tree was the only trace — in the idle sweep's words either way.
/// Here only the default's access changes; the profile is identical.
#[tokio::test]
async fn a_reload_says_what_it_closed_and_why() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let dir = std::env::temp_dir().join(format!("adit-ui-reload-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("config.toml");
    let profile = "[profiles.ch-dev]\nbackend = \"clickhouse\"\nurl = \"http://127.0.0.1:1\"\n";
    std::fs::write(&path, format!("default_access = \"read-only\"\n{profile}")).expect("write");
    let loose: crate::config::Config =
        toml::from_str(&format!("default_access = \"read-write\"\n{profile}")).expect("parse");
    let mut reg = crate::conn::Registry::new(loose);
    reg.insert("ch-dev", test_db());
    let reg = Arc::new(Mutex::new(reg));

    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    crate::ui::profiles::reload_profiles(&reg, &tx, a.origin("ch-dev"), path);
    drop(tx);
    // every message, in the order the app would see them
    while let Some(msg) = rx.recv().await {
        apply_t(&mut a, msg);
    }
    std::fs::remove_dir_all(&dir).ok();

    assert!(!a.dbs.contains_key("ch-dev"), "the reload closed it");
    assert!(
        a.status.contains("closed ch-dev") && a.status.contains("config changed"),
        "{}",
        a.status
    );
}

/// `␣r` that cannot open the new level leaves you on the old one, and
/// that has to be true of the connection, not only of the words. The
/// status said "still read-only" while the registry had already closed
/// the pool and dropped it, so the next query ran on a closed pool and
/// the next switch opened a fresh one.
#[tokio::test]
async fn a_failed_swap_leaves_the_ui_and_the_registry_agreeing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let before = a.dbs["ch-dev"].clone();
    let level = a.access;
    // a profile whose next open must fail: its file does not exist
    let missing = std::env::temp_dir().join(format!("adit-ui-swap-{}.db", std::process::id()));
    let cfg: crate::config::Config = toml::from_str(&format!(
        "[profiles.ch-dev]\nbackend = \"sqlite\"\nurl = \"{}\"\n",
        missing.display()
    ))
    .expect("parse");
    let mut reg = crate::conn::Registry::new(cfg);
    reg.insert("ch-dev", before.clone());
    let reg = Arc::new(Mutex::new(reg));

    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    crate::ui::profiles::reopen(&mut a, &reg, &tx, Access::ReadWrite);
    drop(tx);
    while let Some(msg) = rx.recv().await {
        apply_t(&mut a, msg);
    }

    assert!(a.status.starts_with("still read-only"), "{}", a.status);
    // the attempt dropped the database list this connection was fetching;
    // it is asked for again, without the asking taking the status line
    assert!(a.busy, "nothing asked for the catalog again");
    assert_eq!(a.access, level, "the badge moved");
    assert!(
        Arc::ptr_eq(&a.dbs["ch-dev"], &before),
        "the UI let go of it"
    );
    let mut reg = reg.lock().await;
    let registered = reg.acquire("ch-dev").await.expect("still registered");
    assert!(
        Arc::ptr_eq(&registered, &before),
        "the registry let go of it"
    );
    assert_eq!(reg.session_access(), None, "the failed choice was kept");
}

/// Switches no longer wait for one another, so a slow one can answer
/// after a later one. Only the latest moves you: you asked for `pg-dev`,
/// then went back to `ch-dev`, and `pg-dev` turning up late must not pull
/// you off it.
#[tokio::test]
async fn a_switch_overtaken_by_a_later_one_moves_nothing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    crate::ui::profiles::request_switch(&mut a, &reg, &tx, "pg-dev".into());
    let late = a.origin("pg-dev");
    crate::ui::profiles::request_switch(&mut a, &reg, &tx, "ch-dev".into());
    assert_eq!(a.status, "already on ch-dev");
    assert!(!a.busy, "the overtaken switch's spinner was left going");

    apply_t(
        &mut a,
        Msg::Work(late.clone(), Work::Connected("pg-dev".into(), test_db())),
    );
    assert_eq!(a.active, "ch-dev", "the overtaken switch moved you");
    apply_t(
        &mut a,
        Msg::Work(
            late,
            Work::SwitchFailed(
                "pg-dev".into(),
                "nope".into(),
                crate::db::ServerError::default(),
            ),
        ),
    );
    assert_eq!(
        a.status, "already on ch-dev",
        "its failure took the status line"
    );
}

/// The registry hears where every switch left you, not only the ones that
/// opened something: staying put, or a switch that failed, leaves you on
/// the connection you were on, and a slower switch finishing afterwards
/// must not put that one on the idle clock.
#[tokio::test]
async fn every_switch_tells_the_registry_where_it_left_you() {
    for (tag, to) in [("stayed", "ch-dev"), ("failed", "pg-dev")] {
        let mut a = app(Focus::Catalog, EditorMode::Normal);
        let mut reg = crate::conn::Registry::new(crate::config::Config::default());
        reg.insert("ch-dev", a.dbs["ch-dev"].clone());
        reg.insert("slow", test_db());
        let reg = Arc::new(Mutex::new(reg));
        let (tx, mut rx) = mpsc::channel::<Msg>(8);
        // `pg-dev` is in no config, so its open fails at once
        crate::ui::profiles::request_switch(&mut a, &reg, &tx, to.into());
        drop(tx);
        while let Some(msg) = rx.recv().await {
            apply_t(&mut a, msg);
        }
        // the "already on" report is spawned with nothing to wait on
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if reg.lock().await.switched_to().is_some() {
                break;
            }
        }
        // a switch to `slow` asked for before this one, finishing now
        let mut reg = reg.lock().await;
        reg.switched("slow", 0);
        let (idle, _) = reg.take_idle(std::time::Duration::ZERO);
        assert_eq!(idle, ["slow"], "{tag}: the connection you are on went idle");
        assert_eq!(a.active, "ch-dev", "{tag}");
    }
}

/// A swap no longer holds up a switch either, so it can finish once you
/// are elsewhere. Its pool is filed under the connection it swapped, not
/// the one on screen, and the screen's badge is left alone.
#[tokio::test]
async fn a_swap_finished_after_you_left_is_filed_under_its_own_name() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let swapped = a.invalidate("ch-dev");
    let g = a.invalidate("pg-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), test_db())),
    );
    let on_pg = a.dbs["pg-dev"].clone();
    let level = a.access;

    let new = test_db();
    apply_t(
        &mut a,
        Msg::Work(swapped, Work::Reopened(Access::ReadWrite, new.clone())),
    );
    assert_eq!(a.active, "pg-dev");
    assert!(
        Arc::ptr_eq(&a.dbs["pg-dev"], &on_pg),
        "pg-dev was handed ch-dev's pool"
    );
    assert!(
        Arc::ptr_eq(&a.dbs["ch-dev"], &new),
        "ch-dev did not get its new pool"
    );
    assert_eq!(a.access, level, "the badge took ch-dev's level");
}

fn rows_of(text: &str) -> QueryResult {
    QueryResult {
        columns: vec![("v".into(), "String".into())],
        rows: vec![vec![text.into()]],
        ..Default::default()
    }
}

/// A query superseded by a newer one is answered by the newer one. Its
/// own reply cleared `running`, so esc then said "nothing running" while
/// the newer query carried on, and its rows could replace the newer
/// query's. Both a result and a failure are checked: either cleared it.
#[tokio::test]
async fn a_superseded_reply_leaves_the_newer_query_alone() {
    for old_reply in [Ok(rows_of("from-the-old-query")), Err("cancelled".into())] {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        let (tx, _rx) = mpsc::channel::<Msg>(8);
        start_query(&mut a, &tx, "SELECT 1".into());
        let old = a.running.as_ref().expect("running").0.clone();
        let origin = a.origin(&a.active.clone());
        start_query(&mut a, &tx, "SELECT 2".into());
        let new = a.running.as_ref().expect("running").0.clone();

        apply_t(&mut a, Msg::Work(origin, query_reply(&old, 1, old_reply)));

        assert_eq!(a.running.as_ref().map(|(id, _)| id), Some(&new));
        assert!(a.busy, "the spinner stopped with the newer query running");
        assert!(
            a.result.rows.is_empty() && a.result_error.is_none(),
            "the old reply was shown"
        );
    }
}

/// The control: the running query's own reply clears it and is shown, and
/// so is one cancelled with esc — that says how the cancel went.
#[tokio::test]
async fn the_running_query_and_a_cancelled_one_are_both_answered() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    start_query(&mut a, &tx, "SELECT 1".into());
    let id = a.running.as_ref().expect("running").0.clone();
    let origin = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(origin.clone(), query_reply(&id, 1, Ok(rows_of("mine")))),
    );
    assert!(a.running.is_none() && !a.busy);
    assert_eq!(a.result.rows, [["mine"]]);

    start_query(&mut a, &tx, "SELECT 2".into());
    let id = a.running.as_ref().expect("running").0.clone();
    press(&mut a, "\u{1b}"); // esc cancels it
    assert!(a.running.is_none(), "esc did not cancel");
    let why = "cancelled, but the server may still be running it: refused";
    apply_t(
        &mut a,
        Msg::Work(origin, query_reply(&id, 1, Err(why.into()))),
    );
    assert_eq!(
        a.result_error.as_deref(),
        Some(why),
        "how the cancel went was dropped"
    );
}

/// A table's columns or indexes answer no query, so they leave a running
/// one cancellable. They went through the query's reply and took its
/// handle, after which esc had nothing to cancel. A real SQLite table, a
/// real lookup, and the reply it actually sends.
#[tokio::test]
async fn a_table_view_leaves_a_running_query_cancellable() {
    for what in [crate::ui::Catalogue::Columns, crate::ui::Catalogue::Indexes] {
        let mut a = app(Focus::Catalog, EditorMode::Normal);
        // a file, not `:memory:`: each pooled connection would have its own
        let path = std::env::temp_dir().join(format!("adit-ui-view-{}.db", std::process::id()));
        std::fs::write(&path, b"").expect("an empty file is an empty database");
        let db = Arc::new(
            Db::sqlite(&path.to_string_lossy(), Access::ReadWrite)
                .await
                .expect("open"),
        );
        db.query("CREATE TABLE t (id INTEGER)")
            .await
            .expect("create");
        db.query("CREATE INDEX t_id ON t (id)")
            .await
            .expect("index");
        a.running = Some(("user-query".into(), CancellationToken::new()));
        a.busy = true;

        let (tx, mut rx) = mpsc::channel::<Msg>(8);
        let origin = a.origin(&a.active.clone());
        crate::ui::spawn_catalog_view(&db, &tx, "main".into(), "t".into(), origin, what);
        let reply = rx.recv().await.expect("a reply");
        apply_t(&mut a, reply);
        db.close().await;
        std::fs::remove_file(&path).ok();

        assert_eq!(
            a.running.as_ref().map(|(id, _)| id.as_str()),
            Some("user-query")
        );
        assert!(a.busy, "the spinner stopped with the query running");
        assert!(!a.result.rows.is_empty(), "the view was not shown");
        assert_eq!(a.result_from, "ch-dev");
    }
}

/// A result from the connection you have just left belongs to it. It was
/// drawn under the one you had moved to, labelled as that one's: rows
/// from one server passed off as another's. It waits in its own tab and
/// is there when you go back, a failure the same as rows.
#[tokio::test]
async fn a_result_from_the_connection_you_left_waits_there() {
    for (reply, shows) in [
        (Ok(rows_of("from-ch-dev")), "from-ch-dev"),
        (Err("permission denied".to_string()), "permission denied"),
    ] {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        let left = a.origin("ch-dev");
        let g = a.invalidate("pg-prod");
        apply_t(
            &mut a,
            Msg::Work(g, Work::Connected("pg-prod".into(), test_db())),
        );
        assert_eq!(a.active, "pg-prod");

        apply_t(&mut a, Msg::Work(left, query_reply("q1", 1, reply)));
        assert!(
            a.result.rows.is_empty() && a.result_error.is_none(),
            "it was drawn under pg-prod, from {:?}",
            a.result_from
        );
        assert!(a.status.contains("ch-dev tab 1"), "{}", a.status);

        let g = a.invalidate("ch-dev");
        apply_t(
            &mut a,
            Msg::Work(g, Work::Connected("ch-dev".into(), test_db())),
        );
        let back = render(&mut a, 100, 30);
        assert!(
            back.contains(shows),
            "it was not waiting in ch-dev:\n{back}"
        );
        assert_eq!(a.result_from, "ch-dev");
    }
}

/// A connection you are not on, whose tab is gone: nowhere it belongs is
/// left, and the screen is another server's, so it is dropped and said.
#[tokio::test]
async fn a_result_for_a_closed_tab_elsewhere_is_dropped_and_said() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let left = a.origin("ch-dev");
    let g = a.invalidate("pg-prod");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Connected("pg-prod".into(), test_db())),
    );

    apply_t(
        &mut a,
        Msg::Work(left, query_reply("q1", 7, Ok(rows_of("orphan")))),
    );
    assert!(!render(&mut a, 100, 30).contains("orphan"));
    assert!(a.status.contains("dropped"), "{}", a.status);
}

/// Rows kept for a connection are that server's rows, so a profile edited
/// to point at another server keeps none — on screen or parked. Returning
/// to a connection keeps its grid now, and without this it would have
/// shown the old server's rows under the profile's new target.
#[tokio::test]
async fn a_repointed_profile_keeps_no_rows() {
    for (repoint, kept) in [(true, false), (false, true)] {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        let g = a.origin("ch-dev");
        apply_t(
            &mut a,
            Msg::Work(g, query_reply("q1", 1, Ok(rows_of("old-server")))),
        );
        assert_eq!(a.result.rows, [["old-server"]]);

        // away to pg-prod, so ch-dev's grid is parked rather than live
        let g = a.invalidate("pg-prod");
        apply_t(
            &mut a,
            Msg::Work(g, Work::Connected("pg-prod".into(), test_db())),
        );
        let mut rows = a.profiles.clone();
        if repoint {
            let ch = rows
                .iter_mut()
                .find(|p| p.name == "ch-dev")
                .expect("ch-dev");
            ch.target = "http://another-server:8123".into();
        }
        let g = a.origin(&a.active.clone());
        apply_t(&mut a, Msg::Work(g, Work::Profiles(rows)));

        let g = a.invalidate("ch-dev");
        apply_t(
            &mut a,
            Msg::Work(g, Work::Connected("ch-dev".into(), test_db())),
        );
        assert_eq!(
            !a.result.rows.is_empty(),
            kept,
            "repointed={repoint}: rows {:?}",
            a.result.rows
        );
    }
}

/// The same, for the grid on screen when the profile is re-pointed.
#[test]
fn a_repointed_active_profile_drops_its_grid() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g.clone(), query_reply("q1", 1, Ok(rows_of("old-server")))),
    );
    let mut rows = a.profiles.clone();
    rows.iter_mut()
        .find(|p| p.name == "ch-dev")
        .expect("ch-dev")
        .target = "http://another-server:8123".into();
    apply_t(&mut a, Msg::Work(g, Work::Profiles(rows)));
    assert!(a.result.rows.is_empty(), "{:?}", a.result.rows);
}

/// A superseded query's reply is dropped, except for the one thing in it
/// worth hearing: the server did not confirm it stopped. The newer
/// query's rows say nothing about a statement still running beside it.
#[tokio::test]
async fn a_superseded_query_the_server_kept_running_is_said() {
    for still_running in [true, false] {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        let (tx, _rx) = mpsc::channel::<Msg>(8);
        start_query(&mut a, &tx, "UPDATE t SET a = 1".into());
        let old = a.running.as_ref().expect("running").0.clone();
        let origin = a.origin(&a.active.clone());
        start_query(&mut a, &tx, "SELECT 2".into());

        let reply = Work::Query(Box::new(QueryReply {
            id: old,
            tab: 1,
            result: query::Outcome::Sql(Err(
                "cancelled, but the server may still be running it: refused".into(),
            )),
            still_running,
        }));
        apply_t(&mut a, Msg::Work(origin, reply));

        assert!(a.running.is_some() && a.result_error.is_none());
        assert_eq!(
            a.status.contains("may still be running"),
            still_running,
            "still_running={still_running}: {}",
            a.status
        );
    }
}

fn connect(a: &mut App, name: &str) {
    let g = a.invalidate(name);
    apply_t(a, Msg::Work(g, Work::Connected(name.into(), test_db())));
}

fn answer_here(a: &mut App, id: &str, text: &str) {
    let tab = a.current_tab_id();
    let here = a.origin(&a.active.clone());
    apply_t(a, Msg::Work(here, query_reply(id, tab, Ok(rows_of(text)))));
}

/// A second database's buffer was parked under `pg-dev/other` and taken
/// back under `pg-dev`, so leaving it and coming back showed the
/// profile's text and grid, and what you had there was never seen again.
#[tokio::test]
async fn a_second_database_keeps_its_text_and_rows_across_a_switch() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    connect(&mut a, "pg-dev");
    a.editor = EditorState::new(Lines::from("SELECT on_pg_dev"));
    answer_here(&mut a, "q1", "pg-dev rows");

    connect(&mut a, "pg-dev/other");
    // the profile's rows are another database's, and leave the screen
    assert!(a.result.rows.is_empty(), "{:?}", a.result.rows);
    a.editor = EditorState::new(Lines::from("SELECT on_other"));
    answer_here(&mut a, "q2", "other rows");

    connect(&mut a, "ch-dev");
    connect(&mut a, "pg-dev/other");
    assert_eq!(a.sql(), "SELECT on_other");
    assert_eq!(a.result.rows, vec![vec!["other rows".to_string()]]);

    connect(&mut a, "pg-dev");
    assert_eq!(a.sql(), "SELECT on_pg_dev");
    assert_eq!(a.result.rows, vec![vec!["pg-dev rows".to_string()]]);
}

/// A result for a second database you have left waits in its tab, as
/// any other connection's does. It used to be dropped, since it would
/// have been parked under a key nothing took back.
#[tokio::test]
async fn a_late_result_for_a_second_database_waits_in_its_tab() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    connect(&mut a, "pg-dev/other");
    let tab = a.current_tab_id();
    let there = a.origin("pg-dev/other");
    connect(&mut a, "pg-dev");

    apply_t(
        &mut a,
        Msg::Work(there, query_reply("q1", tab, Ok(rows_of("late")))),
    );
    assert!(
        a.result.rows.is_empty(),
        "drawn on pg-dev: {:?}",
        a.result.rows
    );
    assert!(a.status.contains("in pg-dev/other tab 1"), "{}", a.status);

    connect(&mut a, "pg-dev/other");
    assert_eq!(a.result.rows, vec![vec!["late".to_string()]]);
}
#[tokio::test]
async fn a_transaction_spans_tabs_and_stays_out_of_catalog_connections() {
    let path = std::env::temp_dir().join(format!("adit-tui-session-{}.db", std::process::id()));
    std::fs::File::create(&path).unwrap();
    let db = Arc::new(
        Db::sqlite(path.to_str().unwrap(), Access::ReadWrite)
            .await
            .unwrap(),
    );
    db.query("CREATE TABLE t (a int)").await.unwrap();
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.dbs.insert(a.active.clone(), db.clone());
    a.access = Access::ReadWrite;
    let (tx, mut rx) = mpsc::channel(8);
    for sql in ["BEGIN", "INSERT INTO t VALUES (1)", "ROLLBACK"] {
        super::super::query::start_query(&mut a, &tx, sql.into());
        let msg = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        apply(&mut a, msg, &tx);
        assert!(a.result_error.is_none(), "{}: {:?}", sql, a.result_error);
        if sql == "BEGIN" {
            assert!(render(&mut a, 110, 24).contains("shared session"));
            press(&mut a, " t");
            assert_eq!(a.tab_position(), (2, 2));
        }
        if sql.starts_with("INSERT") {
            assert_eq!(
                db.query("SELECT count(*) FROM t").await.unwrap().rows[0][0],
                "0"
            );
        }
    }
    assert_eq!(
        db.query("SELECT count(*) FROM t").await.unwrap().rows[0][0],
        "0"
    );
    let mut reg = crate::conn::Registry::with_connection(&a.active, db.clone());
    reg.release_all_but("another-profile");
    assert_eq!(
        reg.close_idle(std::time::Duration::ZERO).await,
        Vec::<String>::new()
    );
    super::super::query::start_query(&mut a, &tx, "BEGIN".into());
    apply(&mut a, rx.recv().await.unwrap(), &tx);
    super::super::query::start_query(&mut a, &tx, "INSERT INTO t VALUES (2)".into());
    apply(&mut a, rx.recv().await.unwrap(), &tx);
    let reg = Arc::new(Mutex::new(reg));
    disconnect(&mut a, &reg, &tx, "ch-dev".into());
    assert!(
        a.confirm
            .as_ref()
            .unwrap()
            .question
            .contains("lose uncommitted work")
    );
    press(&mut a, "n");
    request_access(&mut a, &reg, &tx, Access::ReadOnly);
    assert!(
        a.confirm
            .as_ref()
            .unwrap()
            .question
            .contains("loses uncommitted work")
    );
    press(&mut a, "n");
    assert_eq!(
        db.query_session_cancellable(
            "SELECT count(*) FROM t",
            "still-open",
            &CancellationToken::new(),
            crate::db::QUERY_TIMEOUT
        )
        .await
        .unwrap()
        .rows[0][0],
        "1"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), db.close())
        .await
        .unwrap();
    let reopened = Db::sqlite(path.to_str().unwrap(), Access::ReadWrite)
        .await
        .unwrap();
    assert_eq!(
        reopened.query("SELECT count(*) FROM t").await.unwrap().rows[0][0],
        "0"
    );
    reopened.close().await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn a_busy_sql_session_is_not_superseded_from_another_tab() {
    let path = std::env::temp_dir().join(format!("adit-tui-busy-{}.db", std::process::id()));
    std::fs::File::create(&path).unwrap();
    let db = Arc::new(
        Db::sqlite(path.to_str().unwrap(), Access::ReadWrite)
            .await
            .unwrap(),
    );
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.dbs.insert(a.active.clone(), db.clone());
    let cancel = CancellationToken::new();
    a.running = Some(("original".into(), cancel.clone()));
    press(&mut a, " t");
    let (tx, mut rx) = mpsc::channel(8);
    super::super::query::start_query(&mut a, &tx, "COMMIT".into());
    assert!(a.status.contains("SQL session is busy"));
    assert_eq!(a.running.as_ref().unwrap().0, "original");
    assert!(!cancel.is_cancelled());
    assert!(rx.try_recv().is_err());
    db.close().await;
    std::fs::remove_file(path).unwrap();
}

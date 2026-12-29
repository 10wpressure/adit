use super::selection::{on, reply};
use super::*;
use crate::db::{Creds, PageResult};

fn table(db: Db, name: &str) -> App {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.active = "pg-dev".into();
    a.profiles[0].name.clone_from(&a.active);
    a.dbs.insert("pg-dev".into(), Arc::new(db));
    a.workspace.expand("pg-dev");
    reply(&mut a, "pg-dev", Work::Databases(vec!["adit_dev".into()]));
    reply(
        &mut a,
        "pg-dev",
        Work::Schemas("adit_dev".into(), vec!["public".into()]),
    );
    reply(
        &mut a,
        "pg-dev",
        complete_tables(Parent::schema("adit_dev", "public"), vec![name.into()]),
    );
    on(&mut a, &format!("pg-dev:adit_dev.public.{name}"));
    a
}

fn pending(a: &mut App, result: Result<QueryResult, String>) -> Msg {
    let id = a.running.as_ref().expect("running").0.clone();
    let result = query::Outcome::Browse(result.map(PageResult::new));
    Msg::Work(
        a.origin(&a.active),
        Work::Query(Box::new(QueryReply {
            id,
            tab: a.current_tab_id(),
            result,
            still_running: false,
        })),
    )
}

fn grid(value: &str) -> QueryResult {
    QueryResult {
        columns: vec![("symbol".into(), "TEXT".into())],
        rows: vec![vec![value.into()]],
        ..Default::default()
    }
}

#[tokio::test]
async fn browse_keeps_sql_tabs_and_rejects_late_replies() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snap\"shots");
    a.result = grid("original");
    a.history.remember("select 42", "pg-dev");
    press(&mut a, "b");
    assert!(render(&mut a, 140, 28).contains(r#""public"."snap""shots""#));
    let msg = pending(&mut a, Ok(grid("good")));
    press(&mut a, " 1");
    apply_t(&mut a, msg);
    assert_eq!(a.sql(), "SELECT 1");
    assert_eq!(selected_cell(&a), Some("original"));
    press(&mut a, " 2]");
    assert!(a.status.contains("server order"));
    assert_eq!(a.history.len(), 1);
    press(&mut a, "r");
    let msg = pending(&mut a, Err("bad filter".into()));
    apply_t(&mut a, msg);
    assert_eq!(a.status, "bad filter");
    assert_eq!(selected_cell(&a), Some("good"));

    press(&mut a, "r");
    let cancelled = pending(&mut a, Ok(grid("cancelled")));
    let token = a.running.as_ref().expect("running").1.clone();
    press(&mut a, "\x1br");
    assert!(token.is_cancelled());
    let fresh = pending(&mut a, Ok(grid("fresh")));
    apply_t(&mut a, cancelled);
    assert_eq!(selected_cell(&a), Some("good"));
    apply_t(&mut a, fresh);
    assert_eq!(selected_cell(&a), Some("fresh"));
    press(&mut a, "r");
    let closed = pending(&mut a, Ok(grid("closed")));
    press(&mut a, " x t");
    apply_t(&mut a, closed);
    assert!(!a.content.is_browse() && a.result.rows.is_empty());
    press(&mut a, " 1");
    a.focus = Focus::Catalog;
    press(&mut a, "b");
    let stale = pending(&mut a, Ok(grid("stale")));
    a.invalidate("pg-dev");
    apply_t(&mut a, stale);
    assert!(a.running.is_none());
    assert_eq!(a.result.rows.len(), 0);
}

#[tokio::test]
async fn browse_applies_settings_and_rows_together_in_the_parked_tab() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
    a.history.remember("select 42", "pg-dev");
    a.result = grid("SQL row");
    press(&mut a, "b");
    let initial = pending(&mut a, Ok(grid("initial")));
    apply_t(&mut a, initial);

    press(&mut a, "f");
    arrow(&mut a);
    press(&mut a, "\tBTC\t");
    arrow(&mut a);
    press(&mut a, "\r");
    assert_eq!(selected_cell(&a), Some("initial"));
    assert!(!render(&mut a, 140, 28).contains("WHERE"));
    let mut rows = grid("BTC");
    rows.rows.resize(26, vec!["BTC".into()]);
    rows.truncated_cells.push((1, 0));
    let success = pending(&mut a, Ok(rows));
    press(&mut a, " 1");
    apply_t(&mut a, success);
    assert_eq!(a.sql(), "SELECT 1");
    assert_eq!(selected_cell(&a), Some("SQL row"));
    press(&mut a, " 2j");
    assert_eq!(a.row, 1);
    assert_eq!(a.result.rows.len(), 25);
    assert_eq!(a.result.truncated_cells, [(1, 0)]);
    let applied = a.content.page().summary(&a.result, 1, 0);
    assert!(applied.contains(r#"$2 (TEXT) = "BTC""#));
    assert!(applied.contains(r#"ORDER BY "symbol" ASC"#));

    press(&mut a, "fX\r");
    let failed = pending(&mut a, Err("rejected".into()));
    press(&mut a, " 1");
    apply_t(&mut a, failed);
    assert_eq!(selected_cell(&a), Some("SQL row"));
    assert!(!a.editing_browse());
    press(&mut a, " 2Y");
    assert!(a.editing_browse());
    assert!(render(&mut a, 140, 28).contains("BTCXY"));
    press(&mut a, "\x1b");
    assert_eq!(a.content.page().summary(&a.result, 1, 0), applied);
    assert_eq!(a.row, 1);
    assert_eq!(a.result.truncated_cells, [(1, 0)]);

    press(&mut a, "]");
    let mut partial = grid("partial");
    partial.cancelled = true;
    let cancelled = pending(&mut a, Ok(partial));
    apply_t(&mut a, cancelled);
    assert_eq!(a.row, 1);
    assert_eq!(a.content.page().summary(&a.result, 1, 0), applied);
    press(&mut a, "]");
    let late = pending(&mut a, Err("late error".into()));
    press(&mut a, "\x1b]");
    let retry = pending(&mut a, Ok(grid("last")));
    apply_t(&mut a, late);
    assert!(a.running.is_some());
    assert_eq!(a.row, 1);
    apply_t(&mut a, retry);
    assert_eq!(a.row, 0);
    assert_eq!(selected_cell(&a), Some("last"));
    assert_eq!(a.result.truncated_cells, [] as [(usize, usize); 0]);
    assert!(render(&mut a, 140, 28).contains("page 2 · next no"));
    assert_eq!(a.history.len(), 1);
    assert_eq!(a.history.back("", "pg-dev").unwrap().sql, "select 42");
}

#[tokio::test]
async fn browse_drops_errors_for_reused_tabs_and_replies_from_before_reconnect() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
    press(&mut a, "b");
    let closed = pending(&mut a, Err("closed tab".into()));
    let id = a.current_tab_id();
    press(&mut a, " x t");
    assert_ne!(id, a.current_tab_id());
    assert_eq!(a.tab_position(), (2, 2));
    a.result = grid("new SQL tab");
    apply_t(&mut a, closed);
    assert_eq!(selected_cell(&a), Some("new SQL tab"));
    assert!(a.result_error.is_none() && !a.content.is_browse());
    assert_ne!(a.status, "closed tab");

    a.focus = Focus::Catalog;
    press(&mut a, "b");
    let initial = pending(&mut a, Ok(grid("old page")));
    apply_t(&mut a, initial);
    press(&mut a, "r");
    let stale = pending(&mut a, Ok(grid("stale")));
    let old_error = pending(&mut a, Err("replaced connection".into()));
    let origin = a.invalidate("pg-dev");
    let db = Arc::new(Db::postgres_offline("adit_dev"));
    apply_t(
        &mut a,
        Msg::Work(origin, Work::Reopened(Access::ReadOnly, db)),
    );
    press(&mut a, "r");
    let current = pending(&mut a, Ok(grid("reconnected")));
    apply_t(&mut a, stale);
    assert!(a.running.is_some());
    assert_eq!(selected_cell(&a), Some("old page"));
    apply_t(&mut a, current);
    apply_t(&mut a, old_error);
    assert_ne!(a.status, "replaced connection");
    assert_eq!(selected_cell(&a), Some("reconnected"));
}

#[tokio::test]
async fn browse_lookahead_and_cell_caveats_follow_source_rows() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
    press(&mut a, "b");
    let mut r = grid("NULL");
    r.rows.resize(25, vec!["NULL".into()]);
    r.rows.push(vec!["hidden".into()]);
    r.nulls.resize(26, vec![]);
    r.nulls[0].push(0);
    r.nulls[25].push(0);
    r.unreadable = vec![(2, 0), (25, 0)];
    r.not_text = vec![(3, 0), (25, 0)];
    r.truncated_cells = vec![(4, 0), (25, 0)];
    let msg = pending(&mut a, Ok(r));
    apply_t(&mut a, msg);
    assert_eq!(a.result.rows.len(), 25);
    assert_eq!(a.result.nulls.len(), 25);
    assert_eq!(a.result.unreadable, [(2, 0)]);
    assert_eq!(a.result.not_text, [(3, 0)]);
    assert_eq!(a.result.truncated_cells, [(4, 0)]);
    assert!(!csv::encode(&a.result).contains("hidden"));
    assert!(with_caveats(String::new(), &a.result).contains("SQL NULL"));
    assert!(render(&mut a, 120, 25).contains("SQL NULL"));
    press(&mut a, "j");
    assert!(render(&mut a, 120, 25).contains("\"NULL\""));
    assert_eq!(yank_target(&a), Some(("cell", "NULL".into(), false)));
    press(&mut a, "j");
    assert!(render(&mut a, 120, 25).contains("unreadable"));
    press(&mut a, "j");
    assert!(
        a.content
            .page()
            .summary(&a.result, a.row, 0)
            .ends_with("invalid UTF-8")
    );
    press(&mut a, "j");
    assert!(
        a.content
            .page()
            .summary(&a.result, a.row, 0)
            .ends_with("truncated")
    );
    assert_eq!(selected_row(&a), Some(("NULL".into(), 1)));
    press(&mut a, "Gr");
    let mut capped = grid("short");
    capped.truncated = true;
    let msg = pending(&mut a, Ok(capped));
    apply_t(&mut a, msg);
    assert_eq!((a.row, a.row_offset, a.col_offset), (0, 0, 0));
    assert!(render(&mut a, 120, 25).contains("next unknown"));
    assert!(!press(&mut a, "f\tq й\x1b"));
    assert!(!a.editing_browse());
    a.history.remember("select 42", "pg-dev");
    press(&mut a, " [");
    assert_eq!(a.sql(), "select 42");
    press(&mut a, " 2");
    assert_eq!(selected_cell(&a), Some("short"));
}

#[tokio::test]
async fn browse_field_navigation_wraps_and_only_value_accepts_text() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
    browse_rows(&mut a);
    let summary = |a: &App| a.content.page().summary(&a.result, 0, 0);
    let (tx, _rx) = mpsc::channel(8);
    press(&mut a, "f");
    keys::handle_paste(&mut a, "ignored", &tx);
    press_keys(
        &mut a,
        &[KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)],
    );
    arrow(&mut a);
    assert!(summary(&a).contains("Then    — ▶ DESC ◀"));
    press_keys(&mut a, &[KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)]);
    arrow(&mut a);
    assert!(summary(&a).contains("Then    ▶ symbol TEXT ◀ DESC"));
    press(&mut a, "\t\t");
    assert!(summary(&a).contains("Filter  ▶ — ◀"));
    arrow(&mut a);
    press_keys(&mut a, &[KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)]);
    assert!(!press(&mut a, "q й"));
    keys::handle_paste(&mut a, "乙\r\n\"x\"\x1b\n", &tx);
    assert!(summary(&a).contains(r#"▶ "q й乙 \"x\"\u{1b}" ◀"#));
    press_keys(&mut a, &[key('u', true)]);
    press(&mut a, "BTC\t");
    arrow(&mut a);
    assert!(summary(&a).contains("Order   ▶ symbol TEXT ◀ ASC"));
    press(&mut a, "\t");
    arrow(&mut a);
    assert!(summary(&a).contains("Order   symbol TEXT ▶ DESC ◀"));
    press_keys(&mut a, &[key('u', true)]);
    assert!(summary(&a).contains(r#"Filter  symbol TEXT = "BTC""#));
    press(&mut a, "\x1bf");
    assert!(summary(&a).contains(r#"Filter  ▶ — ◀ = """#));
    assert!(summary(&a).contains("Then    — ASC"));
}

#[tokio::test]
async fn browse_unsupported_filter_keeps_the_draft_and_last_page() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
    press(&mut a, "b");
    let mut rows = grid("{}");
    rows.columns[0] = ("doc\nname".into(), "JSONB".into());
    let msg = pending(&mut a, Ok(rows));
    apply_t(&mut a, msg);
    press(&mut a, "f");
    arrow(&mut a);
    press(&mut a, "\tbad\r");
    assert!(a.running.is_none() && a.status.contains("cannot filter JSONB"));
    assert!(
        a.content
            .page()
            .summary(&a.result, 0, 0)
            .contains(r#"doc\nname JSONB = ▶ "bad" ◀"#)
    );
    press(&mut a, "\x1b");
    assert!(!a.editing_browse() && a.status.is_empty());
    assert_eq!(selected_cell(&a), Some("{}"));
}

#[tokio::test]
async fn browse_requires_the_tables_own_read_only_postgres_connection() {
    for db in [Db::clickhouse_offline(), Db::postgres_offline("other")] {
        let mut a = table(db, "widgets");
        press(&mut a, "b");
        assert!(!a.content.is_browse() && a.running.is_none());
        assert_eq!(a.sql(), "SELECT 1");
    }
    let mut a = table(Db::postgres_offline("other"), "widgets");
    a.dbs.insert(
        "pg-dev/adit_dev".into(),
        Arc::new(Db::postgres_offline("adit_dev")),
    );
    let reg = open_registry(&a);
    let (tx, _rx) = mpsc::channel(8);
    a.switching_to = Some("other".into());
    keys::handle_key(&mut a, key_for('b'), &reg, &tx);
    assert_eq!(reg.lock().await.switched_to(), Some("pg-dev/adit_dev"));
    assert!(a.overtaken("other"));
    assert_eq!(a.active, "pg-dev/adit_dev");
    assert!(a.content.is_browse());
}

async fn fetch(a: &mut App, ch: char) {
    let reg = open_registry(a);
    let (tx, mut rx) = mpsc::channel(8);
    keys::handle_key(a, key_for(ch), &reg, &tx);
    assert!(a.running.is_some(), "{}", a.status);
    let msg = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("deadline")
        .expect("reply");
    apply(a, msg, &tx);
}

fn arrow(a: &mut App) {
    press_keys(a, &[KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)]);
}

fn check_page(a: &App, symbol: &str, low: i32, high: i32) {
    let expected = (low..=high)
        .rev()
        .map(|v| vec![symbol.to_owned(), v.to_string(), "on".into()])
        .collect::<Vec<_>>();
    assert_eq!(a.result.rows, expected, "{}", a.status);
}

#[tokio::test]
#[ignore = "requires the loopback PostgreSQL fixture from mise run up"]
async fn browse_postgres_pages() {
    const URL: &str = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
    let writable = Db::postgres(URL, Creds::default(), Access::ReadWrite)
        .await
        .expect("dev postgres");
    let mut refused = table(writable, "widgets");
    press(&mut refused, "b");
    assert!(!refused.content.is_browse() && refused.running.is_none());
    let fixture = sqlx::PgPool::connect(URL).await.expect("dev postgres");
    let name = format!("{}\"quoted", crate::db::new_query_id());
    let db = Db::postgres(URL, Creds::default(), Access::ReadOnly)
        .await
        .expect("verified read-only");
    let relation = db.quote(&["public", &name]);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE VIEW {relation} AS
        SELECT symbol, snapshot_time, current_setting('transaction_read_only') AS guard
        FROM (VALUES ('BTCUSDT'), ('ETHUSDT')) AS symbols(symbol)
        CROSS JOIN generate_series(1,63) AS times(snapshot_time)"
    )))
    .execute(&fixture)
    .await
    .expect("synthetic view");
    let mut a = table(db, &name);
    fetch(&mut a, 'b').await;
    assert_eq!(a.result.rows.len(), 25, "{}", a.status);
    press(&mut a, "f");
    arrow(&mut a);
    press(&mut a, "\tBTCUSDT\t");
    arrow(&mut a);
    arrow(&mut a);
    press(&mut a, "\t");
    arrow(&mut a);
    fetch(&mut a, '\r').await;
    check_page(&a, "BTCUSDT", 39, 63);
    fetch(&mut a, ']').await;
    check_page(&a, "BTCUSDT", 14, 38);
    let page = a.content.page();
    let summary = page.summary(&a.result, 0, 0);
    assert!(
        summary.contains(r#"WHERE "symbol" = $2 ORDER BY "snapshot_time" DESC LIMIT 26 OFFSET $1"#)
    );
    assert!(summary.contains(r#"$1 = 25 · $2 (TEXT) = "BTCUSDT""#));
    fetch(&mut a, ']').await;
    check_page(&a, "BTCUSDT", 1, 13);
    press(&mut a, "]");
    assert!(a.running.is_none());
    fetch(&mut a, '[').await;
    check_page(&a, "BTCUSDT", 14, 38);
    press(&mut a, "f");
    press_keys(&mut a, &[key('u', true)]);
    press(&mut a, "ETHUSDT");
    fetch(&mut a, '\r').await;
    check_page(&a, "ETHUSDT", 39, 63);
    fetch(&mut a, 'r').await;
    check_page(&a, "ETHUSDT", 39, 63);
    press(&mut a, "f' OR true --");
    fetch(&mut a, '\r').await;
    assert_eq!(a.result.rows.len(), 0);
    assert_eq!(a.result.columns.len(), 3);
    assert!(
        a.content
            .page()
            .summary(&a.result, 0, 0)
            .contains("next no")
    );
    press(&mut a, "f");
    press_keys(
        &mut a,
        &[
            key('u', true),
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        ],
    );
    arrow(&mut a);
    press(&mut a, "\t42\t\t\t");
    arrow(&mut a);
    fetch(&mut a, '\r').await;
    assert_eq!(a.result.rows.len(), 2, "{}", a.status);
    assert_eq!(a.result.rows[0][0], "BTCUSDT");
    assert_eq!(a.result.rows[1][0], "ETHUSDT");
    press(&mut a, "fx\r");
    assert!(a.running.is_none(), "invalid filters fail before checkout");
    assert!(a.editing_browse());
    assert_eq!(a.result.rows.len(), 2);
    press(&mut a, "\x1b");
    fetch(&mut a, 'r').await;
    assert_eq!(a.result.rows.len(), 2);
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP VIEW {relation}")))
        .execute(&fixture)
        .await
        .expect("cleanup");
}

fn browse_rows(a: &mut App) {
    a.focus = Focus::Catalog;
    press(a, "b");
    let msg = pending(a, Ok(grid("private row")));
    apply_t(a, msg);
}

#[tokio::test]
async fn clearing_the_grid_keeps_browse_identity_and_its_own_draft() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
    a.content = Content::sql("select unfinished");
    browse_rows(&mut a);
    let tab = a.current_tab_id();
    press(&mut a, "f");
    arrow(&mut a);
    press(&mut a, "\tabc");
    a.clear_grid();
    assert!(a.editing_browse());
    a.tab(TabAction::Go(1));
    assert_eq!(a.sql(), "select unfinished");
    assert!(!a.editing_browse());
    a.tabs.get_mut("pg-dev").unwrap().clear_grids();
    press(&mut a, " 2d");
    assert!(render(&mut a, 130, 25).contains("abcd"));
    press(&mut a, "\x1bi");
    press_keys(&mut a, &[key('e', true)]);
    assert_eq!(a.current_tab_id(), tab);
    assert!(a.content.as_sql().is_none());
    assert!(a.running.is_none() && a.result.rows.is_empty());
    assert_eq!(a.unsaved(), 1);
    assert_eq!(a.history.len(), 0);
}

#[tokio::test]
async fn preview_and_history_from_browse_use_sql_tabs_and_respect_the_limit() {
    let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
    browse_rows(&mut a);
    let tab = a.current_tab_id();
    a.focus = Focus::Catalog;
    press(&mut a, "\r");
    assert_eq!(a.tab_position(), (3, 3));
    assert!(a.sql().contains(r#""public"."snapshots""#));
    let preview = a.sql();
    let id = a.running.as_ref().unwrap().0.clone();
    let reply = query_reply(&id, a.current_tab_id(), Ok(grid("SQL row")));
    press(&mut a, " 2");
    let origin = a.origin("pg-dev");
    apply_t(&mut a, Msg::Work(origin, reply));
    assert_eq!(selected_cell(&a), Some("private row"));
    press(&mut a, " [");
    assert_eq!(a.tab_position(), (4, 4));
    assert_eq!(a.sql(), preview);
    assert!(!a.replaceable());
    press(&mut a, " 3");
    assert_eq!(selected_cell(&a), Some("SQL row"));
    for _ in 4..crate::ui::tabs::MAX {
        a.tab(TabAction::New);
    }
    press(&mut a, " 2 [");
    assert!(a.status.contains("limit"));
    a.focus = Focus::Catalog;
    press(&mut a, "\r");
    assert!(a.status.contains("limit"));
    assert_eq!(a.current_tab_id(), tab);
    assert!(a.content.is_browse() && a.running.is_none());
    assert_eq!(selected_cell(&a), Some("private row"));
}

#[tokio::test]
async fn connection_changes_expire_live_and_parked_browse_tabs_but_keep_sql() {
    for change in ["disconnect", "access", "idle", "target", "removed"] {
        let mut a = table(Db::postgres_offline("adit_dev"), "snapshots");
        a.content = Content::sql("select unfinished");
        a.result = grid("SQL result");
        browse_rows(&mut a);
        press(&mut a, "f");
        arrow(&mut a);
        press(&mut a, "\tprivate filter");
        a.tab(TabAction::Go(1));
        browse_rows(&mut a);
        let last = a.current_tab_id();
        match change {
            "disconnect" => {
                let reg = open_registry(&a);
                let (tx, _rx) = mpsc::channel(8);
                close_now(&mut a, &reg, &tx, "pg-dev".into());
            }
            "access" => {
                let origin = a.invalidate("pg-dev");
                apply_t(
                    &mut a,
                    Msg::Work(origin, Work::Reopened(Access::ReadWrite, test_db())),
                );
            }
            "idle" => apply_t(&mut a, Msg::Closed(vec!["pg-dev".into()], ClosedBy::Idle)),
            _ => {
                let mut rows = a.profiles.clone();
                if change == "target" {
                    rows[0].target = "another server".into();
                } else {
                    rows.remove(0);
                }
                profiles_reloaded(&mut a, rows);
            }
        }
        assert_eq!(a.current_tab_id(), last);
        for n in [3, 2] {
            if n == 2 {
                a.tab(TabAction::Go(n));
            }
            assert!(
                matches!(a.content, Content::ExpiredBrowse),
                "{change} tab {n}"
            );
            assert!(a.result.rows.is_empty() && !a.editing_browse());
            let screen = render(&mut a, 140, 28);
            assert!(screen.contains("Connection changed") && !screen.contains("private"));
            press(&mut a, "fri");
            assert!(a.running.is_none() && a.content.as_sql().is_none());
        }
        press(&mut a, " 1");
        assert_eq!(a.sql(), "select unfinished");
        assert_eq!(a.unsaved(), 1);
        if change == "access" {
            assert_eq!(selected_cell(&a), Some("SQL result"));
        }
    }
}

#[tokio::test]
async fn a_replaced_profile_rejects_a_parked_secondary_database_reply() {
    let mut a = table(Db::postgres_offline("main"), "snapshots");
    let conn = "pg-dev/adit_dev";
    a.dbs
        .insert(conn.into(), Arc::new(Db::postgres_offline("adit_dev")));
    browse_rows(&mut a);
    press(&mut a, "r");
    let late = pending(&mut a, Ok(grid("old server")));
    let before = a.epoch(conn);
    a.swap_buffer("ch-dev");
    a.active = "ch-dev".into();
    a.content = Content::sql("select other");
    a.result = grid("unrelated");
    let mut rows = a.profiles.clone();
    rows[0].target = "new server".into();
    profiles_reloaded(&mut a, rows);
    assert_ne!(a.epoch(conn), before);
    apply_t(&mut a, late);
    assert_eq!(selected_cell(&a), Some("unrelated"));
    assert_eq!(a.sql(), "select other");
    a.swap_buffer(conn);
    assert!(matches!(a.content, Content::ExpiredBrowse));
    assert_eq!(a.result.rows.len(), 0);
}

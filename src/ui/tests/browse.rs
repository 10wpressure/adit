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
        Work::Tables("adit_dev".into(), "public".into(), vec![name.into()]),
    );
    on(&mut a, &format!("pg-dev:adit_dev.public.{name}"));
    a
}

fn pending(a: &mut App, result: Result<QueryResult, String>) -> Msg {
    let id = a.running.as_ref().expect("running").0.clone();
    let mut page = a.browse.clone().expect("Browse");
    let result = result.map(|r| page.received(PageResult::new(r)));
    Msg::Work(
        a.origin(&a.active),
        Work::Query(Box::new(QueryReply {
            page: Some(page),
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
    assert!(a.browse.is_none() && a.result.rows.is_empty());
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
    press(&mut a, "jj");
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
async fn browse_requires_the_tables_own_read_only_postgres_connection() {
    for db in [Db::clickhouse_offline(), Db::postgres_offline("other")] {
        let mut a = table(db, "widgets");
        press(&mut a, "b");
        assert!(a.browse.is_none() && a.running.is_none());
        assert_eq!(a.sql(), "SELECT 1");
    }
    let mut a = table(Db::postgres_offline("other"), "widgets");
    a.dbs.insert(
        "pg-dev/adit_dev".into(),
        Arc::new(Db::postgres_offline("adit_dev")),
    );
    let reg = Arc::new(Mutex::new(Registry::new(crate::config::Config::default())));
    let (tx, _rx) = mpsc::channel(8);
    a.switching_to = Some("other".into());
    keys::handle_key(&mut a, key_for('b'), &reg, &tx);
    tokio::task::yield_now().await;
    assert_eq!(reg.lock().await.switched_to(), Some("pg-dev/adit_dev"));
    assert!(a.overtaken("other"));
    assert_eq!(a.active, "pg-dev/adit_dev");
    assert!(a.browse.is_some());
}

async fn fetch(a: &mut App, ch: char) {
    let reg = Arc::new(Mutex::new(Registry::new(crate::config::Config::default())));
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
    assert!(refused.browse.is_none() && refused.running.is_none());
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
    let page = a.browse.as_ref().unwrap();
    let summary = page.summary(&a.result, 0, 0);
    assert!(summary.contains(page.request.sql()));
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
        a.browse
            .as_ref()
            .unwrap()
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

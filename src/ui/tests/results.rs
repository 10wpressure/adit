//! The results grid: widths, clipping, escaping and copying.

use super::*;

#[test]
fn wide_chars_are_clipped_to_the_column() {
    // column is 6 cells; 日本語日本語 is 6 chars = 12 cells
    let r = QueryResult {
        columns: vec![("c".into(), String::new())],
        rows: vec![vec!["日本語日本語".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.widths = vec![6];
    let out = render(&mut a, 60, 20);
    let line = out.lines().find(|l| l.contains('日')).unwrap_or("");
    let cjk = line
        .chars()
        .filter(|c| *c == '日' || *c == '本' || *c == '語')
        .count();
    assert!(cjk <= 3, "wrote {cjk} wide glyphs into a 6-cell column");
}
#[test]
fn long_ascii_is_clipped_to_the_column() {
    let r = QueryResult {
        columns: vec![("c".into(), String::new())],
        rows: vec![vec!["x".repeat(500)]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.widths = vec![10];
    let out = render(&mut a, 60, 20);
    let worst = out.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    assert!(
        worst <= 60,
        "a line ran to {worst} cells in a 60-cell terminal"
    );
}
/// The bug behind the leftover glyphs. A raw TAB moves the terminal's cursor
/// to the next tab stop, so the rest of the line lands in cells ratatui does
/// not know it wrote; the diff never corrects them, and the mess survives
/// until a resize forces a full repaint. No control character may reach the
/// buffer.
#[test]
fn control_characters_never_reach_the_terminal() {
    let hostile = QueryResult {
        columns: vec![("na\tme".into(), "String".into())],
        rows: vec![
            vec!["line1\nline2\tline3".into()],
            vec!["esc\x1b[31mred".into()],
            vec!["cr\rback".into()],
            vec!["nul\0byte".into()],
        ],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, hostile);
    let out = render(&mut a, 90, 20);
    for (i, c) in out.chars().enumerate() {
        assert!(
            !c.is_control() || c == '\n',
            "control U+{:04X} reached the buffer at {i}",
            c as u32
        );
    }
    assert!(out.contains(r"\t"), "the tab was dropped rather than shown");
    assert!(
        out.contains(r"\n"),
        "the newline was dropped rather than shown"
    );
    assert!(
        out.contains(r"\u{1b}"),
        "the escape was dropped rather than shown"
    );
}
/// Widths are measured on what is drawn, or an escaped cell overflows its
/// column and the same desync happens a different way.
#[test]
fn widths_measure_the_escaped_form() {
    let r = QueryResult {
        columns: vec![("c".into(), String::new())],
        rows: vec![vec!["a\tb".into()]],
        ..Default::default()
    };
    // "a\tb" is 3 chars raw but renders as 4
    assert!(draw::column_widths(&r)[0] >= 4);
}
#[test]
fn ordinary_text_is_untouched_and_not_reallocated() {
    let s = "Ünïcödé — 日本語 — عربى 🙂";
    assert!(matches!(draw::display(s), std::borrow::Cow::Borrowed(_)));
    assert_eq!(draw::display(s), s);
}
/// An error message comes from the server too. The cells were escaped; the
/// status line rendered whatever the server said, straight through.
#[test]
fn an_error_message_cannot_write_escape_sequences() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Status("boom \x1b[2J\x07 and a \ttab".into())),
    );
    let out = render(&mut a, 120, 24);
    for c in out.chars() {
        assert!(
            !c.is_control() || c == '\n',
            "control U+{:04X} reached the buffer from an error message",
            c as u32
        );
    }
    assert!(out.contains(r"\u{1b}"), "the escape was dropped, not shown");
}
/// `SELECT 1, 1` and `SELECT 1 AS "", 2 AS ""` are legal. Columns are
/// positional here, so duplicates must stay distinct rather than collapsing.
#[test]
fn duplicate_and_empty_column_names_stay_separate() {
    let r = QueryResult {
        columns: vec![
            ("n".into(), "Int64".into()),
            ("n".into(), "Int64".into()),
            (String::new(), "Int64".into()),
        ],
        rows: vec![vec!["1".into(), "2".into(), "3".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    assert_eq!(a.widths.len(), 3, "a column was lost");
    let out = render(&mut a, 100, 16);
    let row = out
        .lines()
        .find(|l| l.contains('1') && l.contains('2') && l.contains('3'))
        .unwrap_or_default();
    assert!(!row.is_empty(), "the row did not render:\n{out}");
}
/// An empty result still has to describe its shape, or "no rows" and
/// "no columns" become indistinguishable.
#[test]
fn an_empty_result_keeps_its_columns() {
    let r = QueryResult {
        columns: vec![("id".into(), "Int64".into())],
        rows: Vec::new(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    assert_eq!(a.widths.len(), 1);
    assert!(render(&mut a, 60, 12).contains("id"));
}
/// The point of sanitising at render time: what is drawn is escaped, what
/// is copied is the value. A clipboard full of `\t` would be useless.
#[test]
fn a_copied_cell_is_the_value_not_what_was_drawn() {
    let raw = "line1\nline2\tline3";
    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: vec![vec![raw.to_string()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.row = 0;

    assert_eq!(selected_cell(&a), Some(raw), "the escaped form was copied");
    // and the drawn form is still escaped
    assert!(render(&mut a, 80, 12).contains(r"\t"));
}
#[test]
fn copying_follows_the_horizontal_position() {
    let r = QueryResult {
        columns: vec![("a".into(), "T".into()), ("b".into(), "T".into())],
        rows: vec![vec!["first".into(), "second".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.row = 0;
    assert_eq!(selected_cell(&a), Some("first"));
    a.col_offset = 1;
    assert_eq!(selected_cell(&a), Some("second"));
}
/// Tab separated so it pastes into a spreadsheet and survives commas in the
/// data, which `torture` has.
#[test]
fn a_copied_row_is_tab_separated() {
    let r = QueryResult {
        columns: vec![("a".into(), "T".into()), ("b".into(), "T".into())],
        rows: vec![vec!["x,y".into(), "z".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.row = 0;
    assert_eq!(selected_row(&a), Some(("x,y\tz".into(), 0)));
}

fn one_row(cells: &[&str]) -> App {
    let r = QueryResult {
        columns: cells.iter().map(|_| ("c".into(), "T".into())).collect(),
        rows: vec![cells.iter().map(|c| (*c).to_owned()).collect()],
        ..Default::default()
    };
    app_with(Focus::Results, EditorMode::Normal, r)
}

/// The cap cuts cells, not rows: a cut cell in the middle of a row used
/// to report a clean copy, since only the end of the joined row was
/// looked at.
#[test]
fn a_copied_row_with_a_cut_cell_in_the_middle_says_so() {
    let cut = format!("long{}", crate::db::ELIDED);
    let mut a = one_row(&["a", &cut, "z"]);
    a.result.truncated_cells.push((0, 1));
    let (text, n) = selected_row(&a).expect("a row");
    assert_eq!(n, 1);
    let said = crate::ui::clip::describe_row(&text, n);
    assert!(said.contains("1 cell cut by the size cap"), "{said}");
}

/// A tab inside a value used to split it into two cells on paste, and a
/// line break into two rows. Quoted, as spreadsheets read a pasted cell.
#[test]
fn a_cell_holding_a_tab_or_a_line_break_stays_one_cell() {
    let a = one_row(&["a\tb", "c\nd", "e"]);
    let (text, _) = selected_row(&a).expect("a row");
    assert_eq!(text, "\"a\tb\"\t\"c\nd\"\te");
}

/// Quoting is only for what would otherwise break: a plain value with a
/// quote in it pastes as itself.
#[test]
fn a_plain_cell_with_quotes_is_copied_as_it_is() {
    let a = one_row(&["say \"hi\"", "\"x\ty\""]);
    let (text, _) = selected_row(&a).expect("a row");
    assert_eq!(text, "say \"hi\"\t\"\"\"x\ty\"\"\"");
}
#[test]
fn copying_an_empty_result_says_so_rather_than_panicking() {
    let mut a = app(Focus::Results, EditorMode::Normal);
    assert_eq!(selected_cell(&a), None);
    assert_eq!(selected_row(&a), None);
    a.row = 5;
    assert_eq!(selected_cell(&a), None, "an out-of-range row was accepted");
}

/// `s` is for a table. Pressed on a database it has to say so rather than
/// quietly doing nothing, which is how the catalog looked before the
/// layout fix and is exactly as confusing.
#[test]
fn structure_on_a_database_explains_itself() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["adit_dev".into()])),
    );
    press(&mut a, "s");
    assert!(
        a.status.contains("structure is for a table"),
        "got {:?}",
        a.status
    );
    assert!(!a.busy, "nothing should have been fetched");
}

/// On a table it starts the fetch, and — the part worth pinning — it does
/// not take over `running`, so pressing `s` never cancels the query the
/// user started and `esc` still reaches that query.
#[tokio::test]
async fn structure_on_a_table_does_not_touch_the_running_query() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["adit_dev".into()])),
    );
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Tables("adit_dev".into(), "adit_dev".into(), vec!["users".into()]),
        ),
    );
    // put the cursor on the table rather than counting rows: the tables
    // reply expands its database on arrival, so the row numbers depend
    // on something this test is not about
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
    let at =
        a.workspace
            .rows()
            .iter()
            .position(|r| match r.kind {
                crate::ui::workspace::RowKind::Node(i) => {
                    matches!(a.catalogs[&r.profile].nodes[i], catalog::Node::Table { .. })
                }
                crate::ui::workspace::RowKind::Connection
                | crate::ui::workspace::RowKind::Group(_) => false,
            })
            .expect("a table row");
    a.workspace.state.select(Some(at));

    let token = tokio_util::sync::CancellationToken::new();
    a.running = Some(("q1".into(), token.clone()));

    press(&mut a, "s");
    assert!(a.status.contains("adit_dev.users"), "got {:?}", a.status);
    assert!(a.busy);
    assert!(a.running.is_some(), "s must not clear the running query");
    assert!(!token.is_cancelled(), "s must not cancel the running query");
}

#[test]
fn exporting_nothing_says_so() {
    let mut a = app(Focus::Results, EditorMode::Normal);
    a.result = QueryResult::default();
    a.widths = draw::column_widths(&a.result);
    press(&mut a, "e");
    assert_eq!(a.status, "nothing to export");
    press(&mut a, "w");
    assert_eq!(a.status, "nothing to export");
}

/// A file export never replaces one that is already there — the name
/// carries a timestamp only to the second, so two exports in the same
/// second must not cost the user the first one.
#[test]
fn a_second_export_does_not_overwrite_the_first() {
    let dir = std::env::temp_dir().join(format!("adit-csv-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");

    let first = write_new(&dir, "adit-x.csv", "a\n1\n").expect("first write");
    let second = write_new(&dir, "adit-x.csv", "a\n2\n").expect("second write");
    assert_ne!(first, second, "the second export reused the first name");
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "a\n1\n");
    assert_eq!(std::fs::read_to_string(&second).unwrap(), "a\n2\n");

    std::fs::remove_dir_all(&dir).ok();
}

/// A truncated result must not export as though it were whole. This is
/// the failure the caveats exist for.
#[test]
fn a_truncated_export_says_it_is_truncated() {
    let mut a = app(Focus::Results, EditorMode::Normal);
    a.result.truncated = true;
    let dir = std::env::temp_dir().join(format!("adit-csv-t-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let text = crate::ui::csv::encode(&a.result);
    let path = write_new(&dir, "adit-t.csv", &text).expect("write");
    let said = with_caveats(format!("wrote to {path}"), &a.result);
    assert!(said.contains("not the whole result"), "got {said:?}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A real NULL and the text `NULL` are the same in a CSV, so an export
/// holding one says so, as `adit query -f csv` does.
#[test]
fn an_export_with_a_null_says_it_reads_as_text() {
    let mut r = QueryResult {
        columns: vec![("v".into(), "TEXT".into())],
        ..Default::default()
    };
    r.push_row(vec!["NULL".into()], vec![0]);
    let said = with_caveats("wrote".into(), &r);
    assert!(said.contains("SQL NULL is written as NULL"), "{said}");

    // and the text NULL alone is not one
    let mut text = QueryResult {
        columns: vec![("v".into(), "TEXT".into())],
        ..Default::default()
    };
    text.push_row(vec!["NULL".into()], vec![]);
    assert_eq!(with_caveats("wrote".into(), &text), "wrote");
}

/// The bug that shipped: every failed statement on Postgres, MySQL and
/// SQLite drew `running query` and nothing else, because the error was
/// formatted with `{e}` and the backends wrap it in that context. Driven
/// through the real spawn path against a real engine, so it cannot pass
/// by asserting on a string the test wrote itself.
#[tokio::test]
async fn a_failed_query_shows_the_reason_the_server_gave() {
    let dir = std::env::temp_dir().join(format!("adit-failed-query-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("empty.db");
    // an empty file is a valid, empty SQLite database
    std::fs::File::create(&path).expect("create");
    let db = Arc::new(
        Db::sqlite(&path.to_string_lossy(), Access::ReadWrite)
            .await
            .expect("open"),
    );
    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Editor, EditorMode::Normal);
    let origin = a.origin(&a.active.clone());

    spawn_query(
        &db,
        &tx,
        query::Request::Sql("SELECT * FROM missing_table".into()),
        "q1".into(),
        1,
        CancellationToken::new(),
        origin,
    );
    let reply = rx.recv().await.expect("a reply");
    apply_t(&mut a, reply);

    let screen = render(&mut a, 100, 24);
    assert!(
        screen.contains("no such table"),
        "the reason was dropped:\n{screen}"
    );
    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The previous grid left on screen under a failed query reads as that
/// query's answer.
#[test]
fn a_failed_query_replaces_the_last_result() {
    let r = QueryResult {
        columns: vec![("id".into(), "Int64".into())],
        rows: vec![vec!["stale-row".into()]],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    let g = a.origin(&a.active.clone());
    let why = "running query: permission denied for table efx_mappings";
    apply_t(&mut a, Msg::Work(g, query_reply("q1", 1, Err(why.into()))));

    let screen = render(&mut a, 80, 16);
    assert!(screen.contains("permission denied"), "{screen}");
    assert!(screen.contains("query failed"), "{screen}");
    assert!(
        !screen.contains("stale-row"),
        "the old rows survived:\n{screen}"
    );
    // y takes the whole message, not whatever the pane had room for
    assert_eq!(yank_target(&a), Some(("error", why.to_string(), false)));
}

/// The error stands in for a result, so the next result replaces it.
#[test]
fn the_next_result_clears_a_failure() {
    let mut a = app(Focus::Results, EditorMode::Normal);
    let g = a.origin(&a.active.clone());
    apply_t(
        &mut a,
        Msg::Work(g.clone(), query_reply("q1", 1, Err("boom".into()))),
    );
    assert!(a.result_error.is_some());
    let ok = QueryResult {
        columns: vec![("n".into(), "Int64".into())],
        rows: vec![vec!["1".into()]],
        ..Default::default()
    };
    apply_t(&mut a, Msg::Work(g, query_reply("q2", 1, Ok(ok))));
    assert!(
        a.result_error.is_none(),
        "a success still shows the old failure"
    );
    assert_eq!(yank_target(&a).map(|(w, _, _)| w), Some("cell"));
}

/// Catalog listings share the formatting, so a failed schema or table
/// list says why rather than naming the step that failed.
#[test]
fn an_error_keeps_its_cause() {
    let e = anyhow::anyhow!("permission denied for schema audit").context("listing tables");
    assert_eq!(
        reason(&e),
        "listing tables: permission denied for schema audit"
    );
}

/// The listings had the same `{e}`: a table list that failed said only
/// which step it was on. Through the real spawn path, as above.
#[tokio::test]
async fn a_failed_table_list_says_why() {
    let dir = std::env::temp_dir().join(format!("adit-failed-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("empty.db");
    std::fs::File::create(&path).expect("create");
    let db = Arc::new(
        Db::sqlite(&path.to_string_lossy(), Access::ReadWrite)
            .await
            .expect("open"),
    );
    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let origin = a.origin(&a.active.clone());

    spawn_tables(&db, &tx, "nowhere".into(), "nowhere".into(), origin);
    let reply = rx.recv().await.expect("a reply");
    apply_t(&mut a, reply);

    assert!(
        a.status.contains("no such table"),
        "the reason was dropped: {:?}",
        a.status
    );
    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// No rows still draws the header: "this query matched nothing" and "this
/// statement returns nothing" must not look the same. The engines used to
/// hand the grid no columns at all for an empty SELECT.
#[test]
fn an_empty_result_still_draws_its_header() {
    let r = QueryResult {
        columns: vec![
            ("order_id".into(), "INT4".into()),
            ("status".into(), "TEXT".into()),
        ],
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    let out = render(&mut a, 80, 20);
    assert!(
        out.contains("order_id") && out.contains("status"),
        "no header for an empty result:\n{out}"
    );
}

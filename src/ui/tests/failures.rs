//! A row that would not open says why, on the row, and keeps saying it.
//!
//! A connection row already did. A database whose own connection was
//! refused, and a database or schema whose listing failed, said it once on
//! the status line and then looked like an empty one.

use super::*;
use crate::ui::cache::{Entry, Remembered};
use crate::ui::catalog::{Catalog, Failure};
use crate::ui::workspace::RowKind;

/// What `pg_hba` said in the reproduction, with the names it carried.
const REFUSED: &str = "pg_hba.conf rejects connection for host \"192.168.65.1\", user \"bob\", \
                       database \"adit_refused\", no encryption";

fn listed() -> App {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::Databases(vec!["adit_dev".into(), "adit_refused".into()]),
        ),
    );
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
    a
}

/// A refused connection as `request_switch` reports it: the whole chain,
/// adit's contexts first, and the server's error with its own message.
fn refused(code: Option<&str>) -> Work {
    Work::SwitchFailed(
        "ch-dev/adit_refused".into(),
        format!(
            "opening profile \"ch-dev/adit_refused\": connecting to postgres://…@h/x: \
             error returned from database: {REFUSED}"
        ),
        crate::db::ServerError {
            code: code.map(Into::into),
            message: REFUSED.into(),
            ..Default::default()
        },
    )
}

fn send(a: &mut App, work: Work) {
    let g = a.origin("ch-dev");
    apply_t(a, Msg::Work(g, work));
    a.rebuild_workspace();
}

/// The screen line holding `word`.
fn line_of(a: &mut App, word: &str) -> String {
    let screen = render(a, 140, 30);
    screen
        .lines()
        .find(|l| l.contains(word))
        .unwrap_or_else(|| panic!("{word} is not on screen:\n{screen}"))
        .to_owned()
}

fn select_node(a: &mut App, at: usize) {
    let row = a
        .workspace
        .rows()
        .iter()
        .position(|r| r.kind == RowKind::Node(at))
        .expect("the row");
    a.workspace.state.select(Some(row));
}

fn list_failed(database: &str, qualifier: Option<&str>) -> Work {
    Work::ListFailed(crate::ui::Unlisted {
        database: database.into(),
        qualifier: qualifier.map(Into::into),
        why: "[42501] permission denied for database".into(),
        code: Some("42501".into()),
    })
}

#[tokio::test]
async fn a_refused_database_connection_is_marked_on_its_row_and_stays() {
    let mut a = listed();
    send(&mut a, refused(Some("28000")));
    let row = line_of(&mut a, "adit_refused");
    assert!(row.contains("✗ pg_hba.conf"), "{row}");
    assert!(
        !row.contains("opening"),
        "adit's contexts on the row: {row}"
    );
    // the status line said it once; the row still does after a keystroke
    press_catalog(&mut a, "j");
    assert!(line_of(&mut a, "adit_refused").contains("✗"));
    // and the other database is not marked
    assert!(!line_of(&mut a, "adit_dev").contains("✗"));
}

#[tokio::test]
async fn a_schema_list_that_failed_marks_the_database_instead_of_opening_empty() {
    let mut a = listed();
    send(&mut a, list_failed("adit_dev", None));
    let row = line_of(&mut a, "adit_dev");
    assert!(row.contains("✗ [42501]"), "{row}");
    let cat = &a.catalogs["ch-dev"];
    let db = cat.position_of(&Parent::database("adit_dev")).unwrap();
    assert!(!cat.nodes[db].is_expanded(), "it opened onto nothing");
}

#[tokio::test]
async fn a_table_list_that_failed_marks_its_schema() {
    let mut a = listed();
    send(
        &mut a,
        Work::Schemas("adit_dev".into(), vec!["public".into(), "audit".into()]),
    );
    send(&mut a, list_failed("adit_dev", Some("audit")));
    let row = line_of(&mut a, "audit");
    assert!(row.contains("✗ [42501]"), "{row}");
    assert!(!line_of(&mut a, "public").contains("✗"));
}

/// Success clears the mark: a schema list for the database, a table list
/// for the schema, a connection for the database it was refused to.
#[tokio::test]
async fn success_takes_the_mark_away() {
    let mut a = listed();
    send(&mut a, list_failed("adit_dev", None));
    send(
        &mut a,
        Work::Schemas("adit_dev".into(), vec!["audit".into(), "public".into()]),
    );
    assert!(!line_of(&mut a, "adit_dev").contains("✗"));

    send(&mut a, list_failed("adit_dev", Some("audit")));
    assert!(line_of(&mut a, "audit").contains("✗"));
    send(
        &mut a,
        complete_tables(Parent::schema("adit_dev", "audit"), vec!["t".into()]),
    );
    assert!(!line_of(&mut a, "audit").contains("✗"));

    send(&mut a, refused(None));
    assert!(line_of(&mut a, "adit_refused").contains("✗"));
    send(
        &mut a,
        Work::Connected("ch-dev/adit_refused".into(), test_db()),
    );
    assert!(!line_of(&mut a, "adit_refused").contains("✗"));
    assert!(
        !a.failed.contains_key("ch-dev/adit_refused"),
        "the retry worked but the failure was kept"
    );
}

/// ⏎ on a marked row tries again; nothing refuses it for having failed.
#[tokio::test]
async fn enter_on_a_marked_row_tries_again() {
    let mut a = listed();
    send(&mut a, list_failed("adit_dev", None));
    let db = a.catalogs["ch-dev"]
        .position_of(&Parent::database("adit_dev"))
        .unwrap();
    select_node(&mut a, db);
    press_catalog(&mut a, "\r");
    assert!(a.status.contains("loading"), "no retry: {}", a.status);
}

/// `y` on a marked row copies the reason, whole; elsewhere, the name.
#[tokio::test]
async fn y_on_a_marked_row_is_the_whole_reason() {
    let mut a = listed();
    let work = refused(None);
    let Work::SwitchFailed(_, why, _) = &work else {
        unreachable!()
    };
    let why = why.clone();
    send(&mut a, work);
    let i = a.catalogs["ch-dev"]
        .position_of(&Parent::database("adit_refused"))
        .unwrap();
    select_node(&mut a, i);
    assert_eq!(keys::failed_here(&a), Some(why));
    let i = a.catalogs["ch-dev"]
        .position_of(&Parent::database("adit_dev"))
        .unwrap();
    select_node(&mut a, i);
    assert_eq!(keys::failed_here(&a), None);
}

/// Saved, a failure is adit's own label and its time — never the server's
/// text, which names the host and the user, and the cache promises to
/// hold neither.
#[tokio::test]
async fn what_is_saved_is_adits_label_never_the_servers_words() {
    let mut a = listed();
    send(&mut a, refused(Some("28000")));
    send(&mut a, list_failed("adit_dev", None));
    let saved = serde_json::to_string(&a.catalogs["ch-dev"].entry("t")).unwrap();
    assert!(
        saved.contains("refused by the server's pg_hba.conf"),
        "{saved}"
    );
    assert!(saved.contains("no permission"), "{saved}");
    for leak in ["bob", "192.168", "pg_hba.conf rejects", "42501]"] {
        assert!(!saved.contains(leak), "{leak} reached the cache: {saved}");
    }
}

/// From disk, a failure says how old it is: a VPN that was down two days
/// ago is not a reason to believe it is down now.
#[tokio::test]
async fn a_remembered_failure_is_drawn_with_its_age() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let two_days = crate::ui::catalog::unix_now() - 2 * 86_400 - 60;
    a.catalog_of("ch-dev").seed(Entry {
        version: crate::ui::cache::VERSION,
        databases: vec!["adit_dev".into(), "adit_refused".into()],
        failures: vec![Remembered {
            key: vec!["adit_refused".into()],
            label: "refused by the server's pg_hba.conf".into(),
            at: two_days,
        }],
        ..Entry::default()
    });
    a.workspace.expand("ch-dev");
    a.rebuild_workspace();
    let row = line_of(&mut a, "adit_refused");
    // the pane cuts it; the whole of it is in `ages_and_labels`
    assert!(row.contains("✗ 2d ago: refu"), "{row}");
    // and a fresh listing without it takes it away with the database
    send(&mut a, Work::Databases(vec!["adit_dev".into()]));
    assert!(
        a.catalogs["ch-dev"].failures.is_empty(),
        "a gone database's failure was kept"
    );
}

/// A `public` drawn in its database's place cannot show its own mark, so
/// the database shows it.
#[tokio::test]
async fn a_lifted_public_that_failed_is_marked_on_its_database() {
    let mut a = listed();
    send(
        &mut a,
        Work::Schemas("adit_dev".into(), vec!["public".into()]),
    );
    send(
        &mut a,
        complete_tables(Parent::schema("adit_dev", "public"), vec!["orders".into()]),
    );
    assert!(a.catalogs["ch-dev"].lifts("adit_dev"));
    send(&mut a, list_failed("adit_dev", Some("public")));
    let row = line_of(&mut a, "adit_dev");
    assert!(row.contains("✗ [42501]"), "{row}");
}

/// What the row says, at fixed times, and the labels adit owns.
#[test]
fn ages_and_labels() {
    let f = |code, opening| Failure::now(String::new(), String::new(), code, opening).label;
    assert_eq!(
        f(Some("28000"), true),
        "refused by the server's pg_hba.conf"
    );
    assert_eq!(f(Some("28P01"), true), "password rejected");
    assert_eq!(f(None, true), "would not open");
    assert_eq!(f(None, false), "could not be listed");
    let mut r = Failure::now("whole".into(), "first\nsecond".into(), None, true);
    assert_eq!(r.shown(r.at), "first");
    r.remembered = true;
    for (secs, says) in [(5, "5s"), (300, "5m"), (7_200, "2h"), (3 * 86_400, "3d")] {
        assert_eq!(r.shown(r.at + secs), format!("{says} ago: would not open"));
    }
    let _ = Catalog::default();
}

/// Cached rows under a listing that failed would read as working, so they
/// go, as they do under a connection that fails; the row keeps the mark.
#[tokio::test]
async fn cached_rows_under_a_failed_listing_are_taken_away() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let cat = a.catalog_of("ch-dev");
    cat.seed(Entry {
        version: crate::ui::cache::VERSION,
        databases: vec!["adit_dev".into()],
        schemas: std::collections::BTreeMap::from([(
            "adit_dev".to_string(),
            vec!["public".into(), "audit".into()],
        )]),
        ..Entry::default()
    });
    let db = cat.position_of(&Parent::database("adit_dev")).unwrap();
    cat.expand_at(
        db,
        Catalog::schema_nodes("adit_dev", &["public".into(), "audit".into()]),
    );
    a.workspace.expand("ch-dev");
    send(&mut a, list_failed("adit_dev", None));
    let cat = &a.catalogs["ch-dev"];
    assert!(!cat.nodes[db].is_expanded(), "the cached schemas stayed");
    assert_eq!(cat.nodes.len(), 1);
    assert!(line_of(&mut a, "adit_dev").contains("✗"));
}

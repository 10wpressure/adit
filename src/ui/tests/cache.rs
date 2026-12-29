//! The catalog cache through the real paths: seeded, shown, refreshed,
//! dropped. Each test gets its own directory; the fixture has none, so
//! no other test writes a cache.

use super::*;
use crate::ui::cache::{self, Entry, Level};

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("adit-ui-cache-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// What a previous session saved for ch-dev: two databases, one with its
/// tables listed. The fixture's profiles have an empty target.
fn saved(d: &std::path::Path, target: &str) {
    let e = Entry {
        version: cache::VERSION,
        fingerprint: target.into(),
        databases: vec!["adit_dev".into(), "logs".into()],
        schemas: std::collections::BTreeMap::default(),
        tables: vec![Level {
            parent: Parent::database("adit_dev"),
            listing: TableList {
                relations: vec!["orders".into(), "users".into()],
                incomplete: false,
            },
        }],
        failures: Vec::new(),
    };
    cache::save(d, "ch-dev", &serde_json::to_string(&e).expect("encode")).expect("save");
}

fn with_cache(name: &str) -> App {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.cache_dir = Some(dir(name));
    a
}

fn select(a: &mut App, database: &str) {
    let at =
        a.workspace
            .rows()
            .iter()
            .position(|r| match r.kind {
                crate::ui::workspace::RowKind::Node(i) => {
                    a.catalogs[&r.profile].nodes[i].key() == [database.to_string()]
                }
                crate::ui::workspace::RowKind::Connection
                | crate::ui::workspace::RowKind::Group(_) => false,
            })
            .expect("the database row");
    a.workspace.state.select(Some(at));
}

/// The point of it, and its limit. A second launch draws the tree, and the
/// tables under a database, with no query — and with no connection either:
/// a cache entry must never make adit connect anywhere.
#[test]
fn a_saved_tree_draws_at_once_and_opens_nothing() {
    let mut a = with_cache("draws");
    saved(a.cache_dir.as_deref().expect("dir"), "");
    a.dbs.clear();
    a.workspace.expand("ch-dev");

    seed_from_cache(&mut a, "ch-dev");
    a.rebuild_workspace();
    let screen = render(&mut a, 100, 20);
    assert!(
        screen.contains("adit_dev") && screen.contains("logs"),
        "{screen}"
    );
    assert!(
        screen.contains("cached"),
        "a cached tree must say so:\n{screen}"
    );

    // ⏎ on a cached database, nothing open: its tables, and nothing sent
    let (tx, mut rx) = mpsc::channel::<Msg>(8);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    select(&mut a, "adit_dev");
    keys::handle_key(&mut a, key_for('\r'), &reg, &tx);
    a.rebuild_workspace();
    let screen = render(&mut a, 100, 20);
    assert!(
        screen.contains("orders") && screen.contains("users"),
        "{screen}"
    );
    assert!(rx.try_recv().is_err(), "the cache sent something");
    assert!(a.dbs.is_empty(), "the cache opened a connection");
}

/// Cached until the server says otherwise, and then not.
#[tokio::test]
async fn the_cached_tag_goes_when_the_server_answers() {
    let mut a = with_cache("tag");
    saved(a.cache_dir.as_deref().expect("dir"), "");
    a.workspace.expand("ch-dev");
    seed_from_cache(&mut a, "ch-dev");
    a.catalog_of("ch-dev").expand(
        &Parent::database("adit_dev"),
        catalog::Catalog::table_nodes(&Parent::database("adit_dev"), &["orders".into()]),
        false,
    );
    assert_eq!(
        a.catalogs["ch-dev"].stale.len(),
        2,
        "the list and adit_dev's tables"
    );

    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g.clone(),
            Work::Databases(vec!["adit_dev".into(), "logs".into()]),
        ),
    );
    assert!(!a.catalogs["ch-dev"].stale.contains(&Vec::new()));
    apply_t(
        &mut a,
        Msg::Work(
            g,
            complete_tables(
                Parent::database("adit_dev"),
                vec!["orders".into(), "new_t".into()],
            ),
        ),
    );
    a.rebuild_workspace();
    let screen = render(&mut a, 100, 20);
    assert!(!screen.contains("cached"), "{screen}");
    assert!(
        screen.contains("new_t") && !screen.contains("users"),
        "the fresh list replaces the cached one:\n{screen}"
    );
}

#[tokio::test]
async fn partial_tables_stay_marked_until_a_complete_refresh() {
    use super::selection::reply;
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.workspace.expand("ch-dev");
    reply(&mut a, "ch-dev", Work::Databases(vec!["main".into()]));
    let parent = Parent::database("main");
    reply(
        &mut a,
        "ch-dev",
        Work::Tables(
            parent.clone(),
            TableList {
                relations: vec!["orders".into()],
                incomplete: true,
            },
        ),
    );
    a.status.clear();
    assert!(render(&mut a, 140, 20).contains("main  partial"));

    let saved = serde_json::to_string(&a.catalogs["ch-dev"].entry("test")).unwrap();
    let mut b = app(Focus::Catalog, EditorMode::Normal);
    b.dbs.clear();
    assert!(
        b.catalog_of("ch-dev")
            .seed(serde_json::from_str(&saved).unwrap())
    );
    b.workspace.expand("ch-dev");
    b.rebuild_workspace();
    select(&mut b, "main");
    press_catalog(&mut b, "\r");
    let screen = render(&mut b, 140, 20);
    assert!(
        screen.contains("main  partial  cached") && screen.contains("orders"),
        "{screen}"
    );
    reply(
        &mut b,
        "ch-dev",
        complete_tables(parent, vec!["orders".into()]),
    );
    let screen = render(&mut b, 140, 20);
    assert!(
        screen.contains("orders") && !screen.contains("partial"),
        "{screen}"
    );
}

/// A fresh answer is saved, for next time.
#[tokio::test]
async fn a_fresh_reply_is_written_for_next_time() {
    let mut a = with_cache("writes");
    let d = a.cache_dir.clone().expect("dir");
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g.clone(), Work::Databases(vec!["adit_dev".into()])),
    );
    apply_t(
        &mut a,
        Msg::Work(
            g,
            complete_tables(Parent::database("adit_dev"), vec!["orders".into()]),
        ),
    );
    // written on a blocking thread; give it a moment, not a race
    let mut got = None;
    for _ in 0..100 {
        got = cache::load(&d, "ch-dev", "").filter(|e| !e.tables.is_empty());
        if got.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let e = got.expect("nothing was saved");
    assert_eq!(e.databases, ["adit_dev"]);
    assert_eq!(
        e.tables[0].listing.relations,
        [crate::db::Relation::table("orders")]
    );
}

/// A connection that will not open takes the cached tree under it away:
/// drawn under a failure, it would read as a working connection.
#[test]
fn a_failed_connection_drops_what_the_cache_drew() {
    let mut a = with_cache("fails");
    saved(a.cache_dir.as_deref().expect("dir"), "");
    seed_from_cache(&mut a, "ch-dev");
    assert!(!a.catalogs["ch-dev"].nodes.is_empty());
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::SwitchFailed(
                "ch-dev".into(),
                "refused".into(),
                crate::db::ServerError::default(),
            ),
        ),
    );
    assert!(
        a.catalogs["ch-dev"].nodes.is_empty(),
        "the cached tree survived a failure"
    );
}

/// The same, for a second Postgres database: its cached schemas close.
#[tokio::test]
async fn a_second_database_that_fails_closes_its_cached_schemas() {
    let mut a = with_cache("second");
    let cat = a.catalog_of("ch-dev");
    cat.seed(Entry {
        version: cache::VERSION,
        fingerprint: String::new(),
        databases: vec!["main".into(), "other".into()],
        schemas: std::collections::BTreeMap::from([("other".to_string(), vec!["public".into()])]),
        tables: Vec::new(),
        failures: Vec::new(),
    });
    let i = cat.position_of(&Parent::database("other")).expect("other");
    cat.expand_at(
        i,
        catalog::Catalog::schema_nodes("other", &["public".into()]),
    );
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(
            g,
            Work::SwitchFailed(
                "ch-dev/other".into(),
                "no pg_hba entry".into(),
                crate::db::ServerError::default(),
            ),
        ),
    );
    let cat = &a.catalogs["ch-dev"];
    let i = cat.position_of(&Parent::database("other")).expect("other");
    assert!(
        !cat.nodes[i].is_expanded(),
        "cached schemas stayed open under a failure"
    );
}

/// Pointed somewhere else since: the old server's tree is not drawn.
#[test]
fn an_entry_for_another_target_is_not_used() {
    let mut a = with_cache("target");
    saved(a.cache_dir.as_deref().expect("dir"), "an-old-target");
    seed_from_cache(&mut a, "ch-dev");
    assert!(a.catalogs.get("ch-dev").is_none_or(|c| c.nodes.is_empty()));
}

/// A profile edited to point at another server keeps nothing it listed
/// from the old one, so the old tree is neither drawn nor saved under the
/// new target.
#[tokio::test]
async fn a_profile_pointed_elsewhere_forgets_its_old_tree() {
    let mut a = with_cache("moved");
    let d = a.cache_dir.clone().expect("dir");
    saved(&d, "");
    seed_from_cache(&mut a, "ch-dev");
    assert!(!a.catalogs["ch-dev"].tables.is_empty());

    let rows: Vec<ProfileRow> = a
        .profiles
        .iter()
        .map(|p| ProfileRow {
            target: if p.name == "ch-dev" {
                "new".into()
            } else {
                p.target.clone()
            },
            ..p.clone()
        })
        .collect();
    let g = a.origin("ch-dev");
    apply_t(&mut a, Msg::Work(g, Work::Profiles(rows)));
    assert!(a.catalogs.get("ch-dev").is_none_or(|c| c.tables.is_empty()));

    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["fresh_db".into()])),
    );
    let mut got = None;
    for _ in 0..100 {
        got = cache::load(&d, "ch-dev", "new");
        if got.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let e = got.expect("nothing saved under the new target");
    assert_eq!(e.databases, ["fresh_db"]);
    assert!(
        e.tables.is_empty(),
        "the old server's tables were saved: {:?}",
        e.tables
    );
}

/// A database dropped from the server takes its listed tables with it.
#[test]
fn a_database_that_is_gone_takes_its_tables_along() {
    let mut a = with_cache("pruned");
    saved(a.cache_dir.as_deref().expect("dir"), "");
    seed_from_cache(&mut a, "ch-dev");
    a.catalog_of("ch-dev").set_databases(vec!["logs".into()]);
    let cat = &a.catalogs["ch-dev"];
    assert!(cat.tables.is_empty(), "adit_dev's tables outlived it");
    assert!(!cat.stale.contains(&vec!["adit_dev".to_string()]));
}

/// Started on a connection that would not open: the row says why, and no
/// cached tree is drawn beside the reason.
#[test]
fn a_connection_that_failed_at_startup_is_not_drawn_from_the_cache() {
    let mut a = with_cache("startup");
    saved(a.cache_dir.as_deref().expect("dir"), "");
    a.dbs.clear();
    seed_at_startup(&mut a);
    assert!(a.catalogs.get("ch-dev").is_none_or(|c| c.nodes.is_empty()));

    // and the control: the same start, connected, is drawn
    let mut b = with_cache("startup-open");
    saved(b.cache_dir.as_deref().expect("dir"), "");
    seed_at_startup(&mut b);
    assert!(!b.catalogs["ch-dev"].nodes.is_empty());
}

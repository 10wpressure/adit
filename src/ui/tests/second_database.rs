//! A table in another Postgres database is read through that database's
//! own connection, or not at all.
//!
//! Postgres cannot query across databases, so the profile's connection,
//! bound to one, answers for a table of the same name there: the picker's
//! preview and `s`/`S` described the wrong table, or failed, while saying
//! nothing about which database they had asked.

use super::selection::{on, reply};
use super::*;
use crate::ui::Preview;

/// pg-dev, bound to `adit_dev`, with `other.public.widgets` indexed.
fn bound() -> App {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.profiles.push(ProfileRow {
        name: "pg-dev".into(),
        production: false,
        target: String::new(),
        group: None,
    });
    a.dbs
        .insert("pg-dev".into(), Arc::new(Db::postgres_offline("adit_dev")));
    a.index.insert(
        "pg-dev".into(),
        vec![("other".into(), "public".into(), "widgets".into())],
    );
    a
}

fn widgets() -> Preview {
    Preview {
        connection: "pg-dev".into(),
        database: "other".into(),
        qualifier: "public".into(),
        name: "widgets".into(),
    }
}

fn preview_due(a: &mut App) {
    let due = Work::PreviewDue(a.preview_generation, widgets());
    apply_t(a, Msg::Work(Origin::anywhere(), due));
}

#[tokio::test]
async fn a_preview_in_another_database_is_not_read_on_the_bound_one() {
    let mut a = bound();
    press(&mut a, " fwidgets");
    assert_eq!(a.selected_preview(), Some(widgets()));

    preview_due(&mut a);

    assert!(
        a.preview_fetching.is_none(),
        "other.public.widgets was read on adit_dev's connection"
    );
    let screen = render(&mut a, 120, 30);
    assert!(screen.contains("other is not open"), "{screen}");
}

#[tokio::test]
async fn a_preview_in_another_database_is_read_on_its_own_connection() {
    let mut a = bound();
    a.dbs.insert(
        "pg-dev/other".into(),
        Arc::new(Db::postgres_offline("other")),
    );
    press(&mut a, " fwidgets");

    preview_due(&mut a);

    assert_eq!(a.preview_fetching, Some(widgets()));
}

/// The tree with the cursor on `other`'s lone `public.widgets`.
fn on_widgets(a: &mut App) {
    a.workspace.expand("pg-dev");
    reply(
        a,
        "pg-dev",
        Work::Databases(vec!["adit_dev".into(), "other".into()]),
    );
    reply(
        a,
        "pg-dev",
        Work::Schemas("other".into(), vec!["public".into()]),
    );
    reply(
        a,
        "pg-dev",
        Work::Tables("other".into(), "public".into(), vec!["widgets".into()]),
    );
    on(a, "pg-dev:other.public.widgets");
}

#[tokio::test]
async fn structure_of_a_table_in_a_database_not_open_says_so() {
    let mut a = bound();
    on_widgets(&mut a);

    press_catalog(&mut a, "s");

    assert!(a.status.contains("other is not open"), "{}", a.status);
    assert!(!a.busy, "something was sent: {}", a.status);
}

#[tokio::test]
async fn structure_of_a_table_in_another_database_asks_that_database() {
    let mut a = bound();
    a.dbs.insert(
        "pg-dev/other".into(),
        Arc::new(Db::postgres_offline("other")),
    );
    on_widgets(&mut a);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    let (tx, mut rx) = mpsc::channel::<Msg>(8);

    keys::handle_key(&mut a, key_for('S'), &reg, &tx);

    // the reply is addressed to the connection that answered
    let msg = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("a message");
            if let Msg::Work(_, Work::Catalogue(_)) = msg {
                return msg;
            }
        }
    })
    .await
    .expect("no indexes came back");
    let Msg::Work(ref origin, _) = msg else {
        unreachable!()
    };
    assert_eq!(origin.profile, "pg-dev/other");
    // and is drawn, though the editor stays on pg-dev: nothing listens
    // on the offline client's port, so what is drawn is why
    apply(&mut a, msg, &tx);
    assert_eq!(a.active, "ch-dev");
    assert_eq!(a.result_from, "pg-dev/other");
    assert!(a.result_error.is_some(), "{}", a.status);
}

#[tokio::test]
async fn an_idle_profile_keeps_its_open_secondary_database_reachable() {
    for action in ["\r", "s", "S", " fwidgets"] {
        let mut a = bound();
        a.dbs.insert(
            "pg-dev/other".into(),
            Arc::new(Db::postgres_offline("other")),
        );
        a.index
            .insert("pg-dev/other".into(), a.index["pg-dev"].clone());
        on_widgets(&mut a);
        apply_t(&mut a, Msg::Closed(vec!["pg-dev".into()], ClosedBy::Idle));
        let reg = open_registry(&a);
        let (tx, mut rx) = mpsc::channel::<Msg>(8);

        for ch in action.chars() {
            keys::handle_key(&mut a, key_for(ch), &reg, &tx);
        }

        match action {
            "\r" => {
                assert_eq!(a.active, "pg-dev/other", "{}", a.status);
                assert!(a.sql().contains("\"public\".\"widgets\""), "{}", a.sql());
                assert!(a.running.is_some(), "{}", a.status);
            }
            " fwidgets" => {
                assert_eq!(a.selected_preview(), Some(widgets()));
                preview_due(&mut a);
                assert_eq!(a.preview_fetching, Some(widgets()), "{}", a.status);
                let screen = render(&mut a, 120, 30);
                assert!(!screen.contains("is not open"), "{screen}");
            }
            _ => {
                assert!(a.busy, "{action}: {}", a.status);
                let msg = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                    .await
                    .expect("no catalog reply")
                    .expect("a message");
                let Msg::Work(origin, Work::Catalogue(_)) = msg else {
                    panic!("expected a catalog reply");
                };
                assert_eq!(origin.profile, "pg-dev/other", "{action}");
            }
        }
    }
}

/// Opening a table in another database moves the editor to that
/// database's connection, and has to put the profile's own buffer away
/// first. It used to carry it along, so back on pg-dev its text was gone.
#[tokio::test]
async fn opening_a_table_in_another_database_keeps_the_profile_s_text() {
    let mut a = bound();
    a.active = "pg-dev".into();
    a.tab(TabAction::New);
    let selected = a.current_tab_id();
    a.dbs.insert(
        "pg-dev/other".into(),
        Arc::new(Db::postgres_offline("other")),
    );
    a.editor = EditorState::new(Lines::from("SELECT mine"));
    let (tx, _rx) = mpsc::channel::<Msg>(8);

    let reg = open_registry(&a);
    keys::go_to_table(&mut a, &reg, &tx, "pg-dev", "other", "public", "widgets");
    assert_eq!(a.active, "pg-dev/other");
    assert!(a.sql().contains("widgets"), "{}", a.sql());

    press(&mut a, "\x1b");
    let db = a.dbs["pg-dev"].clone();
    assert!(super::super::profiles::activate_open(
        &mut a,
        &reg,
        "pg-dev".into(),
        &db
    ));
    assert_eq!(a.current_tab_id(), selected);
    assert_eq!(a.sql(), "SELECT mine");
    assert_eq!(reg.lock().await.switched_to(), Some("pg-dev"));
}

fn open_widgets() -> App {
    let mut a = bound();
    a.access = a.dbs[&a.active].access();
    a.dbs.insert(
        "pg-dev/other".into(),
        Arc::new(Db::postgres_offline("other")),
    );
    on_widgets(&mut a);
    a
}

fn navigate(a: &mut App, reg: &Arc<Mutex<Registry>>, keys: &str) {
    let (tx, _rx) = mpsc::channel(8);
    for ch in keys.chars() {
        keys::handle_key(a, key_for(ch), reg, &tx);
    }
}

#[tokio::test]
async fn table_navigation_overtakes_a_switch_before_the_next_idle_sweep() {
    for action in ["\r", " fwidgets\r", "b"] {
        let mut a = open_widgets();
        let reg = open_registry(&a);
        let (tx, _rx) = mpsc::channel(8);
        reg.lock().await.switched("ch-dev", 0);
        request_switch(&mut a, &reg, &tx, "slow".into());
        let late = a.origin("slow");
        let seq = a.switch_seq;
        navigate(&mut a, &reg, action);
        assert_eq!(a.active, "pg-dev/other", "{action:?}: {}", a.status);
        assert_eq!(a.access, Access::ReadOnly);
        assert_eq!(a.browse.is_some(), action == "b");
        let running = a.running.as_ref().unwrap().0.clone();
        let slow = test_db();
        {
            let mut registry = reg.lock().await;
            registry.insert("slow", slow.clone());
            registry.switched("slow", seq);
            assert_eq!(registry.switched_to(), Some(a.active.as_str()));
            let (mut idle, _) = registry.take_idle(std::time::Duration::ZERO);
            idle.sort();
            assert_eq!(idle, ["ch-dev", "pg-dev", "slow"]);
            assert!(registry.is_open(&a.active));
        }
        apply_t(
            &mut a,
            Msg::Work(late.clone(), Work::Connected("slow".into(), slow)),
        );
        apply_t(
            &mut a,
            Msg::Work(
                late,
                Work::SwitchFailed(
                    "slow".into(),
                    "late".into(),
                    crate::db::ServerError::default(),
                ),
            ),
        );
        let origin = a.origin("pg-dev/other");
        let db = a.dbs["pg-dev/other"].clone();
        apply_t(
            &mut a,
            Msg::Work(origin, Work::Connected("pg-dev/other".into(), db)),
        );
        assert_eq!(a.active, "pg-dev/other");
        assert_eq!(a.running.as_ref().unwrap().0, running);
        assert!(a.busy && !a.status.contains("late"));
    }
}

#[tokio::test]
async fn table_navigation_keeps_the_running_query_on_its_owner() {
    for action in ["\r", " fwidgets\r", "b"] {
        let mut a = open_widgets();
        let reg = open_registry(&a);
        reg.lock().await.switched("ch-dev", 0);
        let token = tokio_util::sync::CancellationToken::new();
        a.running = Some(("original".into(), token.clone()));
        navigate(&mut a, &reg, action);
        assert_eq!(a.active, "ch-dev");
        assert_eq!(a.sql(), "SELECT 1");
        assert_eq!(a.running.as_ref().unwrap().0, "original");
        assert!(!token.is_cancelled());
        assert_eq!(reg.lock().await.switched_to(), Some("ch-dev"));
        navigate(&mut a, &reg, "\x1b");
        assert!(token.is_cancelled());
    }
}

#[tokio::test]
async fn unavailable_table_targets_leave_the_current_tab_and_switch_intact() {
    for action in ["\r", " fwidgets\r", "b"] {
        let mut a = open_widgets();
        a.tab(TabAction::New);
        a.editor = EditorState::new(Lines::from("SELECT mine"));
        a.focus = Focus::Catalog;
        a.switching_to = Some("pending".into());
        let reg = open_registry(&a);
        // The idle sweep detached this pool. Its notification has not arrived.
        let mut registry = reg.lock().await;
        registry.switched("ch-dev", 0);
        registry.take_idle(std::time::Duration::ZERO);
        drop(registry);
        navigate(&mut a, &reg, action);
        assert!(a.status.contains("no longer available"), "{}", a.status);
        assert_eq!(a.active, "ch-dev");
        assert_eq!(a.access, Access::ReadWrite);
        assert_eq!(a.tab_position(), (2, 2));
        assert_eq!(a.sql(), "SELECT mine");
        assert!(a.running.is_none());
        assert_eq!(a.switching_to.as_deref(), Some("pending"));
        assert_eq!(reg.lock().await.switched_to(), Some("ch-dev"));
    }
}

#[tokio::test]
async fn activation_requires_the_same_pool_and_database_even_when_the_key_matches() {
    let mut a = open_widgets();
    let reg = open_registry(&a);
    let mut registry = reg.lock().await;
    navigate(&mut a, &reg, "\r");
    assert!(a.status.contains("try again"));
    assert_eq!(a.active, "ch-dev");
    registry.insert("pg-dev/other", Arc::new(Db::postgres_offline("other")));
    drop(registry);
    navigate(&mut a, &reg, "\r");
    assert!(a.status.contains("no longer available"));
    let wrong = Arc::new(Db::postgres_offline("adit_dev"));
    a.dbs.insert("pg-dev/other".into(), wrong.clone());
    reg.lock().await.insert("pg-dev/other", wrong);
    navigate(&mut a, &reg, "\r");
    assert!(a.status.contains("other is not open"));
    assert_eq!(a.active, "ch-dev");
    assert!(a.running.is_none());
    assert_eq!(reg.lock().await.switched_to(), None);
}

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
        let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
            crate::config::Config::default(),
        )));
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
    a.dbs.insert(
        "pg-dev/other".into(),
        Arc::new(Db::postgres_offline("other")),
    );
    a.editor = EditorState::new(Lines::from("SELECT mine"));
    let (tx, _rx) = mpsc::channel::<Msg>(8);

    keys::go_to_table(&mut a, &tx, "pg-dev", "other", "public", "widgets");
    assert_eq!(a.active, "pg-dev/other");
    assert!(a.sql().contains("widgets"), "{}", a.sql());

    let db = a.dbs["pg-dev"].clone();
    let g = a.invalidate("pg-dev");
    apply(
        &mut a,
        Msg::Work(g, Work::Connected("pg-dev".into(), db)),
        &tx,
    );
    assert_eq!(a.sql(), "SELECT mine");
}

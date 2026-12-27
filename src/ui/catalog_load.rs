//! Catalog loading, picker previews and the catalog cache.

use super::{
    App, Catalog, Catalogue, Index, Msg, Origin, PREVIEW_AFTER, Preview, Unlisted, Work, cache,
    catalog, picker, reason, refresh_menu,
};
use crate::db::Db;
use std::sync::Arc;
use tokio::sync::mpsc;

/// One connection's index arrived, or did not.
pub(super) fn index_arrived(app: &mut App, origin: &Origin, reply: Result<Index, String>) {
    app.busy = app.running.is_some();
    let tables = match reply {
        Ok((tables, truncated)) => {
            if truncated {
                app.index_notes.insert(
                    origin.profile.clone(),
                    format!("{} hit the row cap", origin.profile),
                );
            }
            tables
        }
        Err(why) => {
            // deliberately not cached: one timeout would otherwise drop
            // this connection out of the picker for the rest of the
            // session, with nothing to say why
            app.index_notes
                .insert(origin.profile.clone(), format!("{}: {why}", origin.profile));
            app.failed_index.insert(origin.profile.clone());
            if let Some(p) = app.picker.as_mut() {
                let pending = p.pending().saturating_sub(1);
                p.extend(Vec::new(), pending);
            }
            return;
        }
    };
    app.failed_index.remove(&origin.profile);
    let group = app.group_of(&origin.profile);
    let fresh = candidates_of(&origin.profile, group.as_deref(), &tables);
    app.index.insert(origin.profile.clone(), tables);
    let pending = app.indexes_pending();
    if let Some(p) = app.picker.as_mut() {
        p.extend(fresh, pending);
    }
}

/// The debounce expired. Fetch only if the selection has not moved since
/// this tick was armed, and only if the answer is not already known.
pub(super) fn preview_due(app: &mut App, generation: u64, what: &Preview, tx: &mpsc::Sender<Msg>) {
    if generation != app.preview_generation || app.previews.contains_key(what) {
        return;
    }
    // the profile itself where it is bound to this database, and the
    // secondary connection's key where it is not — the same choice
    // `go_to_table` makes, for the same reason. Not open, nothing is read:
    // the preview says so rather than asking the bound database about a
    // table of the same name
    let key = which_connection(app, &what.connection, &what.database);
    let Some(db) = app.dbs.get(&key).cloned() else {
        return;
    };
    app.preview_fetching = Some(what.clone());
    let (tx, what) = (tx.clone(), what.clone());
    tokio::spawn(async move {
        // Structure, never rows. A preview that read data would make
        // moving the cursor a scan of somebody's production table, and
        // this is a catalog lookup — the same one `s` makes.
        let reply = db
            .structure(&what.qualifier, &what.name)
            .await
            .map_err(|e| reason(&e));
        let _ = tx
            .send(Msg::Work(
                Origin::anywhere(),
                Work::Previewed(what, Box::new(reply)),
            ))
            .await;
    });
}

/// Candidates for one connection.
///
/// The connection is split back into its profile and database, because
/// `go_to_table` takes the *profile* — the tree passes `pg-dev` and
/// `analytics` separately, and a picker passing `pg-dev/analytics` as the
/// profile would swap to a different buffer for the same table.
fn candidates_of(
    connection: &str,
    group: Option<&str>,
    tables: &[(String, String, crate::db::Relation)],
) -> Vec<picker::Candidate> {
    let (profile, _) = crate::conn::split_conn(connection);
    tables
        .iter()
        .map(|(database, qualifier, r)| {
            picker::Candidate::table(profile, database, qualifier, &r.name)
                .with_tags(r)
                .in_group(group)
        })
        .collect()
}

/// Fetch the active profile's databases unless they are already on screen.
/// Switching back to a profile must not re-query what is already there.
pub(super) fn load_catalog_if_needed(app: &mut App, tx: &mpsc::Sender<Msg>) {
    if app.catalog().is_some_and(|c| c.loaded) {
        return;
    }
    let Some(db) = app.db() else { return };
    app.busy = true;
    app.status = format!("{} · loading catalog…", app.active);
    spawn_databases(&db, tx, app.origin(&app.active));
}

pub(super) fn spawn_databases(db: &Arc<Db>, tx: &mpsc::Sender<Msg>, origin: Origin) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.databases().await {
            Ok(v) => Work::Databases(v),
            Err(e) => Work::Status(format!("catalog failed: {}", reason(&e))),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// A listing that failed is not an empty one: the row it would have opened
/// says so, instead of expanding to nothing.
pub(super) fn list_failed(app: &mut App, profile: &str, u: &Unlisted) {
    let (database, qualifier, why) = (u.database.as_str(), u.qualifier.as_deref(), &u.why);
    app.busy = app.running.is_some();
    let key = match qualifier {
        Some(q) => catalog::level_key(database, q),
        None => vec![database.to_owned()],
    };
    let failure = catalog::Failure::now(why.clone(), why.clone(), u.code.as_deref(), false);
    let cat = app.catalog_of(profile);
    // what the disk cache drew under it goes, as it does when a connection
    // fails: cached rows under a failure read as working
    let parent = qualifier.unwrap_or(database);
    if cat.stale.contains(&key)
        && let Some(i) = cat.position_of(database, parent)
        && cat.nodes[i].is_expanded()
    {
        cat.collapse_at(i);
    }
    cat.failures.insert(key, failure);
    app.status = format!("{parent}: {why}");
    save_cache(app, profile);
}

/// Every table on one connection, for the picker.
fn spawn_index(db: &Arc<Db>, tx: &mpsc::Sender<Msg>, origin: Origin) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        // not a status line: one connection refusing the index is a fact
        // about that connection, and the picker says so in its own footer
        // rather than over the whole application
        let work = Work::Index(db.all_tables().await.map_err(|e| reason(&e)));
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// A database's schemas. Only Postgres has any.
pub(super) fn spawn_schemas(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    database: String,
    origin: Origin,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.schemas().await {
            Ok(v) => Work::Schemas(database, v),
            Err(e) => Work::ListFailed(Unlisted {
                database,
                qualifier: None,
                why: reason(&e),
                code: crate::db::ServerError::from_error(&e).code,
            }),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

pub(super) fn spawn_tables(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    database: String,
    name: String,
    origin: Origin,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.tables(&name).await {
            Ok(v) => Work::Tables(database, name, v),
            Err(e) => Work::ListFailed(Unlisted {
                database,
                qualifier: Some(name),
                why: reason(&e),
                code: crate::db::ServerError::from_error(&e).code,
            }),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// The structure of one table, into the results pane.
///
/// Not through `start_query`: it is not the user's statement, so it must
/// not take over `running` — pressing `s` should never be the thing that
/// cancels a query, and `esc` afterwards should still cancel whatever the
/// user actually started.
/// One table's column names, for completion.
///
/// Reuses `structure`, which already answers identically on all three
/// engines and takes a schema for Postgres — the same argument the
/// catalog passes, so the one mistake available here is already made
/// everywhere else or nowhere.
/// Cache a column reply, and refresh an open menu that was waiting on it.
pub(super) fn columns_arrived(
    app: &mut App,
    origin: &Origin,
    database: String,
    table: String,
    names: Vec<String>,
) {
    app.busy = app.running.is_some();
    app.catalog_of(&origin.profile)
        .columns
        .insert((database, table), names);
    if origin.profile == app.active_profile() && app.menu.is_some() {
        refresh_menu(app);
    }
}

pub(super) fn spawn_columns(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    database: String,
    table: String,
    origin: Origin,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match db.structure(&database, &table).await {
            Ok(r) => Work::Columns(
                database,
                table,
                r.rows
                    .into_iter()
                    .filter_map(|c| c.into_iter().next())
                    .collect(),
            ),
            // a failed fetch is not worth a status line: the menu simply
            // offers what it has, and the next keystroke tries again
            Err(_) => Work::Columns(database, table, Vec::new()),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

pub(super) fn spawn_catalog_view(
    db: &Arc<Db>,
    tx: &mpsc::Sender<Msg>,
    database: String,
    table: String,
    origin: Origin,
    what: Catalogue,
) {
    let (db, tx) = (db.clone(), tx.clone());
    tokio::spawn(async move {
        let got = match what {
            Catalogue::Columns => db.structure(&database, &table).await,
            Catalogue::Indexes => db.indexes(&database, &table).await,
        };
        let work = Work::Catalogue(Box::new(got.map_err(|e| reason(&e))));
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Which connection reaches `database` on `profile`.
///
/// An open secondary connection first, even if the profile's own went idle.
/// Otherwise the profile's own where it is bound to that database or the
/// engine is not bound at all; the secondary one otherwise.
/// The one rule for every reader of a table — opening it, the
/// picker's preview, `s` and `S` — so none of them can ask the bound
/// database about a table of the same name in another.
pub(super) fn which_connection(app: &App, profile: &str, database: &str) -> String {
    let secondary = crate::conn::conn_key(profile, Some(database));
    if app.dbs.contains_key(&secondary) {
        return secondary;
    }
    let bound = app
        .dbs
        .get(profile)
        .and_then(|d| d.connected_database().map(str::to_owned));
    match bound {
        Some(b) if b != database => secondary,
        _ => profile.to_owned(),
    }
}

/// A cached catalog can outlive the connection. Table navigation never
/// opens a replacement or falls back to another PostgreSQL database.
pub(super) fn table_connection(
    app: &mut App,
    profile: &str,
    database: &str,
) -> Option<(String, Arc<Db>)> {
    let name = which_connection(app, profile, database);
    let Some(db) = app.dbs.get(&name).filter(|db| {
        db.connected_database()
            .is_none_or(|bound| bound == database)
    }) else {
        app.status = not_open(profile, &name, database);
        return None;
    };
    Some((name, db.clone()))
}

/// What to say when the connection [`which_connection`] chose is not open.
pub(super) fn not_open(profile: &str, conn: &str, database: &str) -> String {
    if conn == profile {
        format!("{profile} is not open")
    } else {
        format!("{database} is not open yet — ⏎ it first")
    }
}

/// Table levels drawn from the cache while this connection was still
/// opening: now it is open, ask for them afresh. Only levels this
/// connection can answer for — on Postgres, the one database it is bound
/// to — and only the ones on screen; the rest refresh when opened.
pub(super) fn refresh_stale_tables(
    app: &mut App,
    tx: &mpsc::Sender<Msg>,
    name: &str,
    db: &Arc<Db>,
) {
    let profile = crate::conn::split_conn(name).0.to_owned();
    let bound = db.connected_database().map(str::to_owned);
    let origin = app.origin(&profile);
    let Some(cat) = app.catalogs.get(&profile) else {
        return;
    };
    let levels: Vec<(String, String)> = cat
        .nodes
        .iter()
        .filter(|n| n.is_expanded() && cat.stale.contains(&n.key()))
        .filter_map(|n| match n {
            // a schema's tables; its schema list is fetched by `connected`
            catalog::Node::Schema { database, name, .. } => Some((database.clone(), name.clone())),
            // a two-level engine's database, whose children are tables
            catalog::Node::Database { name, .. } if bound.is_none() => {
                Some((name.clone(), name.clone()))
            }
            _ => None,
        })
        .filter(|(database, _)| bound.as_deref().is_none_or(|b| b == database))
        .collect();
    for (database, qualifier) in levels {
        spawn_tables(db, tx, database, qualifier, origin.clone());
    }
}

/// A connection would not open: whatever the cache drew under it goes. A
/// cached tree under a failed connection reads as a working one, which is
/// worse than an empty row with the reason on it.
pub(super) fn drop_cached_under(app: &mut App, name: &str) {
    let (profile, database) = crate::conn::split_conn(name);
    let (profile, database) = (profile.to_owned(), database.map(str::to_owned));
    let Some(cat) = app.catalogs.get_mut(&profile) else {
        return;
    };
    match database {
        // a second Postgres database: close it if what it shows is cached
        Some(db) => {
            if cat.stale.contains(&vec![db.clone()])
                && let Some(i) = cat.position_of(&db, &db)
                && cat.nodes[i].is_expanded()
            {
                cat.collapse_at(i);
            }
        }
        // the profile itself: nothing it shows was ever confirmed
        None if !cat.loaded => *cat = catalog::Catalog::default(),
        None => {}
    }
}

/// The profile adit started on, drawn from the cache — but only if its
/// connection opened: a cached tree beside the reason it would not open
/// reads as a working connection.
pub(super) fn seed_at_startup(app: &mut App) {
    if app.db().is_some() {
        let active = app.active_profile().to_owned();
        seed_from_cache(app, &active);
    }
}

/// Draw `profile`'s tree from the disk cache, if it has an entry that still
/// matches what the profile points at. Reads a file and nothing else — it
/// cannot open a connection.
pub(super) fn seed_from_cache(app: &mut App, profile: &str) {
    let Some(dir) = app.cache_dir.clone() else {
        return;
    };
    let Some(target) = app
        .profiles
        .iter()
        .find(|p| p.name == profile)
        .map(|p| p.target.clone())
    else {
        return;
    };
    if let Some(entry) = cache::load(&dir, profile, &target) {
        app.catalog_of(profile).seed(entry);
        app.rebuild_workspace();
    }
}

/// Save `profile`'s catalog after a fresh reply. Encoded here, written on a
/// blocking thread: the render loop does no IO.
pub(super) fn save_cache(app: &mut App, profile: &str) {
    let Some(dir) = app.cache_dir.clone() else {
        return;
    };
    let Some(target) = app
        .profiles
        .iter()
        .find(|p| p.name == profile)
        .map(|p| p.target.clone())
    else {
        return;
    };
    let Some(cat) = app.catalogs.get(profile) else {
        return;
    };
    if cat.databases.is_empty() {
        return;
    }
    let Ok(text) = serde_json::to_string(&cat.entry(&target)) else {
        return;
    };
    let profile = profile.to_owned();
    let ticket = cache::ticket();
    // a cache that could not be written costs one slow expand next time;
    // not worth a status line over the thing you are actually doing
    tokio::task::spawn_blocking(move || {
        let _ = cache::save_in_order(&dir, &profile, &text, ticket);
    });
}

/// The top level of a connection's tree.
pub(super) fn databases_arrived(
    app: &mut App,
    origin: &Origin,
    names: Vec<String>,
    tx: &mpsc::Sender<Msg>,
) {
    app.busy = app.running.is_some();
    let n = names.len();
    app.catalog_of(&origin.profile).set_databases(names);
    save_cache(app, &origin.profile);
    // only narrate the one being looked at; the others load quietly
    if origin.profile == app.active_profile() {
        app.status = format!("{n} databases");
    }
    // On Postgres the tables are two levels down instead of one, and
    // only the connected database has any. Opening it without being
    // asked keeps them the same ⏎ away they have always been, and makes
    // the level that is reachable obvious.
    if let Some(db) = app.dbs.get(&origin.profile).cloned()
        && let Some(connected) = db.connected_database().map(str::to_owned)
    {
        app.busy = true;
        spawn_schemas(&db, tx, connected, origin.clone());
    }
}

impl App {
    /// Open connections whose index has not arrived yet. Computed rather
    /// than counted down, so a reply dropped by the epoch guard does not
    /// leave the overlay saying "indexing" for ever.
    pub(super) fn indexes_pending(&self) -> usize {
        self.dbs
            .keys()
            .filter(|c| !self.index.contains_key(*c) && !self.failed_index.contains(*c))
            .count()
    }

    /// Databases adit knows exist but has no connection to, and so cannot
    /// index.
    ///
    /// Only Postgres: `system.tables` and `information_schema.tables` are
    /// server-wide, so on the other two engines an unopened database is
    /// still in the index. Postgres cannot read another database from this
    /// connection at all, so those tables are genuinely not searchable
    /// until that database is opened — and the picker has to say so rather
    /// than quietly not offering them.
    pub(crate) fn unindexed_databases(&self) -> usize {
        self.dbs
            .iter()
            .filter(|(_, db)| db.capabilities().has_schemas)
            .map(|(name, db)| {
                let (profile, _) = crate::conn::split_conn(name);
                let bound = db.connected_database();
                self.catalogs.get(profile).map_or(0, |c| {
                    c.nodes
                        .iter()
                        .filter(|n| match n {
                            catalog::Node::Database { name, .. } => {
                                Some(name.as_str()) != bound
                                    && !self
                                        .dbs
                                        .contains_key(&crate::conn::conn_key(profile, Some(name)))
                            }
                            _ => false,
                        })
                        .count()
                })
            })
            .sum()
    }

    /// The group a connection's profile is drawn under, if any.
    pub(super) fn group_of(&self, connection: &str) -> Option<String> {
        let (profile, _) = crate::conn::split_conn(connection);
        self.profiles
            .iter()
            .find(|p| p.name == profile)
            .and_then(|p| p.group.as_ref())
            .map(|g| g.name.clone())
    }

    /// Open the picker over every table on every open connection, asking
    /// the ones that have not been indexed yet.
    pub(super) fn open_picker(&mut self, tx: &mpsc::Sender<Msg>) {
        let mut candidates = Vec::new();
        let mut ask = Vec::new();
        for name in self.dbs.keys().cloned().collect::<Vec<_>>() {
            match self.index.get(&name) {
                Some(tables) => {
                    let group = self.group_of(&name);
                    candidates.extend(candidates_of(&name, group.as_deref(), tables));
                }
                // a previous failure is retried rather than remembered:
                // the usual cause is a timeout, and the usual fix is to
                // ask again
                None => ask.push(name),
            }
        }
        self.failed_index.clear();
        self.index_notes.clear();
        if !ask.is_empty() {
            self.busy = true;
        }
        for name in &ask {
            let db = self.dbs[name].clone();
            let origin = self.origin(name);
            spawn_index(&db, tx, origin);
        }
        self.picker = Some(picker::Picker::new(candidates, ask.len()));
        self.arm_preview(tx);
    }

    pub(super) fn picker_move(&mut self, up: bool, tx: &mpsc::Sender<Msg>) {
        if let Some(p) = self.picker.as_mut() {
            if up {
                p.up();
            } else {
                p.down();
            }
        }
        self.arm_preview(tx);
    }

    /// The selection changed. Arm a debounce for whatever is under it now,
    /// and invalidate any tick already in flight.
    pub(crate) fn arm_preview(&mut self, tx: &mpsc::Sender<Msg>) {
        self.preview_fetching = None;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        let Some(what) = self.selected_preview() else {
            return;
        };
        if self.previews.contains_key(&what) {
            return;
        }
        let (generation, tx) = (self.preview_generation, tx.clone());
        tokio::spawn(async move {
            tokio::time::sleep(PREVIEW_AFTER).await;
            let _ = tx
                .send(Msg::Work(
                    Origin::anywhere(),
                    Work::PreviewDue(generation, what),
                ))
                .await;
        });
    }

    pub(crate) fn selected_preview(&self) -> Option<Preview> {
        let picker::Target::Table {
            connection,
            database,
            qualifier,
            name,
        } = &self.picker.as_ref()?.selected()?.target;
        Some(Preview {
            connection: connection.clone(),
            database: database.clone(),
            qualifier: qualifier.clone(),
            name: name.clone(),
        })
    }

    /// The tree belonging to a named connection, which is not necessarily
    /// the one the editor is on — a reply can arrive for a connection the
    /// cursor has moved away from and still belongs in its own tree.
    pub(super) fn catalog_of(&mut self, profile: &str) -> &mut Catalog {
        self.catalogs.entry(profile.to_owned()).or_default()
    }
}

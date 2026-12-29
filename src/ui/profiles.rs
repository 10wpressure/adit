//! Profile editing, configuration reloads and connection lifecycle.

use super::{
    App, ClosedBy, Confirm, Msg, Origin, Pending, Work, cancel_aside, cancel_in_flight, catalog,
    drop_cached_under, load_catalog_if_needed, refresh_stale_tables, save_cache, spawn_schemas,
    verbose, whole,
};
use crate::conn::{IDLE_TIMEOUT, ProfileRow, Registry};
use crate::db::{Access, Db};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

/// The save landed, or did not.
pub(super) fn profile_saved(app: &mut App, r: Result<String, String>) {
    app.saving = false;
    match r {
        Ok(name) => {
            app.form = None;
            app.status = format!("saved {name}");
        }
        // the form stays open with what was typed in it: a refused save is
        // something to correct, not something to retype
        Err(why) => {
            if let Some(f) = app.form.as_mut() {
                f.error = Some(why.clone());
            }
            app.status = why;
        }
    }
}

/// Write the form's profile, optionally testing the connection first.
///
/// The test comes before the write, as the task asked, and is skippable
/// because a server being down does not make the profile wrong — the
/// footer says which key does which.
pub(super) fn save_profile(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    test_first: bool,
) {
    let Some(form) = app.form.as_mut() else {
        return;
    };
    // validated here rather than in the task, so a draft that was never
    // going to be written does not cost a connection attempt
    if let Err(e) = form.draft.validate() {
        let why = whole(&e);
        form.error = Some(why.clone());
        app.status = why;
        return;
    }
    let draft = form.draft.clone();
    let replacing = form.editing.clone();
    app.saving = true;
    app.status = if test_first {
        format!("testing {}…", draft.name.trim())
    } else {
        format!("saving {}…", draft.name.trim())
    };

    let (reg, tx) = (reg.clone(), tx.clone());
    let origin = app.origin(&app.active);
    let path = crate::config::Config::path();
    tokio::spawn(async move {
        let name = draft.name.trim().to_owned();
        if test_first && let Err(e) = test_connection(&draft).await {
            let work = Work::ProfileSaved(Err(format!(
                "{} — ^S saves it anyway if the server is simply down",
                whole(&e)
            )));
            let _ = tx.send(Msg::Work(origin, work)).await;
            return;
        }
        if let Err(e) = crate::config_edit::upsert(&path, &draft, replacing.as_deref()) {
            let work = Work::ProfileSaved(Err(whole(&e)));
            let _ = tx.send(Msg::Work(origin, work)).await;
            return;
        }
        // read back rather than trusting what was written, as
        // `create_config` does, so the profile is usable without a restart
        let work = match crate::config::Config::load(&path) {
            Ok(cfg) => {
                // the profile just edited takes its connection with it,
                // or the next query runs against the settings it replaced
                let (closed, rows) = crate::conn::adopt(&reg, cfg).await;
                let _ = tx
                    .send(Msg::Work(origin.clone(), Work::Profiles(rows)))
                    .await;
                let _ = tx
                    .send(Msg::Work(origin, Work::ProfileSaved(Ok(name))))
                    .await;
                // last, so "saved" does not write over what it closed
                if !closed.is_empty() {
                    let _ = tx.send(Msg::Closed(closed, ClosedBy::Reload)).await;
                }
                return;
            }
            Err(e) => Work::ProfileSaved(Err(format!(
                "wrote it, but could not read it back: {}",
                whole(&e)
            ))),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Open a connection with this draft and immediately let go of it.
///
/// A whole `Registry` holding only this profile, so the attempt cannot
/// touch or disturb any connection that is already open, and so the
/// read-only guarantee is established by the same constructor every other
/// connection goes through.
async fn test_connection(draft: &crate::config_edit::Draft) -> anyhow::Result<()> {
    let name = draft.name.trim().to_owned();
    let mut cfg = crate::config::Config::default();
    cfg.profiles.insert(name.clone(), draft.to_profile());
    let mut probe = Registry::new(cfg);
    let db = probe.acquire(&name).await?;
    db.close().await;
    Ok(())
}

pub(super) fn sweep_idle(reg: &Arc<Mutex<Registry>>, tx: &mpsc::Sender<Msg>) {
    let (reg, tx) = (reg.clone(), tx.clone());
    tokio::spawn(async move {
        let closed = crate::conn::close_idle(&reg, IDLE_TIMEOUT).await;
        if !closed.is_empty() {
            let _ = tx.send(Msg::Closed(closed, ClosedBy::Idle)).await;
        }
    });
}

/// A connection would not open. A second Postgres database gets the
/// reason on its row, where it outlives the next keystroke.
pub(super) fn switch_failed(
    app: &mut App,
    name: String,
    why: String,
    server: &crate::db::ServerError,
) {
    app.busy = false;
    app.status = format!("{name}: {why}");
    drop_cached_under(app, &name);
    if let (profile, Some(database)) = crate::conn::split_conn(&name) {
        let profile = profile.to_owned();
        let failure = catalog::Failure::now(
            why.clone(),
            server.message.clone(),
            server.code.as_deref(),
            true,
        );
        app.catalog_of(&profile)
            .failures
            .insert(vec![database.to_owned()], failure);
        save_cache(app, &profile);
    }
    app.failed.insert(name, why);
}

impl App {
    /// A Browse page, including its filter and any pending reply, belongs
    /// to the read-only connection that prepared it.
    pub(super) fn expire_browse(&mut self, conn: &str) {
        if self.active == conn && self.content.expire_browse() {
            self.clear_grid();
        }
        if let Some(tabs) = self.tabs.get_mut(conn) {
            tabs.expire_browse();
        }
    }

    fn clear_profile_results(&mut self, profile: &str) {
        self.clear_profile_completions(profile);
        for (conn, tabs) in &mut self.tabs {
            if crate::conn::split_conn(conn).0 == profile {
                tabs.expire_browse();
                tabs.clear_grids();
            }
        }
        if self.active_profile() == profile {
            self.content.expire_browse();
            self.clear_grid();
        }
    }
}

/// The idle sweep closed these.
///
/// A connection it closed reopens silently on next use, so the tree
/// must not show it as one that was never opened — the second has not
/// been tried and may yet prompt for a password.
pub(super) fn swept(app: &mut App, names: &[String], by: ClosedBy) {
    let ended_session = names
        .iter()
        .any(|name| app.dbs.get(name).is_some_and(|db| db.keeps_session()));
    for name in names {
        app.dbs.remove(name);
        app.clear_completion(name);
        app.expire_browse(name);
        app.workspace.went_idle(name);
    }
    app.status = match by {
        ClosedBy::Idle => format!("closed idle: {}", names.join(", ")),
        ClosedBy::Reload => format!(
            "closed {}: the config changed how it opens · ⏎ reopens",
            names.join(", ")
        ),
    };
    if ended_session {
        app.status
            .push_str(" · SQL session ended; uncommitted work cannot continue");
    }
}

/// Let go of one connection.
///
/// Deliberately not a toggle with `⏎`: the same key doing a harmless
/// thing and a destructive one depending on invisible state is how you
/// kill a running query by reflex.
///
/// Ask before cancelling a running query or losing a writable SQL session's
/// uncommitted work. Read-only connections reopen without that risk.
pub(super) fn disconnect(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    profile: String,
) {
    // a second database open on its own counts: `x` closes that too
    if !app
        .dbs
        .keys()
        .any(|n| crate::conn::split_conn(n).0 == profile)
    {
        app.status = format!("{profile} is not open");
        return;
    }
    // only the active connection can have a user query in flight
    if profile == app.active_profile() && app.running.is_some() {
        app.confirm = Some(Confirm {
            question: format!("{profile} is running a query — close it anyway?  y / n"),
            action: Pending::Disconnect(profile),
        });
        return;
    }
    if app
        .dbs
        .iter()
        .any(|(name, db)| crate::conn::split_conn(name).0 == profile && db.keeps_session())
    {
        app.confirm = Some(Confirm {
            question: format!("close {profile}'s SQL session and lose uncommitted work?  y / n"),
            action: Pending::Disconnect(profile),
        });
        return;
    }
    close_now(app, reg, tx, profile);
}

/// The close itself, once there is nothing left to ask about.
///
/// Every connection of the profile goes: on Postgres a second database is
/// a connection of its own, and its rows go with the profile's tree, so
/// one left open would be open with nothing on screen to say so.
pub(super) fn close_now(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    profile: String,
) {
    let ours = |name: &str| crate::conn::split_conn(name).0 == profile;
    // Taking `running` unconditionally would discard the *active*
    // connection's handle when closing some other connection, orphaning
    // its query server-side. It is cancelled on the connection it runs on,
    // which may be one of the profile's second databases.
    let running = ours(&app.active)
        .then(|| app.running.take().zip(app.db()))
        .flatten();
    let names: Vec<String> = app
        .dbs
        .keys()
        .chain(app.pending_schemas.keys())
        .filter(|n| ours(n) && **n != profile)
        .cloned()
        .collect();
    for name in &names {
        app.dbs.remove(name);
        app.pending_schemas.remove(name);
        app.invalidate(name);
    }
    app.dbs.remove(&profile);
    app.clear_profile_results(&profile);
    app.catalogs.remove(&profile);
    app.workspace.collapse(&profile);
    app.workspace.opened(&profile); // deliberately closed, not swept
    let origin = app.invalidate(&profile);
    app.busy = app.running.is_some();
    app.status = format!("closed {profile} · ⏎ to open it again");

    let (reg, tx) = (reg.clone(), tx.clone());
    tokio::spawn(async move {
        // disconnecting is not cancelling: a server keeps executing for
        // a client that merely hung up
        let failed = match running {
            Some((running, db)) => cancel_in_flight(&db, Some(running)).await,
            None => None,
        };
        crate::conn::close_profile(&reg, &profile).await;
        if let Some(why) = failed {
            let _ = tx.send(Msg::Work(origin, Work::Aside(why))).await;
        }
    });
}

/// Commit an already-open choice before moving any editor state. A query's
/// cancellation handle belongs to the connection it started on.
pub(super) fn activate_open(
    app: &mut App,
    reg: &Mutex<Registry>,
    name: String,
    db: &Arc<Db>,
) -> bool {
    if name != app.active && app.running.is_some() {
        app.status = "wait for the current query or press Esc to cancel".into();
        return false;
    }
    let seq = app.switch_seq + 1;
    {
        let Ok(mut registry) = reg.try_lock() else {
            app.status = "connections are changing · try again".into();
            return false;
        };
        if !registry.activate_open(&name, db, seq) {
            app.status = format!("{name} is no longer available · reopen it first");
            return false;
        }
    }
    app.switch_seq = seq;
    app.switching_to = Some(name.clone());
    app.busy = app.running.is_some();
    app.swap_buffer(&name);
    app.active = name;
    app.access = db.access();
    true
}

/// Move to another profile. The in-flight query is cancelled server-side
/// first: leaving one running against a connection the user has navigated
/// away from is the abandoned-query problem again.
pub(super) fn request_switch(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    name: String,
) {
    if name == app.active
        && let Some(db) = app.db()
    {
        if activate_open(app, reg, name, &db) {
            app.status = format!("already on {}", app.active);
        }
        return;
    }
    app.switch_seq += 1;
    let seq = app.switch_seq;
    app.switching_to = Some(name.clone());
    let staying = app.active.clone();
    let leaving = (app.running.take(), app.db(), app.active.clone());

    // the connection being opened is invalidated before the task starts, so
    // anything still in flight for that name is stale on arrival. Other
    // connections are untouched — that is the point of a per-profile epoch.
    let origin = app.invalidate(&name);
    if let (Some(running), Some(db), from) = leaving {
        // addressed after the invalidation, which may have been its own
        let to = app.origin(&from);
        cancel_aside(db, running, tx, to);
    }
    app.busy = true;
    app.status = format!("opening {name}… (may prompt for a password)");

    let (reg, tx) = (reg.clone(), tx.clone());
    tokio::spawn(async move {
        // the lock is held only to look and to file: the helper and the
        // connect run without it, so a slow one holds up nothing else
        let work = match crate::conn::acquire(&reg, &name).await {
            Ok(db) => {
                reg.lock().await.switched(&name, seq);
                Work::Connected(name, db)
            }
            Err(e) => {
                reg.lock().await.switched(&staying, seq);
                Work::SwitchFailed(name, whole(&e), crate::db::ServerError::from_error(&e))
            }
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Reopen the active profile at the other access level. A swap, not a flag:
/// the new connection goes through the same constructor as any other, so a
/// read-only one is read-only because the server confirmed it.
pub(super) fn request_access(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    access: Access,
) {
    app.confirm = None;
    if app.read_only_lock && access == Access::ReadWrite {
        app.status = "this run was started with --read-only".into();
        return;
    }
    // a read-only group is the stronger statement; reopening would only
    // come back read-only again, without saying why
    let profile = app.active_profile().to_owned();
    if access == Access::ReadWrite
        && let Some(g) = app
            .profiles
            .iter()
            .find(|r| r.name == profile)
            .and_then(|r| r.group.as_ref())
            .filter(|g| g.read_only)
    {
        app.status = format!(
            "{profile} is in read-only group {} — change the group to write",
            g.name
        );
        return;
    }
    if access == app.access {
        app.status = format!("already {}", verbose(access));
        return;
    }
    if app.db().is_some_and(|db| db.keeps_session()) {
        app.confirm = Some(Confirm {
            question: "changing access closes the SQL session and loses uncommitted work. continue?  y / n".into(),
            action: Pending::Reopen(access),
        });
        return;
    }
    // loosening a production profile is the one case worth interrupting for;
    // tightening a connection without a writable SQL session is safe
    let production = app
        .profiles
        .iter()
        .any(|r| r.name == app.active && r.production);
    if production && access == Access::ReadWrite {
        app.confirm = Some(Confirm {
            question: format!("make PRODUCTION {} writable?  y / n", app.active),
            action: Pending::Reopen(access),
        });
        return;
    }
    reopen(app, reg, tx, access);
}

/// Remove a profile from the config file and reload.
pub(super) fn delete_profile(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    name: &str,
) {
    let path = crate::config::Config::path();
    if let Err(e) = crate::config_edit::remove(&path, name) {
        app.status = whole(&e);
        return;
    }
    app.status = format!("deleted {name}");
    reload_profiles(reg, tx, app.origin(&app.active), path);
}

/// Read the config back and hand the registry the new profile list.
///
/// Read back rather than trusting what was written, as `create_config`
/// does: a file adit wrote that does not parse is a bug worth hearing
/// about from the same path a hand-edited one would report it.
pub(super) fn reload_profiles(
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    origin: Origin,
    path: std::path::PathBuf,
) {
    let (reg, tx) = (reg.clone(), tx.clone());
    tokio::spawn(async move {
        let work = match crate::config::Config::load(&path) {
            Ok(cfg) => {
                let (closed, rows) = crate::conn::adopt(&reg, cfg).await;
                let _ = tx.send(Msg::Work(origin, Work::Profiles(rows))).await;
                // the message the idle sweep sends, so the tree stops
                // claiming they are open by the path that already knows
                // how — and after the reload, so "profiles loaded" does
                // not write over what was closed
                if !closed.is_empty() {
                    let _ = tx.send(Msg::Closed(closed, ClosedBy::Reload)).await;
                }
                return;
            }
            Err(e) => Work::Status(format!(
                "wrote it, but could not read it back: {}",
                whole(&e)
            )),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

/// Offer to write a config when there is none.
///
/// This is all that is left of `␣p`. With every connection a row in the
/// tree there is nothing to pick between — but the case where there are
/// no connections at all still needs an answer, and it is the first
/// thing a stranger meets.
///
/// `path` is passed rather than read from `Config::path()` here, so the
/// branch can be exercised without reaching for the real one, and so
/// the question and the write cannot name different files.
pub(super) fn offer_config(app: &mut App, path: &std::path::Path) {
    if path.exists() {
        // It used to print the path and the profile count, which is a
        // fact nobody pressed a key to learn. `a` and `e` in the tree
        // cover one profile each; this is the whole file, in the editor
        // the user already has opinions about.
        app.edit_config = true;
        return;
    }
    app.confirm = Some(Confirm {
        question: format!("no config at {} — create one?  y / n", path.display()),
        action: Pending::CreateConfig(path.to_path_buf()),
    });
}

/// Hand the terminal to the user's editor, on the config file.
///
/// `$VISUAL` then `$EDITOR`, which is the order every other terminal
/// program uses, and `vi` only as a last resort — picking something
/// fancier as a fallback would be choosing for somebody who has not
/// chosen.
///
/// Blocking on purpose: adit has given the terminal away and has nothing
/// to draw until it comes back.
pub(super) fn edit_config_file() -> Result<()> {
    let path = crate::config::Config::path();
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());

    // split, so `EDITOR="code -w"` works — it is a command line, not a
    // program name, and treating it as one is a common way to be unusable
    // for half the people who set it
    let mut parts = editor.split_whitespace();
    let program = parts
        .next()
        .context("$EDITOR is set but empty; unset it or name an editor")?;
    let began = std::time::Instant::now();
    let status = std::process::Command::new(program)
        .args(parts)
        .arg(&path)
        .status()
        .with_context(|| format!("running {editor}"))?;
    anyhow::ensure!(status.success(), "{editor} exited with {status}");

    // A GUI editor hands the file to an already-running window and
    // returns at once unless told to wait, so adit would reload a file
    // nobody had edited yet and then never reload the version they did.
    // That is a confusing failure to be left to work out alone.
    anyhow::ensure!(
        began.elapsed() >= std::time::Duration::from_millis(300),
        "{editor} returned immediately, so nothing has been edited yet. \
         A windowed editor needs a wait flag — `zed --wait`, `code -w`, \
         `subl -w` — set in $VISUAL or $EDITOR."
    );
    Ok(())
}

/// A connection opened.
///
/// `name` may be `profile` or `profile/database`. What belongs to the
/// profile — the tree, the expanded state — takes the profile half; what
/// belongs to the connection — `active`, `dbs`, the parked buffers —
/// holds the whole thing, so a second database's tabs are put away and
/// taken back under the same key.
pub(super) fn connected(app: &mut App, name: &str, db: &Arc<Db>, tx: &mpsc::Sender<Msg>) {
    app.busy = false;
    app.running = None;
    let (profile, database) = crate::conn::split_conn(name);
    let (profile, database) = (profile.to_owned(), database.map(str::to_owned));
    app.swap_buffer(name);
    app.failed.remove(&profile);
    // a retry that worked takes its mark away, on the row and in the map
    // the status line was written from
    app.failed.remove(name);
    if let Some(database) = database {
        app.catalog_of(&profile).failures.remove(&vec![database]);
    }
    app.active.clear();
    app.active.push_str(name);
    app.access = db.access();
    app.dbs.insert(name.to_owned(), db.clone());
    // the grid belongs to the connection that produced it. One of this
    // connection's own, parked in its tab while you were elsewhere — a
    // result that finished after you left among them — is left alone;
    // anything else is another server's rows and goes
    if app.result_from != name {
        app.clear_grid();
    }
    app.status = format!("on {name} · {}", verbose(app.access));
    app.workspace.expand(&profile);
    app.workspace.opened(&profile);

    // A second database of a profile already has its tree; what it was
    // opened for is its schemas. Reloading the database list here would
    // wipe the tree this database is a row in.
    if let Some(database) = app.pending_schemas.remove(name) {
        app.busy = true;
        let origin = app.origin(&profile);
        spawn_schemas(db, tx, database, origin);
        refresh_stale_tables(app, tx, name, db);
        return;
    }
    load_catalog_if_needed(app, tx);
    refresh_stale_tables(app, tx, name, db);
}

/// A freshly written config's profiles.
pub(super) fn profiles_reloaded(app: &mut App, rows: Vec<ProfileRow>) {
    app.status = format!("{} profiles loaded", rows.len());
    // under `-g`, a profile edited out of the group leaves the session,
    // and says where it went rather than just disappearing
    if !app.scope.is_empty() {
        let gone: Vec<&str> = app
            .profiles
            .iter()
            .filter(|old| !rows.iter().any(|new| new.name == old.name))
            .map(|old| old.name.as_str())
            .collect();
        if !gone.is_empty() {
            app.status = format!(
                "{} left this session: no longer in {}",
                gone.join(", "),
                app.scope.join("+")
            );
        }
    }
    // A profile pointed somewhere else keeps nothing it listed before: the
    // next reply would merge into the old server's tree and be saved under
    // the new target, which is the mismatch the fingerprint exists to stop.
    // Its in-flight replies are from the old target too, so they go.
    let moved: Vec<String> = app
        .profiles
        .iter()
        .filter(|old| {
            !rows
                .iter()
                .any(|new| new.name == old.name && new.target == old.target)
        })
        .map(|p| p.name.clone())
        .collect();
    for name in moved {
        app.catalogs.remove(&name);
        app.invalidate(&name);
        let secondary: Vec<_> = app
            .tabs
            .keys()
            .filter(|key| **key != name && crate::conn::split_conn(key).0 == name)
            .cloned()
            .collect();
        for key in secondary {
            app.invalidate(&key);
        }
        app.clear_profile_results(&name);
    }
    app.profiles = rows;
}

/// Write the reference config, then pick up the profiles in it.
///
/// Not a wizard: adit writes the file it already ships as an example and
/// says where. Editing it is the editor's job, and the task that started
/// this project is explicit that config must work without a wizard.
pub(super) fn create_config(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    path: std::path::PathBuf,
) {
    if let Err(e) = crate::config::write_example(&path) {
        app.status = whole(&e);
        return;
    }
    app.status = format!("wrote {} — edit it, then ␣p", path.display());

    let (reg, tx) = (reg.clone(), tx.clone());
    let origin = app.origin(&app.active);
    tokio::spawn(async move {
        // reading it back rather than trusting what was written: a
        // template that does not parse is a bug worth hearing about from
        // the same path a hand-edited file would report it
        let work = match crate::config::Config::load(&path) {
            Ok(cfg) => {
                // nothing to close: this path only runs where there was
                // no config at all, so no profile has changed under a
                // connection
                Work::Profiles(crate::conn::adopt(&reg, cfg).await.1)
            }
            Err(e) => Work::Status(format!(
                "wrote it, but could not read it back: {}",
                whole(&e)
            )),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

pub(super) fn reopened(
    app: &mut App,
    name: String,
    access: Access,
    db: Arc<Db>,
    tx: &mpsc::Sender<Msg>,
) {
    // A swap may finish while all of this connection's tabs are parked.
    // SQL keeps its grid. Browse requires the original read-only target.
    if !access.is_read_only()
        || app.dbs.get(&name).is_none_or(|old| {
            old.access() != access || old.connected_database() != db.connected_database()
        })
    {
        app.expire_browse(&name);
    }
    let active = name == app.active;
    app.clear_completion(&name);
    app.dbs.insert(name, db);
    if !active {
        return;
    }
    app.busy = false;
    app.running = None;
    app.access = access;
    app.status = format!("{} is now {}", app.active, verbose(access));
    // the swap replaced the connection the first fetch was made on
    load_catalog_if_needed(app, tx);
}

pub(super) fn reopen(
    app: &mut App,
    reg: &Arc<Mutex<Registry>>,
    tx: &mpsc::Sender<Msg>,
    access: Access,
) {
    let leaving = (app.running.take(), app.db());
    // the same connection at a different access level is a new connection
    let active = app.active.clone();
    let origin = app.invalidate(&active);
    if let (Some(running), Some(db)) = leaving {
        cancel_aside(db, running, tx, origin.clone());
    }
    app.busy = true;
    app.status = format!("reopening {} as {}…", app.active, verbose(access));

    let (reg, tx, name) = (reg.clone(), tx.clone(), app.active.clone());
    tokio::spawn(async move {
        let work = match crate::conn::reopen(&reg, &name, access).await {
            Ok(db) => Work::Reopened(access, db),
            Err(e) => Work::ReopenFailed(access, whole(&e)),
        };
        let _ = tx.send(Msg::Work(origin, work)).await;
    });
}

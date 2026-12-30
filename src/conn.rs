//! Open connections, one per profile, opened on first use.
//!
//! Reconnecting on every switch is the obvious design and the wrong one: over
//! a VPN it is slow, and with `password_command` it means a GPG prompt each
//! time. So connections are kept — but not forever, because a laptop that
//! sleeps with several pools open wakes with several dead ones.
//!
//! ## The lock
//!
//! The UI shares one `Mutex<Registry>`, and nothing slow happens while it
//! is held. Opening a connection may run a password helper that waits a
//! minute for a pinentry; held across that, it kept every other profile
//! from being switched to, closed or swept. So an open is three steps: a
//! ticket under the lock, which snapshots what to open and at what access;
//! the helper and the connect outside it; and a commit under it again,
//! which inserts only if the ticket is still current and what it
//! snapshotted is still what the config and the session say. Closing is
//! the same: an entry leaves the map under the lock and is closed after.
//! [`acquire`], [`reopen`], [`close`], [`close_idle`], [`close_all`] and
//! [`adopt`] are those steps over the shared lock; the methods of the same
//! names are for a caller that owns its registry outright.

use crate::config::{Backend, Config, DefaultAccess, Group, Profile, group_of};
use crate::db::{Access, Creds, Db};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};

/// How long a connection nobody is using may stay open.
pub const IDLE_TIMEOUT: Duration = Duration::from_mins(5);

/// How often to look for idle connections. Far coarser than the timeout, so
/// the sweep is cheap and its cost does not scale with how long adit runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(30);

/// Which opening of a connection a spawned reply belongs to.
///
/// Each connection has its own, moved on when it is closed, reopened or
/// swapped, and every catalog and query task carries the one it started
/// under. A reply from an opening that has since gone is dropped instead of
/// populating the tree with what that connection used to be — the kind of
/// bug that shows PostgreSQL's schemas under `ClickHouse` and looks like a
/// rendering glitch rather than the wrong database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Generation(u64);

impl Generation {
    pub const FIRST: Generation = Generation(0);

    #[must_use]
    pub fn next(self) -> Self {
        Generation(self.0 + 1)
    }
}

/// What the tree needs to draw a profile's row. Snapshotted once at startup: the
/// event loop must never block on the registry's lock to render a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRow {
    pub name: String,
    pub production: bool,
    /// `Profile::fingerprint`, so the catalog cache can tell whether what
    /// it saved belongs to what this profile points at now
    pub target: String,
    /// the group it is drawn under, if any
    pub group: Option<GroupRow>,
}

/// A profile's group, as the tree draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRow {
    pub name: String,
    /// its place in `[tree] group_order`, or after every named one
    pub rank: usize,
    pub production: bool,
    /// a read-only group: no session choice and no flag makes its members
    /// writable
    pub read_only: bool,
}

struct Entry {
    db: Arc<Db>,
    idle_since: Option<Instant>,
}

/// What an open being waited on ends in, for everyone waiting on it.
type Outcome = Option<std::result::Result<Arc<Db>, OpenFailed>>;

/// An open in flight. A second request for the same connection waits on
/// it rather than running the helper a second time.
struct Pending {
    id: u64,
    done: watch::Receiver<Outcome>,
    /// what it was opened from, to tell whether it still applies
    configured: Profile,
    access: Access,
    swap: bool,
}

/// Leave to open one connection, taken under the lock and spent under it.
pub struct Ticket {
    id: u64,
    name: String,
    configured: Profile,
    /// `configured` with the database this connection is bound to
    profile: Profile,
    access: Access,
    /// an access swap, which replaces the open connection and records the
    /// session's choice, rather than a first open
    swap: bool,
    done: watch::Sender<Outcome>,
}

/// What a request for a connection found.
pub enum Prepared {
    Ready(Arc<Db>),
    /// another request is opening it; this is its outcome, when it comes,
    /// and whether that open is an access swap
    Wait(watch::Receiver<Outcome>, bool),
    Open(Box<Ticket>),
}

/// An open that failed, shared with whoever waited for it.
///
/// Transparent: it says what the error said, and its causes are the
/// error's causes, so `ServerError` and the `adit:gpg-blocked` check find
/// in it exactly what they would have found in the original.
#[derive(Debug, Clone)]
pub struct OpenFailed(Arc<anyhow::Error>);

impl std::fmt::Display for OpenFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&*self.0, f)
    }
}

impl std::error::Error for OpenFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        (**self.0).source()
    }
}

pub struct Registry {
    profiles: BTreeMap<String, Profile>,
    groups: BTreeMap<String, Group>,
    group_order: Vec<String>,
    /// `adit -g`: the only groups this run may reach. Empty is no limit.
    scope: Vec<String>,
    open: HashMap<String, Entry>,
    /// what the config says when a profile does not
    default_access: DefaultAccess,
    /// what the user last chose with `␣r`. Once set it holds for every
    /// connection opened afterwards: choosing read-only and then opening
    /// another database should not quietly hand back a writable one.
    session_access: Option<Access>,
    /// `--read-only` was given. A floor nothing in the session can lift:
    /// not the profile, not `default_access`, not `␣r`.
    locked_read_only: bool,
    pending: HashMap<String, Pending>,
    next_ticket: u64,
    /// the connection the latest switch was to, and that switch's number.
    /// Switches finish out of order now that one does not wait for
    /// another, and only the latest may say which connections are idle.
    active: Option<(String, u64)>,
}

/// Name a connection: a profile, and on Postgres the database within
/// it that the connection is bound to.
///
/// Postgres cannot query across databases, so reaching a second one
/// means a second connection — and it must be a *connection*, opened
/// through the registry with the profile's access level, not a side
/// path that would skip the read-only verification.
pub fn conn_key(profile: &str, database: Option<&str>) -> String {
    match database {
        Some(d) => format!("{profile}/{d}"),
        None => profile.to_owned(),
    }
}

/// The profile a connection name belongs to, and the database if it
/// names one. Profile names cannot contain a slash; `Config::load`
/// refuses them.
pub fn split_conn(name: &str) -> (&str, Option<&str>) {
    match name.split_once('/') {
        Some((profile, database)) => (profile, Some(database)),
        None => (name, None),
    }
}

impl Registry {
    pub fn new(config: Config) -> Self {
        Self {
            default_access: config.default_access,
            profiles: config.profiles,
            groups: config.groups,
            group_order: config.tree.group_order,
            scope: Vec::new(),
            open: HashMap::new(),
            session_access: None,
            locked_read_only: false,
            pending: HashMap::new(),
            next_ticket: 0,
            active: None,
        }
    }

    /// `--read-only`: refuse writes for this run whatever the config says.
    ///
    /// A *flag* rather than a remembered choice, deliberately: a
    /// persisted permission outlives the reason for it, and the
    /// convenience it would buy is already available by writing
    /// `read_only = true` in the profile. This is explicit, it lasts
    /// exactly one run, and there is deliberately no `--read-write` to
    /// match it — loosening stays a deliberate keystroke on the connection
    /// itself.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.locked_read_only = true;
        self
    }

    /// Hold this registry to `groups` for the rest of the run. The config
    /// it was built from should already be `Config::scoped`; this is what
    /// makes a later reload honour the same limit.
    #[must_use]
    pub fn scope(mut self, groups: Vec<String>) -> Self {
        self.profiles
            .retain(|_, p| p.group.as_ref().is_some_and(|g| groups.contains(g)));
        self.scope = groups;
        self
    }

    pub fn scope_of(&self) -> &[String] {
        &self.scope
    }

    pub fn is_locked_read_only(&self) -> bool {
        self.locked_read_only
    }

    /// One connection and no config at all: what `--demo` runs on.
    pub fn with_connection(name: &str, db: Arc<Db>) -> Self {
        let mut open = HashMap::new();
        open.insert(
            name.to_owned(),
            Entry {
                db,
                idle_since: None,
            },
        );
        Self {
            profiles: BTreeMap::new(),
            groups: BTreeMap::new(),
            group_order: Vec::new(),
            scope: Vec::new(),
            open,
            default_access: DefaultAccess::default(),
            session_access: None,
            locked_read_only: false,
            pending: HashMap::new(),
            next_ticket: 0,
            active: None,
        }
    }

    /// Adopt a connection the caller already opened, so the first profile is
    /// not opened twice on startup.
    pub fn insert(&mut self, name: &str, db: Arc<Db>) {
        self.open.insert(
            name.to_owned(),
            Entry {
                db,
                idle_since: None,
            },
        );
    }

    pub fn names(&self) -> Vec<String> {
        // profiles that exist only as a live connection still belong in the
        // tree, or `--demo` would show an empty one
        let mut names: Vec<String> = self.profiles.keys().cloned().collect();
        for name in self.open.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names.sort();
        names
    }

    pub fn is_open(&self, name: &str) -> bool {
        self.open.contains_key(name)
    }

    pub fn is_production(&self, name: &str) -> bool {
        self.profiles
            .get(name)
            .is_some_and(|p| p.is_production(name))
            || group_of(&self.profiles, &self.groups, name)
                .is_some_and(|(_, g)| g.production == Some(true))
    }

    /// The group that holds `name` read-only, if one does. Nothing a session
    /// can do loosens it: not `␣r`, not `--allow-writes`.
    pub fn read_only_group(&self, name: &str) -> Option<String> {
        let (profile, _) = split_conn(name);
        group_of(&self.profiles, &self.groups, profile)
            .filter(|(_, g)| g.read_only == Some(true))
            .map(|(n, _)| n.to_owned())
    }

    /// Access for a profile about to be opened, strictest-wins where it
    /// matters: `--read-only` beats everything, then an explicit session
    /// choice, then the profile, then `default_access`. The one thing a session choice may not do is make a
    /// profile marked `production` writable behind the user's back — that
    /// still takes a deliberate `␣r` on the connection itself.
    pub fn access_for(&self, name: &str) -> Access {
        if self.locked_read_only || self.read_only_group(name).is_some() {
            return Access::ReadOnly;
        }
        let configured = self
            .profiles
            .get(name)
            .and_then(|p| p.read_only)
            .unwrap_or_else(|| self.default_access.is_read_only());
        let wanted = self
            .session_access
            .unwrap_or_else(|| Access::read_only(configured));
        if wanted == Access::ReadWrite && self.is_production(name) && configured {
            return Access::ReadOnly;
        }
        wanted
    }

    pub fn session_access(&self) -> Option<Access> {
        self.session_access
    }

    /// Replace the profile list with a newly loaded config.
    ///
    /// Returns the connections it closed, so the UI can say so.
    ///
    /// A profile that changed takes its connection with it. Leaving them
    /// open meant that editing a host and reloading left you talking to
    /// the old one while the tree said "connected" — reported 2026-10-07,
    /// and the reporter was right that nobody expects that.
    ///
    /// Only the ones that changed. Closing every connection because one
    /// profile was edited would throw away work nobody asked to lose, and
    /// a profile adit did not touch has no reason to reconnect.
    pub async fn adopt(&mut self, config: Config) -> Vec<String> {
        let (names, closing) = self.adopt_detached(config);
        close_each(closing).await;
        names
    }

    /// [`Registry::adopt`] without the closing: the connections it closed
    /// come back, out of the map, for the caller to close once the lock is
    /// released.
    pub fn adopt_detached(&mut self, mut config: Config) -> (Vec<String>, Vec<Arc<Db>>) {
        // a scope set at the start is not widened by editing the file: a
        // profile moved out of the group leaves, one moved in arrives
        if !self.scope.is_empty() {
            config.retain_groups(&self.scope);
        }
        let mut stale: Vec<String> = self
            .open
            .keys()
            .filter(|name| {
                // a secondary database's connection belongs to its profile
                let (profile, _) = split_conn(name);
                // its group's settings are part of what it was opened with
                self.profiles.get(profile) != config.profiles.get(profile)
                    || group_of(&self.profiles, &self.groups, profile).map(|(_, g)| g)
                        != group_of(&config.profiles, &config.groups, profile).map(|(_, g)| g)
            })
            .cloned()
            .collect();
        // So is the access it resolved to, which can change with nothing in
        // the profile or its group changing: one that inherited
        // `default_access` kept a writable pool after the default was made
        // read-only. Compared through `access_for` before and after, so a
        // profile's own `read_only` or a `␣r` choice that still decides it
        // leaves the connection alone.
        let access_before: Vec<(String, Access)> = self
            .open
            .keys()
            .filter(|name| !stale.contains(name))
            .map(|name| (name.clone(), self.access_for(split_conn(name).0)))
            .collect();

        self.default_access = config.default_access;
        self.profiles = config.profiles;
        self.groups = config.groups;
        self.group_order = config.tree.group_order;
        stale.extend(
            access_before
                .into_iter()
                .filter(|(name, was)| self.access_for(split_conn(name).0) != *was)
                .map(|(name, _)| name),
        );
        // an open still in flight from what was just replaced would insert
        // a connection to the old settings; commit checks too, but this
        // stops anyone new waiting on it
        self.cancel_stale_opens();
        let closing = stale.iter().filter_map(|n| self.take(n)).collect();
        (stale, closing)
    }

    pub fn rows(&self) -> Vec<ProfileRow> {
        self.names()
            .into_iter()
            .map(|name| ProfileRow {
                production: self.is_production(&name),
                target: self
                    .profiles
                    .get(&name)
                    .map_or_default(Profile::fingerprint),
                group: group_of(&self.profiles, &self.groups, &name).map(|(g, settings)| {
                    GroupRow {
                        name: g.to_owned(),
                        rank: self
                            .group_order
                            .iter()
                            .position(|o| o == g)
                            .unwrap_or(self.group_order.len()),
                        production: settings.production == Some(true),
                        read_only: settings.read_only == Some(true),
                    }
                }),
                name,
            })
            .collect()
    }

    /// The connection for `name`, opening it if needed. Marks it in use, so
    /// the sweep leaves it alone.
    ///
    /// For a registry nobody else holds; the UI's shared one goes through
    /// [`acquire`], which keeps the open outside the lock.
    pub async fn acquire(&mut self, name: &str) -> Result<Arc<Db>> {
        match self.prepare(name, false)? {
            Prepared::Ready(db) => Ok(db),
            // not reachable without waiting: a pending open is ignored here
            Prepared::Wait(done, _) => wait(name, done).await,
            Prepared::Open(ticket) => {
                let opened = open(&ticket.name, &ticket.profile, ticket.access).await;
                let (db, closing) = self.commit(&ticket, opened);
                close_each(closing).await;
                db
            }
        }
    }

    /// The first step of opening `name`: the connection if it is open, the
    /// open already under way if `join` and there is one, or a ticket to
    /// open it.
    ///
    /// The pending open comes first. During an access swap the old
    /// connection is still in the map — a failed swap must leave it there —
    /// and handing it out would hand out a pool the swap is about to close.
    pub fn prepare(&mut self, name: &str, join: bool) -> Result<Prepared> {
        if let Some(p) = self.pending.get(name) {
            // an error here is a sender gone without an answer: the open
            // was abandoned, and waiting on it would be waiting forever
            if join && p.done.has_changed().is_ok() {
                return Ok(Prepared::Wait(p.done.clone(), p.swap));
            }
            if p.done.has_changed().is_err() || !p.swap {
                self.pending.remove(name);
            }
        }
        if let Some(entry) = self.open.get_mut(name) {
            entry.idle_since = None;
            return Ok(Prepared::Ready(entry.db.clone()));
        }
        let (profile_name, database) = split_conn(name);
        let configured = self
            .profiles
            .get(profile_name)
            .with_context(|| format!("unknown profile {profile_name:?}"))?
            .clone();
        // the one difference between a profile's connection and one of
        // its other databases, so everything else — the password
        // command, the access level, the verification — is identical
        let mut profile = configured.clone();
        if let Some(d) = database {
            d.clone_into(&mut profile.database);
        }
        let access = self.access_for(profile_name);
        Ok(Prepared::Open(Box::new(
            self.ticket(name, configured, profile, access, false),
        )))
    }

    fn ticket(
        &mut self,
        name: &str,
        configured: Profile,
        profile: Profile,
        access: Access,
        swap: bool,
    ) -> Ticket {
        self.next_ticket += 1;
        let (done, waiting) = watch::channel(None);
        self.pending.insert(
            name.to_owned(),
            Pending {
                id: self.next_ticket,
                done: waiting,
                configured: configured.clone(),
                access,
                swap,
            },
        );
        Ticket {
            id: self.next_ticket,
            name: name.to_owned(),
            configured,
            profile,
            access,
            swap,
            done,
        }
    }

    /// The last step: keep what `ticket` opened, if it still applies.
    ///
    /// It does not when the ticket was superseded — the connection closed
    /// with `x`, the config reloaded, another swap begun — or when what it
    /// snapshotted is no longer what the config and the session say: a
    /// writable pool opened before the default was tightened is not let in
    /// after it. Checked here as well as by those who cancel tickets, so a
    /// way of changing policy that forgets to cancel cannot get one in.
    ///
    /// Returns the connection or why not, and the pools to close once the
    /// lock is released: the one being replaced, or this one, unwanted.
    pub fn commit(
        &mut self,
        ticket: &Ticket,
        opened: Result<Db>,
    ) -> (Result<Arc<Db>>, Vec<Arc<Db>>) {
        let current = self
            .pending
            .get(&ticket.name)
            .is_some_and(|p| p.id == ticket.id);
        if current {
            self.pending.remove(&ticket.name);
        }
        let db = match opened {
            Ok(db) => Arc::new(db),
            Err(e) => return (Err(failed(ticket, e)), Vec::new()),
        };
        if !(current
            && still_holds(
                self,
                &ticket.name,
                &ticket.configured,
                ticket.access,
                ticket.swap,
            ))
        {
            let why = anyhow::anyhow!(
                "{} changed while it was opening; ⏎ to open it again",
                ticket.name
            );
            return (Err(failed(ticket, why)), vec![db]);
        }
        let mut closing = Vec::new();
        if ticket.swap {
            // an explicit choice, so it holds for everything opened afterwards
            self.session_access = Some(ticket.access);
            // and an open still in flight at the level just left is not let in
            self.cancel_stale_opens();
        } else if let Some(entry) = self.open.get_mut(&ticket.name) {
            // opened meanwhile by a caller that did not wait: one is enough
            entry.idle_since = None;
            let kept = entry.db.clone();
            let _ = ticket.done.send(Some(Ok(kept.clone())));
            return (Ok(kept), vec![db]);
        }
        // the level being left gives its sockets back now rather than
        // lingering until the idle sweep
        if let Some(old) = self.open.insert(
            ticket.name.clone(),
            Entry {
                db: db.clone(),
                idle_since: None,
            },
        ) {
            closing.push(old.db);
        }
        let _ = ticket.done.send(Some(Ok(db.clone())));
        (Ok(db), closing)
    }

    /// Reopen a profile at a different access level.
    ///
    /// Access is fixed when a connection is built, so this is a swap rather
    /// than a flag: the old connection is closed and a new one opened, which
    /// means the read-only guard is established and confirmed by the same
    /// constructor as always. Switching to read-only really is read-only.
    pub async fn reopen_with(&mut self, name: &str, access: Access) -> Result<Arc<Db>> {
        let ticket = self.prepare_swap(name, access)?;
        let opened = open(&ticket.name, &ticket.profile, ticket.access).await;
        let (db, closing) = self.commit(&ticket, opened);
        close_each(closing).await;
        db
    }

    /// The ticket for [`Registry::reopen_with`].
    ///
    /// Opened before anything changes, so a failure leaves everything as
    /// it was: the old connection open and registered, and no choice
    /// recorded. Closing first left nothing open, and the UI holding a
    /// pool that no longer answered, behind a badge saying "still".
    pub fn prepare_swap(&mut self, name: &str, access: Access) -> Result<Ticket> {
        ensure!(
            !(self.locked_read_only && access == Access::ReadWrite),
            "this run was started with --read-only"
        );
        // Here and not only in the UI: this hands `access` straight to the
        // constructor, so a refusal that lived only in the key handler
        // would be the one layer between `␣r` and a writable prod member.
        if access == Access::ReadWrite
            && let Some(g) = self.read_only_group(name)
        {
            anyhow::bail!("{name} is in read-only group {g}");
        }
        let profile = self
            .profiles
            .get(name)
            .cloned()
            .with_context(|| format!("profile {name:?} is not in the config"))?;
        Ok(self.ticket(name, profile.clone(), profile, access, true))
    }

    /// Where the latest switch left you, as far as the registry knows.
    pub fn switched_to(&self) -> Option<&str> {
        self.active.as_ref().map(|(n, _)| n.as_str())
    }

    /// Drop the pending opens that no longer apply, so nobody new waits on
    /// one; their own commit refuses them anyway.
    fn cancel_stale_opens(&mut self) {
        let stale: Vec<String> = self
            .pending
            .iter()
            .filter(|(name, p)| !still_holds(self, name, &p.configured, p.access, p.swap))
            .map(|(name, _)| name.clone())
            .collect();
        for name in stale {
            self.pending.remove(&name);
        }
    }

    /// The UI can still hold a pool while its idle-close or access-swap
    /// notification is in flight. Check identity and stop its idle clock
    /// under the same lock, without acquiring or opening a connection.
    pub(crate) fn activate_open(&mut self, name: &str, db: &Arc<Db>, seq: u64) -> bool {
        if !self
            .open
            .get(name)
            .is_some_and(|entry| Arc::ptr_eq(&entry.db, db))
            || self.pending.get(name).is_some_and(|p| p.swap)
        {
            return false;
        }
        self.switched(name, seq);
        true
    }

    /// A switch to `name`, the `seq`th, has its connection. The latest
    /// switch starts everything else's idle clock; one overtaken by a later
    /// switch starts its own, so a connection nobody ended up on is swept.
    pub fn switched(&mut self, name: &str, seq: u64) {
        if self
            .active
            .as_ref()
            .is_some_and(|(_, latest)| *latest > seq)
        {
            let active = self.active.as_ref().map(|(n, _)| n.as_str());
            if active != Some(name)
                && let Some(entry) = self.open.get_mut(name)
            {
                entry.idle_since.get_or_insert_with(Instant::now);
            }
            return;
        }
        self.active = Some((name.to_owned(), seq));
        if let Some(entry) = self.open.get_mut(name) {
            entry.idle_since = None;
        }
        self.release_all_but(name);
    }

    /// Start the idle clock for everything except the active profile.
    pub fn release_all_but(&mut self, active: &str) {
        let now = Instant::now();
        for (name, entry) in &mut self.open {
            if name != active && entry.idle_since.is_none() {
                entry.idle_since = Some(now);
            }
        }
    }

    /// Close one connection now, by name.
    ///
    /// Distinct from the idle sweep: that one is adit tidying up and the
    /// connection reopens silently on next use, while this is someone
    /// saying "let go of that server" — the difference is visible in the
    /// tree and the caller is responsible for cancelling anything in
    /// flight first.
    pub async fn close(&mut self, name: &str) -> bool {
        match self.take(name) {
            Some(db) => {
                db.close().await;
                true
            }
            None => false,
        }
    }

    /// Take `name` out of the registry, for the caller to close. An open of
    /// it still in flight is cancelled with it: someone said let go.
    pub fn take(&mut self, name: &str) -> Option<Arc<Db>> {
        self.pending.remove(name);
        self.open.remove(name).map(|e| e.db)
    }

    /// Take every connection `profile` has, its own and each second
    /// database's, for the caller to close. Opens of them still in flight
    /// are cancelled too.
    pub fn take_profile(&mut self, profile: &str) -> Vec<Arc<Db>> {
        let ours = |name: &str| split_conn(name).0 == profile;
        self.pending.retain(|name, _| !ours(name));
        let names: Vec<String> = self.open.keys().filter(|n| ours(n)).cloned().collect();
        names
            .iter()
            .filter_map(|n| self.open.remove(n).map(|e| e.db))
            .collect()
    }

    /// Close idle read-only SQL and `ClickHouse` connections. Returns their names, for
    /// the status line: a connection that vanished silently and reopened
    /// silently is indistinguishable from one that was never closed, and the
    /// difference matters when a reopen is going to prompt for a password.
    pub async fn close_idle(&mut self, older_than: Duration) -> Vec<String> {
        let (names, closing) = self.take_idle(older_than);
        close_each(closing).await;
        names
    }

    pub fn take_idle(&mut self, older_than: Duration) -> (Vec<String>, Vec<Arc<Db>>) {
        let now = Instant::now();
        let stale: Vec<String> = self
            .open
            .iter()
            // shortcut: sqlx hides server transaction state; sweep writable sessions only when it exposes it.
            .filter(|(_, e)| {
                !e.db.keeps_session() && e.idle_since.is_some_and(|t| now - t >= older_than)
            })
            .map(|(n, _)| n.clone())
            .collect();
        let closing = stale
            .iter()
            .filter_map(|n| self.open.remove(n).map(|e| e.db))
            .collect();
        (stale, closing)
    }

    /// Close everything on exit, returning names that outlasted the grace period.
    pub async fn close_all(&mut self) -> Vec<String> {
        close_on_exit(self.take_all()).await
    }

    pub fn take_all(&mut self) -> Vec<(String, Arc<Db>)> {
        self.pending.clear();
        self.open.drain().map(|(name, e)| (name, e.db)).collect()
    }
}

/// Whether an open snapshotted as `configured` at `access` is still what
/// the registry would do for `name`.
fn still_holds(
    reg: &Registry,
    name: &str,
    configured: &Profile,
    access: Access,
    swap: bool,
) -> bool {
    let (profile, _) = split_conn(name);
    if reg.profiles.get(if swap { name } else { profile }) != Some(configured) {
        return false;
    }
    if swap {
        // a swap is a deliberate choice of level; only what refuses one
        // outright can overrule it
        access == Access::ReadOnly || !(reg.locked_read_only || reg.read_only_group(name).is_some())
    } else {
        reg.access_for(profile) == access
    }
}

/// Tell whoever waited on `ticket` that it failed, and why, and hand the
/// same error back: everyone gets one error, with one code.
fn failed(ticket: &Ticket, why: anyhow::Error) -> anyhow::Error {
    let why = OpenFailed(Arc::new(why));
    let _ = ticket.done.send(Some(Err(why.clone())));
    anyhow::Error::new(why)
}

async fn wait(name: &str, mut done: watch::Receiver<Outcome>) -> Result<Arc<Db>> {
    let Ok(outcome) = done.wait_for(Option::is_some).await else {
        anyhow::bail!("the open of {name} this was waiting on was abandoned; ⏎ to try again");
    };
    match &*outcome {
        Some(Ok(db)) => Ok(db.clone()),
        Some(Err(failed)) => Err(anyhow::Error::new(failed.clone())),
        None => anyhow::bail!("the open of {name} ended without an answer"),
    }
}

async fn close_each(dbs: Vec<Arc<Db>>) {
    for db in dbs {
        db.close().await;
    }
}

async fn close_on_exit(dbs: Vec<(String, Arc<Db>)>) -> Vec<String> {
    let until = tokio::time::Instant::now() + crate::db::SHUTDOWN_GRACE;
    let closing = dbs.into_iter().map(|(name, db)| async move {
        tokio::time::timeout_at(until, db.close())
            .await
            .err()
            .map(|_| name)
    });
    futures::future::join_all(closing)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// [`Registry::acquire`] over the shared lock, held only to take a ticket
/// and to commit it: the helper and the connect run with it released.
pub async fn acquire(reg: &Mutex<Registry>, name: &str) -> Result<Arc<Db>> {
    let prepared = reg.lock().await.prepare(name, true)?;
    match prepared {
        Prepared::Ready(db) => Ok(db),
        // A swap that fails leaves the connection it started on, so its
        // failure is not this request's: ask again, and that is what comes
        // back. A first open that fails is final; asking again would run
        // the helper a second time.
        Prepared::Wait(done, true) => match wait(name, done).await {
            Ok(db) => Ok(db),
            Err(e) => match reg.lock().await.prepare(name, true)? {
                Prepared::Ready(db) => Ok(db),
                _ => Err(e),
            },
        },
        Prepared::Wait(done, false) => wait(name, done).await,
        Prepared::Open(ticket) => finish(reg, *ticket).await,
    }
}

/// [`Registry::reopen_with`] over the shared lock.
pub async fn reopen(reg: &Mutex<Registry>, name: &str, access: Access) -> Result<Arc<Db>> {
    let ticket = reg.lock().await.prepare_swap(name, access)?;
    finish(reg, ticket).await
}

async fn finish(reg: &Mutex<Registry>, ticket: Ticket) -> Result<Arc<Db>> {
    let opened = open(&ticket.name, &ticket.profile, ticket.access).await;
    let (db, closing) = reg.lock().await.commit(&ticket, opened);
    close_each(closing).await;
    db
}

/// [`Registry::close`] over the shared lock.
pub async fn close(reg: &Mutex<Registry>, name: &str) -> bool {
    let db = reg.lock().await.take(name);
    let closed = db.is_some();
    close_each(db.into_iter().collect()).await;
    closed
}

/// [`Registry::take_profile`] over the shared lock, closing what it took.
pub async fn close_profile(reg: &Mutex<Registry>, profile: &str) {
    let closing = reg.lock().await.take_profile(profile);
    close_each(closing).await;
}

/// [`Registry::close_idle`] over the shared lock.
pub async fn close_idle(reg: &Mutex<Registry>, older_than: Duration) -> Vec<String> {
    let (names, closing) = reg.lock().await.take_idle(older_than);
    close_each(closing).await;
    names
}

/// [`Registry::close_all`] over the shared lock.
pub async fn close_all(reg: &Mutex<Registry>) -> Vec<String> {
    let closing = reg.lock().await.take_all();
    close_on_exit(closing).await
}

/// [`Registry::adopt`] over the shared lock, with the rows the new config
/// gives, taken under the same lock so they match what was adopted.
pub async fn adopt(reg: &Mutex<Registry>, config: Config) -> (Vec<String>, Vec<ProfileRow>) {
    let (names, closing, rows) = {
        let mut guard = reg.lock().await;
        let (names, closing) = guard.adopt_detached(config);
        (names, closing, guard.rows())
    };
    close_each(closing).await;
    (names, rows)
}

/// Resolve the password and connect. The password command runs on a blocking
/// thread: it may be `gopass`, which means GPG, which means a pinentry prompt.
async fn open(name: &str, profile: &Profile, access: Access) -> Result<Db> {
    if profile.backend == Backend::Redis {
        anyhow::bail!("use adit redis for Redis profiles");
    }
    // one hop to the blocking pool for all of them: each may be a gopass
    // call, which means GPG, which means a pinentry prompt
    let p = profile.clone();
    let resolved = tokio::task::spawn_blocking(move || p.resolve())
        .await
        .context("a secret command panicked")?
        .with_context(|| format!("resolving profile {name:?}"))?;

    // the same three fields reach every backend, so `user`, `password_command`
    // and `database` mean the same thing whichever engine a profile names.
    // They used to reach ClickHouse only: Postgres and MySQL took the url
    // verbatim, which meant the password had to be written into it.
    let creds = Creds {
        user: resolved.user.expose(),
        password: resolved.password.expose(),
        database: &profile.database,
    };
    let url = resolved.url.expose();
    // what this connection must never print, whichever library writes the
    // error: the password, and whatever the url carries
    let mut secrets = crate::db::url_secrets(url);
    secrets.push(resolved.password.expose().to_string());
    crate::db::remember_secrets(&secrets);
    let opened = match profile.backend {
        Backend::ClickHouse => Db::clickhouse(url, creds, access).await,
        Backend::Postgres => Db::postgres(url, creds, access).await,
        Backend::MySql => Db::mysql(url, creds, access).await,
        // no creds: a file has no user and no password, and passing them
        // would imply a profile could set them usefully
        Backend::Sqlite => Db::sqlite(url, access).await,
        Backend::Redis => unreachable!("checked before resolving credentials"),
    };
    opened
        .map_err(|e| scrubbed(e, &secrets))
        .with_context(|| format!("opening profile {name:?}"))
}

/// The error unchanged when no secret is in it, and otherwise its own text
/// with every secret cut out — carrying the server's error, cut the same
/// way, so its SQLSTATE still reaches `ServerError`.
fn scrubbed(e: anyhow::Error, secrets: &[String]) -> anyhow::Error {
    let cut = crate::db::error::Scrubbed::new(&e, secrets);
    // the chain as `ServerError` words it, so flattening does not keep
    // sqlx's habit of repeating the cause after its own message
    if cut.text() == crate::db::error::chain(&e) {
        e
    } else {
        anyhow::Error::new(cut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closing_all_is_bounded_while_connections_are_checked_out() {
        for shared in [true, false] {
            let busy = Arc::new(
                Db::sqlite("sqlite::memory:", Access::ReadWrite)
                    .await
                    .unwrap(),
            );
            let other = Arc::new(
                Db::sqlite("sqlite::memory:", Access::ReadWrite)
                    .await
                    .unwrap(),
            );
            let healthy = Arc::new(
                Db::sqlite("sqlite::memory:", Access::ReadWrite)
                    .await
                    .unwrap(),
            );
            let held = (
                busy.session().await.unwrap(),
                other.session().await.unwrap(),
            );
            let mut reg = Registry::new(Config::default());
            reg.insert("busy", busy.clone());
            reg.insert("busy/other", other.clone());
            reg.insert("healthy", healthy.clone());
            let bound = crate::db::SHUTDOWN_GRACE + Duration::from_millis(500);
            let finished = if shared {
                let reg = Mutex::new(reg);
                tokio::time::timeout(bound, close_all(&reg)).await
            } else {
                tokio::time::timeout(bound, reg.close_all()).await
            };
            drop(held);
            let mut unfinished = finished.expect("closing all exceeded the shutdown grace");
            unfinished.sort();
            assert_eq!(unfinished, ["busy", "busy/other"]);
            assert!(
                healthy.query("SELECT 1").await.is_err(),
                "healthy pool left open"
            );
        }
    }

    /// The backstop, apart from `redact_url`: a library quoting a secret
    /// in its own words still does not get it out, and an error with no
    /// secret in it keeps its type so the server's code survives.
    #[test]
    fn a_connect_error_is_scrubbed_only_when_it_holds_a_secret() {
        let secrets = vec!["S3cretFromALibrary".to_string()];
        let leaky = anyhow::anyhow!("tls: bad key S3cretFromALibrary").context("connecting");
        let out = format!("{:#}", scrubbed(leaky, &secrets));
        assert!(!out.contains("S3cret"), "{out}");
        assert!(out.contains("tls: bad key"), "{out}");

        let clean = anyhow::Error::new(std::io::Error::other("refused"));
        let kept = scrubbed(clean, &secrets);
        assert!(
            kept.downcast_ref::<std::io::Error>().is_some(),
            "a clean error lost its type"
        );
    }

    /// sqlx's io error prints its cause and then has it as its source, so
    /// `{:#}` said `Connection refused` twice once a scrub flattened it.
    #[test]
    fn a_scrubbed_error_names_its_cause_once() {
        let secrets = vec!["S3cret".to_string()];
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused");
        let e = anyhow::Error::new(sqlx::Error::Io(io)).context("connecting to S3cret@host");
        let out = format!("{:#}", scrubbed(e, &secrets));
        assert_eq!(out.matches("Connection refused").count(), 1, "{out}");
        assert!(!out.contains("S3cret"), "{out}");
    }

    /// A server's refusal, as sqlx hands it over: a code, and a message
    /// that names the user.
    #[derive(Debug)]
    struct Refused(&'static str);

    impl std::fmt::Display for Refused {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Refused {}

    impl sqlx::error::DatabaseError for Refused {
        fn message(&self) -> &str {
            self.0
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some("28P01".into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    /// A user spelled like the password: the message has to be cut, and
    /// the code is still the server's, so a caller can tell a rejected
    /// credential from a route that is down.
    #[test]
    fn a_scrubbed_error_keeps_the_servers_code() {
        let secrets = vec!["sameAsUser".to_string()];
        let e = anyhow::Error::new(sqlx::Error::Database(Box::new(Refused(
            "password authentication failed for user \"sameAsUser\"",
        ))))
        .context("connecting to postgres://…@h/x");
        let e = scrubbed(e, &secrets).context("opening profile \"p\"");
        let server = crate::db::ServerError::from_error(&e);
        assert_eq!(server.code.as_deref(), Some("28P01"), "{server:?}");
        assert_eq!(
            server.message,
            "password authentication failed for user \"…\""
        );
        for shown in [
            format!("{e:#}"),
            format!("{e:?}"),
            crate::db::error::chain(&e),
            server.to_string(),
        ] {
            assert!(!shown.contains("sameAsUser"), "{shown}");
        }
    }

    /// prod is read-only and production; dev only groups; one profile in
    /// prod asks to be writable and is not let.
    fn grouped() -> Registry {
        let cfg: Config = toml::from_str(
            r#"
            default_access = "read-write"
            [tree]
            group_order = ["prod", "dev"]
            [groups.prod]
            read_only = true
            production = true
            [profiles.orders-live]
            backend = "postgres"
            group = "prod"
            read_only = false
            [profiles.orders-dev]
            backend = "postgres"
            group = "dev"
            [profiles.scratch]
            backend = "postgres"
            "#,
        )
        .expect("parse");
        Registry::new(cfg)
    }

    /// A read-only group is the stronger statement: not the profile's own
    /// `read_only = false`, not a session `␣r`, not anything else loosens it.
    #[test]
    fn access_policy_matches_the_decision_table() {
        use Access::{ReadOnly as Ro, ReadWrite as Rw};

        // Columns are inherited, session read-only, session read-write.
        // Production preserves configured read-only against a session write.
        // Either lock replaces the entire row with read-only.
        let rows = [
            (DefaultAccess::ReadOnly, None, [Ro, Ro, Rw], [Ro, Ro, Ro]),
            (
                DefaultAccess::ReadOnly,
                Some(true),
                [Ro, Ro, Rw],
                [Ro, Ro, Ro],
            ),
            (
                DefaultAccess::ReadOnly,
                Some(false),
                [Rw, Ro, Rw],
                [Rw, Ro, Rw],
            ),
            (DefaultAccess::ReadWrite, None, [Rw, Ro, Rw], [Rw, Ro, Rw]),
            (
                DefaultAccess::ReadWrite,
                Some(true),
                [Ro, Ro, Rw],
                [Ro, Ro, Ro],
            ),
            (
                DefaultAccess::ReadWrite,
                Some(false),
                [Rw, Ro, Rw],
                [Rw, Ro, Rw],
            ),
        ];
        for (default_access, read_only, normal, production) in rows {
            for flags in 0..8 {
                let [marked, group_lock, run_lock] = [1, 2, 4].map(|bit| flags & bit != 0);
                let mut cfg = Config {
                    default_access,
                    ..Config::default()
                };
                cfg.groups.insert(
                    "fixture".into(),
                    Group {
                        production: Some(marked),
                        read_only: Some(group_lock),
                    },
                );
                cfg.profiles.insert(
                    "shop".into(),
                    Profile {
                        backend: Backend::Postgres,
                        group: Some("fixture".into()),
                        read_only,
                        ..Profile::default()
                    },
                );
                let mut reg = Registry::new(cfg);
                if run_lock {
                    reg = reg.read_only();
                }
                let expected = match (group_lock || run_lock, marked) {
                    (true, _) => [Ro; 3],
                    (false, true) => production,
                    (false, false) => normal,
                };
                for (session, expected) in [None, Some(Ro), Some(Rw)].into_iter().zip(expected) {
                    reg.session_access = session;
                    let case = (
                        default_access,
                        read_only,
                        marked,
                        group_lock,
                        run_lock,
                        session,
                    );
                    assert_eq!(reg.access_for("shop"), expected, "{case:?}");
                    let Ok(Prepared::Open(ticket)) = reg.prepare("shop/other", true) else {
                        panic!("expected an open ticket for {case:?}");
                    };
                    assert_eq!(ticket.access, expected, "database override {case:?}");
                    reg.pending.remove("shop/other");
                    assert_eq!(
                        reg.prepare_swap("shop", Rw).is_ok(),
                        !(group_lock || run_lock),
                        "explicit swap {case:?}"
                    );
                    reg.pending.remove("shop");
                }
            }
        }
    }

    #[test]
    fn a_read_only_group_cannot_be_loosened() {
        let mut r = grouped();
        assert_eq!(r.access_for("orders-live"), Access::ReadOnly);
        r.session_access = Some(Access::ReadWrite);
        assert_eq!(r.access_for("orders-live"), Access::ReadOnly);
        assert_eq!(
            r.access_for("orders-live/other_db"),
            Access::ReadOnly,
            "a second database too"
        );
        assert_eq!(r.read_only_group("orders-live").as_deref(), Some("prod"));
        // the control: a group with no settings promises nothing
        assert_eq!(r.access_for("orders-dev"), Access::ReadWrite);
        assert_eq!(r.read_only_group("orders-dev"), None);
    }

    #[test]
    fn a_production_group_marks_its_members() {
        let r = grouped();
        assert!(r.is_production("orders-live"));
        assert!(!r.is_production("orders-dev"));
    }

    #[test]
    fn rows_carry_their_group_and_its_place_in_the_order() {
        let rows = grouped().rows();
        let g = |n: &str| {
            rows.iter()
                .find(|r| r.name == n)
                .and_then(|r| r.group.clone())
        };
        let live = g("orders-live").expect("in prod");
        assert_eq!(
            (
                live.name.as_str(),
                live.rank,
                live.read_only,
                live.production
            ),
            ("prod", 0, true, true)
        );
        assert_eq!(g("orders-dev").map(|g| g.rank), Some(1));
        assert_eq!(g("scratch"), None);
    }

    /// `--read-only` is a floor, not a preference: nothing in the session
    /// may lift it. The three things that otherwise decide access are a
    /// profile saying `read_only = false`, `default_access = "read-write"`,
    /// and an explicit session choice — so all three are tried against it.
    #[test]
    fn the_read_only_flag_beats_everything_that_would_loosen_it() {
        let mut cfg = Config {
            default_access: DefaultAccess::ReadWrite,
            ..Config::default()
        };
        cfg.profiles
            .insert("writable".into(), profile("http://h", None));
        // the profile itself asks for writes
        cfg.profiles.get_mut("writable").unwrap().read_only = Some(false);

        // the control: without the flag, this opens writable
        let loose = Registry::new(cfg.clone());
        assert_eq!(loose.access_for("writable"), Access::ReadWrite);

        let mut locked = Registry::new(cfg).read_only();
        assert_eq!(locked.access_for("writable"), Access::ReadOnly);

        // and an explicit session choice cannot lift it either
        locked.session_access = Some(Access::ReadWrite);
        assert_eq!(
            locked.access_for("writable"),
            Access::ReadOnly,
            "a session choice lifted the floor"
        );
        assert!(locked.is_locked_read_only());
    }

    /// Defence in depth: the UI refuses first, but the one path that
    /// actually opens a writable connection refuses too, so a caller that
    /// skipped the check cannot get one.
    /// A scoped run cannot reach outside: not by name, not by reloading a
    /// config that still has the profile, and the profile's password
    /// command never runs. The marker is the proof — it is counted, not
    /// timed.
    #[tokio::test]
    async fn a_scope_cannot_be_reached_past() {
        let marker = std::env::temp_dir().join(format!("adit-scope-marker-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let full: Config = toml::from_str(&format!(
            r#"
            [profiles.live]
            backend = "postgres"
            group = "prod"
            url = "postgres://127.0.0.1:1/x"
            password_command = "touch {}"
            [profiles.dev-a]
            backend = "postgres"
            group = "dev"
            "#,
            marker.display()
        ))
        .expect("parse");
        let mut reg = Registry::new(full.clone()).scope(vec!["dev".into()]);
        assert_eq!(reg.names(), ["dev-a"]);
        assert!(
            reg.acquire("live").await.is_err(),
            "an out-of-scope profile opened"
        );

        reg.adopt(full).await;
        assert_eq!(reg.names(), ["dev-a"], "a reload widened the scope");
        assert!(reg.acquire("live").await.is_err());
        assert!(!marker.exists(), "the out-of-scope password command ran");

        // the control: unscoped, opening it does run the command, so the
        // assertion above can fail
        let mut open = Registry::new(toml::from_str(&format!(
            "[profiles.live]\nbackend = \"postgres\"\nurl = \"postgres://127.0.0.1:1/x\"\npassword_command = \"touch {}\"\n",
            marker.display()
        ))
        .expect("parse"));
        let _ = open.acquire("live").await;
        assert!(marker.exists(), "the control never ran the command");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn reopening_writable_is_refused_in_a_read_only_group() {
        let mut reg = grouped();
        let why = reg
            .reopen_with("orders-live", Access::ReadWrite)
            .await
            .err()
            .expect("it should refuse")
            .to_string();
        assert!(why.contains("read-only group prod"), "{why}");
        assert_eq!(
            reg.session_access, None,
            "a refused swap still changed the session"
        );
    }

    /// Making a group read-only and reloading must not leave a writable
    /// connection open under it: the member is reopened, read-only.
    #[tokio::test]
    async fn tightening_a_group_reopens_its_members() {
        let mut reg = grouped();
        reg.insert("orders-dev", std::sync::Arc::new(fake_db()));
        assert_eq!(reg.access_for("orders-dev"), Access::ReadWrite);

        let tighter: Config = toml::from_str(
            r#"
            default_access = "read-write"
            [groups.dev]
            read_only = true
            [profiles.orders-dev]
            backend = "postgres"
            group = "dev"
            "#,
        )
        .expect("parse");
        let stale = reg.adopt(tighter).await;
        assert!(stale.contains(&"orders-dev".to_string()), "{stale:?}");
        assert_eq!(reg.access_for("orders-dev"), Access::ReadOnly);
    }

    /// "May only tighten" has a second half: a group saying `false` loosens
    /// nothing a member or its name already decided.
    #[test]
    fn a_group_saying_false_loosens_nothing() {
        let cfg: Config = toml::from_str(
            r#"
            default_access = "read-only"
            [groups.easy]
            read_only = false
            production = false
            [profiles.careful]
            backend = "postgres"
            group = "easy"
            read_only = true
            [profiles.billing-prod]
            backend = "postgres"
            group = "easy"
            "#,
        )
        .expect("parse");
        let reg = Registry::new(cfg);
        assert_eq!(reg.access_for("careful"), Access::ReadOnly);
        assert_eq!(
            reg.access_for("billing-prod"),
            Access::ReadOnly,
            "default_access lost"
        );
        assert!(
            reg.is_production("billing-prod"),
            "the name heuristic was overridden"
        );
    }

    #[tokio::test]
    async fn reopening_writable_is_refused_under_the_flag() {
        let mut cfg = Config::default();
        cfg.profiles.insert("p".into(), profile("http://h", None));
        let mut reg = Registry::new(cfg).read_only();

        let why = reg
            .reopen_with("p", Access::ReadWrite)
            .await
            .err()
            .expect("it should refuse")
            .to_string();
        assert!(why.contains("--read-only"), "{why}");
    }

    /// A read-write `ClickHouse` client does no IO to build, so none of
    /// the reload tests touch the network.
    fn fake_db() -> Db {
        Db::clickhouse_offline()
    }

    /// Editing a host and reloading used to leave you talking to the old
    /// one while the tree said "connected".
    #[tokio::test]
    async fn reloading_closes_the_connections_whose_profile_changed() {
        let mut cfg = Config::default();
        cfg.profiles.insert("a".into(), profile("http://one", None));
        cfg.profiles.insert("b".into(), profile("http://two", None));
        let mut reg = Registry::new(cfg.clone());

        // pretend both are open, and a secondary database of `a` too
        let db = std::sync::Arc::new(fake_db());
        for name in ["a", "b", "a/other"] {
            reg.insert(name, db.clone());
        }
        assert!(reg.is_open("a") && reg.is_open("b") && reg.is_open("a/other"));

        // change only `a`
        let mut next = cfg.clone();
        next.profiles
            .insert("a".into(), profile("http://moved", None));
        let mut closed = reg.adopt(next).await;
        closed.sort();

        assert_eq!(closed, ["a", "a/other"], "closed the wrong set");
        assert!(!reg.is_open("a"), "the edited profile stayed open");
        assert!(
            !reg.is_open("a/other"),
            "a secondary database of the edited profile stayed open"
        );
        assert!(reg.is_open("b"), "an untouched profile was closed anyway");
    }

    /// A reload that changed nothing must not disturb anything: closing
    /// every connection because the file was saved would throw away work
    /// nobody asked to lose.
    #[tokio::test]
    async fn reloading_an_unchanged_config_closes_nothing() {
        let mut cfg = Config::default();
        cfg.profiles.insert("a".into(), profile("http://one", None));
        let mut reg = Registry::new(cfg.clone());
        reg.insert("a", std::sync::Arc::new(fake_db()));

        assert_eq!(reg.adopt(cfg).await, Vec::<String>::new());
        assert!(reg.is_open("a"));
    }

    /// A profile deleted from the config takes its connection too.
    #[tokio::test]
    async fn a_removed_profile_loses_its_connection() {
        let mut cfg = Config::default();
        cfg.profiles
            .insert("gone".into(), profile("http://one", None));
        let mut reg = Registry::new(cfg);
        reg.insert("gone", std::sync::Arc::new(fake_db()));

        assert_eq!(reg.adopt(Config::default()).await, ["gone"]);
        assert!(!reg.is_open("gone"));
    }

    fn profile(url: &str, production: Option<bool>) -> Profile {
        Profile {
            backend: Backend::ClickHouse,
            url: url.into(),
            user: String::new(),
            database: String::new(),
            password_command: None,
            read_only: None,
            production,
            ..Profile::default()
        }
    }

    #[test]
    fn generations_never_repeat() {
        let a = Generation::FIRST.next();
        let b = a.next();
        assert!(b > a);
        assert!(a > Generation::FIRST);
    }

    #[test]
    fn production_is_inferred_from_the_name_or_the_url() {
        assert!(profile("http://h", None).is_production("ch-prod"));
        assert!(profile("http://mysql-prod.internal", None).is_production("main"));
        assert!(!profile("http://h", None).is_production("ch-dev"));
        // an explicit setting wins either way
        assert!(profile("http://h", Some(true)).is_production("ch-dev"));
        assert!(!profile("http://prod-h", Some(false)).is_production("prod"));
    }

    #[test]
    fn an_unknown_profile_is_an_error_not_a_panic() {
        let mut r = Registry::new(Config::default());
        let r = futures::executor::block_on(r.acquire("nope"));
        let err = r.err().expect("an unknown profile cannot be acquired");
        assert!(format!("{err:#}").contains("unknown profile"));
    }
}

#[cfg(test)]
mod access_tests {
    use super::*;

    fn config(default_access: DefaultAccess, entries: &[(&str, Option<bool>, bool)]) -> Config {
        let mut cfg = Config {
            default_access,
            ..Config::default()
        };
        for (name, read_only, production) in entries {
            let mut p = profile("http://h", Some(*production));
            p.read_only = *read_only;
            cfg.profiles.insert((*name).to_string(), p);
        }
        cfg
    }

    fn profile(url: &str, production: Option<bool>) -> Profile {
        Profile {
            backend: Backend::ClickHouse,
            url: url.into(),
            user: String::new(),
            database: String::new(),
            password_command: None,
            read_only: None,
            production,
            ..Profile::default()
        }
    }

    /// The wrong default here is a write to the wrong database.
    #[test]
    fn a_profile_that_says_nothing_is_read_only() {
        let r = Registry::new(config(DefaultAccess::default(), &[("x", None, false)]));
        assert_eq!(r.access_for("x"), Access::ReadOnly);
    }

    #[test]
    fn a_profile_overrides_the_default_either_way() {
        let r = Registry::new(config(
            DefaultAccess::ReadOnly,
            &[("rw", Some(false), false), ("ro", Some(true), false)],
        ));
        assert_eq!(r.access_for("rw"), Access::ReadWrite);
        assert_eq!(r.access_for("ro"), Access::ReadOnly);

        let r = Registry::new(config(DefaultAccess::ReadWrite, &[("x", None, false)]));
        assert_eq!(r.access_for("x"), Access::ReadWrite);
    }

    /// The reported bug: choosing read-only and then opening another
    /// database handed back a writable connection.
    #[test]
    fn a_session_choice_holds_across_profiles() {
        let mut r = Registry::new(config(
            DefaultAccess::ReadWrite,
            &[("a", None, false), ("b", Some(false), false)],
        ));
        assert_eq!(r.access_for("b"), Access::ReadWrite);

        r.session_access = Some(Access::ReadOnly);
        assert_eq!(r.access_for("a"), Access::ReadOnly);
        assert_eq!(
            r.access_for("b"),
            Access::ReadOnly,
            "an explicit read-only session was undone by the next profile"
        );
    }

    /// Tightening propagates freely; loosening stops at a production profile
    /// that asked to be read-only. Making that writable stays a deliberate
    /// `␣r` on the connection, with its confirmation.
    #[test]
    fn a_session_choice_cannot_quietly_open_production_writable() {
        let mut r = Registry::new(config(
            DefaultAccess::ReadOnly,
            &[("prod", Some(true), true), ("dev", None, false)],
        ));
        r.session_access = Some(Access::ReadWrite);
        assert_eq!(r.access_for("prod"), Access::ReadOnly);
        // a non-production profile follows the session choice as asked
        assert_eq!(r.access_for("dev"), Access::ReadWrite);
    }

    /// The same guard, after the profile is renamed in the form. Nothing
    /// in the name or url says prod, so the mark is the file's or nothing.
    /// A rename used to drop it, and a writable session choice then opened
    /// the renamed profile writable with no question asked.
    #[test]
    fn a_renamed_production_profile_is_still_guarded() {
        let dir = std::env::temp_dir().join(format!("adit-conn-rename-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[profiles.wh]\nbackend = \"postgres\"\nurl = \"postgres://wh.example:5432/app\"\n\
             production = true\nread_only = true\n",
        )
        .expect("write");
        let mut d = crate::config_edit::draft_from(&path, "wh").expect("opens in the form");
        d.name = "analytics".into();
        let renamed = crate::config_edit::upsert(&path, &d, Some("wh"));
        let loaded = Config::load(&path);
        std::fs::remove_dir_all(&dir).ok();
        renamed.expect("renamed");

        let mut r = Registry::new(loaded.expect("loads"));
        assert!(r.is_production("analytics"), "the mark went");
        r.session_access = Some(Access::ReadWrite);
        assert_eq!(r.access_for("analytics"), Access::ReadOnly);
    }

    /// One empty SQLite file per test, and a config of profiles on it
    /// whose access is set by `default_access` and each profile's own
    /// `read_only`.
    fn on_a_file(tag: &str, default: &str, profiles: &[(&str, Option<bool>)]) -> (Config, String) {
        use std::fmt::Write as _;
        let dir = std::env::temp_dir().join(format!("adit-adopt-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("probe.db");
        std::fs::write(&file, b"").expect("an empty file is an empty database");
        let mut toml = format!("default_access = \"{default}\"\n");
        for (name, read_only) in profiles {
            let _ = write!(
                toml,
                "[profiles.{name}]\nbackend = \"sqlite\"\nurl = \"{}\"\n",
                file.display()
            );
            if let Some(v) = read_only {
                let _ = writeln!(toml, "read_only = {v}");
            }
        }
        (
            toml::from_str(&toml).expect("parse"),
            dir.display().to_string(),
        )
    }

    /// Tightening `default_access` and reloading must not leave a writable
    /// connection open for a profile that took its access from it. Only
    /// profile and group settings were compared, so the old pool was handed
    /// back, writable, while `access_for` already said read-only.
    #[tokio::test]
    async fn tightening_the_default_reopens_what_inherited_it() {
        let (loose, dir) = on_a_file("default", "read-write", &[("p", None)]);
        let (tight, _) = on_a_file("default", "read-only", &[("p", None)]);
        let mut reg = Registry::new(loose);
        let before = reg.acquire("p").await.expect("opens");
        assert_eq!(before.access(), Access::ReadWrite);
        // a second database of the same profile follows the same policy
        reg.insert("p/other", std::sync::Arc::new(Db::clickhouse_offline()));

        let stale = reg.adopt(tight).await;
        let after = reg.acquire("p").await.map(|db| db.access());
        std::fs::remove_dir_all(&dir).ok();
        assert!(stale.contains(&"p".to_string()), "{stale:?}");
        assert!(stale.contains(&"p/other".to_string()), "{stale:?}");
        assert_eq!(after.expect("reopens"), Access::ReadOnly);
    }

    /// The controls: a change to the default that leaves a connection's
    /// access where it was closes nothing. Each case decides alone — a
    /// session choice would otherwise decide for the profile's own
    /// `read_only` too, and the first would prove nothing.
    #[tokio::test]
    async fn a_default_that_changes_nothing_closes_nothing() {
        // its own `read_only`, and no session choice
        let (loose, dir) = on_a_file("own", "read-write", &[("own", Some(false))]);
        let (tight, _) = on_a_file("own", "read-only", &[("own", Some(false))]);
        let mut reg = Registry::new(loose);
        let own = reg.acquire("own").await.expect("opens");
        let stale = reg.adopt(tight).await;
        let own_after = reg.acquire("own").await.expect("still open");
        std::fs::remove_dir_all(&dir).ok();
        assert!(stale.is_empty(), "own read_only: {stale:?}");
        assert!(
            std::sync::Arc::ptr_eq(&own, &own_after),
            "own read_only: reopened"
        );

        // a session choice, on a profile that would inherit the default
        let (loose, dir) = on_a_file("chosen", "read-write", &[("p", None)]);
        let (tight, _) = on_a_file("chosen", "read-only", &[("p", None)]);
        let mut reg = Registry::new(loose);
        reg.session_access = Some(Access::ReadWrite);
        let chosen = reg.acquire("p").await.expect("opens");
        let stale = reg.adopt(tight).await;
        let chosen_after = reg.acquire("p").await.expect("still open");
        std::fs::remove_dir_all(&dir).ok();
        assert!(stale.is_empty(), "session choice: {stale:?}");
        assert!(
            std::sync::Arc::ptr_eq(&chosen, &chosen_after),
            "session choice: reopened"
        );
    }

    /// The other direction, pinned because it is deliberate: loosening
    /// the default closes the read-only connection that inherited it, and
    /// the next open is writable. A production profile that inherits the
    /// default goes the same way — the production guard holds only where
    /// read-only was configured — so a production profile that must stay
    /// read-only says `read_only = true` itself.
    #[tokio::test]
    async fn loosening_the_default_reopens_what_inherited_it() {
        let (tight, dir) = on_a_file("loosen", "read-only", &[("p", None)]);
        let (loose, _) = on_a_file("loosen", "read-write", &[("p", None)]);
        let mut reg = Registry::new(tight);
        assert_eq!(
            reg.acquire("p").await.expect("opens").access(),
            Access::ReadOnly
        );
        let stale = reg.adopt(loose).await;
        let after = reg.acquire("p").await.map(|db| db.access());
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(stale, ["p"]);
        assert_eq!(after.expect("reopens"), Access::ReadWrite);
    }

    /// A failed access swap leaves everything as it was: the old
    /// connection open, registered and answering, and no session choice
    /// recorded. The old pool was closed and the choice made before the
    /// new one was tried, so a failure left nothing open, a UI holding a
    /// closed pool, and the choice in force for profiles opened later.
    /// Hide the file only during the swap. Even a healthy old pool may
    /// open another SQLite handle for the follow-up query.
    #[tokio::test]
    async fn a_failed_access_swap_keeps_the_old_connection() {
        for (from, to) in [
            (Access::ReadOnly, Access::ReadWrite),
            (Access::ReadWrite, Access::ReadOnly),
        ] {
            let tag = format!("swap-{}", from.label());
            let (cfg, dir) = on_a_file(&tag, "read-only", &[("p", Some(from.is_read_only()))]);
            let mut reg = Registry::new(cfg);
            let old = reg.acquire("p").await.expect("opens");
            old.query("SELECT 1").await.expect("answers");
            let file = std::path::Path::new(&dir).join("probe.db");
            let moved = file.with_file_name("moved.db");
            std::fs::rename(&file, &moved).expect("move the file");

            let swapped = reg.reopen_with("p", to).await;
            std::fs::rename(&moved, &file).expect("restore the file");
            let answers = old.query("SELECT 1").await;
            let still = reg.acquire("p").await;
            let session = reg.session_access();
            std::fs::remove_dir_all(&dir).ok();

            assert!(
                swapped.is_err(),
                "{tag}: the file is gone, the open must fail"
            );
            assert!(
                answers.is_ok(),
                "{tag}: the old connection was closed: {answers:?}"
            );
            let still = still.expect("still registered");
            assert!(
                std::sync::Arc::ptr_eq(&old, &still),
                "{tag}: not the old pool"
            );
            assert_eq!(still.access(), from, "{tag}");
            assert_eq!(session, None, "{tag}: the failed choice was kept");
        }
    }

    /// The control: a swap that works replaces the pool, records the
    /// choice, and the old pool is the one let go.
    #[tokio::test]
    async fn a_successful_access_swap_replaces_the_connection() {
        let (cfg, dir) = on_a_file("swap-ok", "read-only", &[("p", None)]);
        let mut reg = Registry::new(cfg);
        let old = reg.acquire("p").await.expect("opens");
        let new = reg.reopen_with("p", Access::ReadWrite).await;
        let still = reg.acquire("p").await;
        let old_answers = old.query("SELECT 1").await;
        std::fs::remove_dir_all(&dir).ok();

        let new = new.expect("swapped");
        assert_eq!(new.access(), Access::ReadWrite);
        assert!(std::sync::Arc::ptr_eq(&new, &still.expect("registered")));
        assert_eq!(reg.session_access(), Some(Access::ReadWrite));
        assert!(old_answers.is_err(), "the old pool was left open");
    }
}

/// What happens while one open is slow: the helper runs outside the lock,
/// so everything else carries on, and what it opened is let in only if it
/// still applies when it finishes.
#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::path::PathBuf;

    /// Holds profile `a`'s helper while it is shut, and counts its runs.
    /// Released on drop: tokio waits for blocking work at shutdown, and a
    /// failed assert must not leave a helper waiting out its deadline.
    struct Gate {
        dir: PathBuf,
    }

    impl Gate {
        fn hold(&self) {
            std::fs::write(self.dir.join("hold"), b"").expect("hold");
        }
        fn release(&self) {
            let _ = std::fs::remove_file(self.dir.join("hold"));
        }
        fn runs(&self) -> usize {
            std::fs::read_to_string(self.dir.join("runs")).map_or(0, |s| s.lines().count())
        }
        /// Wait until the helper has started `n` times.
        async fn started(&self, n: usize) {
            let waited = tokio::time::timeout(Duration::from_secs(5), async {
                while self.runs() < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(waited.is_ok(), "the helper never started run {n}");
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            self.release();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// `a` opens through a held helper; `b` opens at once. Both are SQLite
    /// files of their own. `a_url` overrides where `a`'s helper points.
    fn gated(tag: &str, default: &str, a_url: Option<&str>) -> (Config, Gate) {
        let dir = std::env::temp_dir().join(format!("adit-lock-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        for f in ["a.db", "b.db"] {
            std::fs::write(dir.join(f), b"").expect("an empty file is an empty database");
        }
        let d = dir.display();
        let a_url = a_url.map_or_else(|| format!("{d}/a.db"), str::to_owned);
        let toml = format!(
            "default_access = \"{default}\"\n\
             [profiles.a]\nbackend = \"sqlite\"\n\
             url_command = 'echo run >> {d}/runs; while [ -e {d}/hold ]; do sleep 0.02; done; printf %s {a_url}'\n\
             [profiles.b]\nbackend = \"sqlite\"\nurl = \"{d}/b.db\"\n"
        );
        (toml::from_str(&toml).expect("parse"), Gate { dir })
    }

    /// The bound every "carries on" below is held to: generous, because
    /// it is not a latency claim, only proof nothing waited on the helper.
    const BOUND: Duration = Duration::from_secs(2);

    /// The acceptance case: with `a`'s helper held, an open `b` can be
    /// taken, closed and swept, and a reload goes through. All of that
    /// queued behind the open while the lock was held across it.
    #[tokio::test]
    async fn a_slow_open_holds_up_nothing_else() {
        let (cfg, gate) = gated("others", "read-only", None);
        let reg = Arc::new(Mutex::new(Registry::new(cfg.clone())));
        let b = acquire(&reg, "b").await.expect("b opens");
        gate.hold();
        let slow = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        gate.started(1).await;

        let others = tokio::time::timeout(BOUND, async {
            let again = acquire(&reg, "b").await.expect("b is still there");
            assert!(Arc::ptr_eq(&b, &again), "b was opened again");
            assert!(close(&reg, "b").await, "b was open");
            let _ = close_idle(&reg, Duration::ZERO).await;
            let _ = adopt(&reg, cfg).await;
        })
        .await;
        assert!(others.is_ok(), "something waited on a's helper");
        assert!(!slow.is_finished(), "a's helper was not actually held");

        gate.release();
        let a = slow.await.expect("joined");
        assert!(a.as_ref().err().is_none(), "{:?}", a.err());
        assert!(reg.lock().await.is_open("a"));
    }

    /// Two requests for one connection while it opens: one helper run,
    /// one pool, both answered with it.
    #[tokio::test]
    async fn two_requests_for_one_connection_open_it_once() {
        let (cfg, gate) = gated("twice", "read-only", None);
        let reg = Arc::new(Mutex::new(Registry::new(cfg)));
        gate.hold();
        let first = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        gate.started(1).await;
        let second = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        // long enough for a second helper to have started, were there one
        tokio::time::sleep(Duration::from_millis(200)).await;
        gate.release();
        let first = first.await.expect("joined").expect("opens");
        let second = second.await.expect("joined").expect("opens");
        assert!(Arc::ptr_eq(&first, &second), "two pools for one connection");
        assert_eq!(gate.runs(), 1, "the helper ran for each request");
    }

    /// Whoever waited on a failed open is told what the opener was: the
    /// same words and the same code, since the reply on screen may be the
    /// waiter's.
    #[tokio::test]
    async fn everyone_waiting_on_a_failed_open_hears_the_same() {
        let (cfg, gate) = gated("fails", "read-only", Some("/nonexistent/adit/x.db"));
        let reg = Arc::new(Mutex::new(Registry::new(cfg)));
        gate.hold();
        let first = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        gate.started(1).await;
        let second = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.release();
        let Err(first) = first.await.expect("joined") else {
            panic!("no such file, yet it opened");
        };
        let Err(second) = second.await.expect("joined") else {
            panic!("no such file, yet it opened");
        };
        assert_eq!(
            crate::db::error::whole(&first),
            crate::db::error::whole(&second)
        );
        assert_eq!(
            crate::db::ServerError::from_error(&first),
            crate::db::ServerError::from_error(&second)
        );
        assert_eq!(gate.runs(), 1);
    }

    /// A default tightened while `a` was opening writable: what it opened
    /// is not let in, and the next request opens it read-only.
    #[tokio::test]
    async fn a_writable_open_finished_after_tightening_is_not_let_in() {
        let (loose, gate) = gated("tighten", "read-write", None);
        let tight = {
            let mut c = loose.clone();
            c.default_access = DefaultAccess::ReadOnly;
            c
        };
        let reg = Arc::new(Mutex::new(Registry::new(loose)));
        gate.hold();
        let slow = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        gate.started(1).await;
        let _ = adopt(&reg, tight).await;
        gate.release();
        let Err(e) = slow.await.expect("joined") else {
            panic!("a stale open was handed out");
        };
        assert!(
            format!("{e:#}").contains("changed while it was opening"),
            "{e:#}"
        );
        assert!(!reg.lock().await.is_open("a"), "a stale open was let in");
        let again = acquire(&reg, "a").await.expect("opens");
        assert_eq!(again.access(), Access::ReadOnly);
    }

    /// `x` on a connection still opening lets go of it: the open finishes
    /// into nothing.
    #[tokio::test]
    async fn an_open_closed_while_opening_is_not_kept() {
        let (cfg, gate) = gated("closed", "read-only", None);
        let reg = Arc::new(Mutex::new(Registry::new(cfg)));
        gate.hold();
        let slow = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        gate.started(1).await;
        assert!(!close(&reg, "a").await, "nothing was open yet");
        gate.release();
        assert!(slow.await.expect("joined").is_err());
        assert!(!reg.lock().await.is_open("a"));
    }

    /// Commit checks the policy itself rather than trusting that whatever
    /// changed it also cancelled the ticket, and hands back what it will
    /// not keep, for the caller to close.
    #[tokio::test]
    async fn commit_rechecks_what_the_ticket_assumed() {
        let (cfg, _gate) = gated("recheck", "read-write", None);
        let mut reg = Registry::new(cfg);
        let Ok(Prepared::Open(ticket)) = reg.prepare("b", true) else {
            panic!("b is not open, so this is a ticket");
        };
        assert_eq!(ticket.access, Access::ReadWrite);
        // tightened behind the ticket's back: nothing cancels it
        reg.default_access = DefaultAccess::ReadOnly;
        let opened = Db::sqlite(&ticket.profile.url, ticket.access).await;
        let (db, closing) = reg.commit(&ticket, opened);
        assert!(
            db.is_err(),
            "a writable pool went in under a read-only policy"
        );
        assert_eq!(closing.len(), 1, "the unwanted pool was not handed back");
        assert!(!reg.is_open("b"));
    }

    #[tokio::test]
    async fn group_lock_rejects_a_pending_write_swap() {
        let (mut cfg, _gate) = gated("group-lock", "read-write", None);
        cfg.groups.insert(
            "fixture".into(),
            Group {
                read_only: Some(false),
                production: None,
            },
        );
        cfg.profiles.get_mut("b").unwrap().group = Some("fixture".into());
        let mut reg = Registry::new(cfg.clone());
        let ticket = reg.prepare_swap("b", Access::ReadWrite).unwrap();
        let group = cfg.groups.get_mut("fixture").unwrap();
        group.read_only = Some(true);
        reg.adopt(cfg).await;

        let opened = Db::sqlite(&ticket.profile.url, ticket.access)
            .await
            .unwrap();
        let (result, closing) = reg.commit(&ticket, Ok(opened));
        assert!(result.is_err());
        assert_eq!(closing.len(), 1);
        close_each(closing).await;
        assert!(reg.session_access().is_none());
        assert_eq!(reg.acquire("b").await.unwrap().access(), Access::ReadOnly);
    }

    /// A switch back to a connection whose access swap is under way gets
    /// the swap's pool, not the one the swap is about to close.
    #[tokio::test]
    async fn a_request_during_a_swap_waits_for_the_swap() {
        let (cfg, gate) = gated("swap", "read-only", None);
        let reg = Arc::new(Mutex::new(Registry::new(cfg)));
        let old = acquire(&reg, "a").await.expect("opens");
        gate.hold();
        let swap = tokio::spawn({
            let reg = reg.clone();
            async move { reopen(&reg, "a", Access::ReadWrite).await }
        });
        gate.started(2).await;
        let back = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let waited = !back.is_finished();
        gate.release();
        let new = swap.await.expect("joined").expect("swaps");
        let back = back.await.expect("joined").expect("answered");
        assert!(waited, "it was handed the old pool without waiting");
        assert!(Arc::ptr_eq(&new, &back), "not the swap's pool");
        assert!(back.query("SELECT 1").await.is_ok(), "handed a closed pool");
        assert!(
            old.query("SELECT 1").await.is_err(),
            "the old pool was left open"
        );
    }

    /// The twin, with a swap that fails: it leaves the connection it started
    /// on, so the request that waited for it gets that one, not its error.
    #[tokio::test]
    async fn a_request_during_a_failed_swap_gets_the_old_pool() {
        let (cfg, gate) = gated("swapfail", "read-only", None);
        let reg = Arc::new(Mutex::new(Registry::new(cfg)));
        let old = acquire(&reg, "a").await.expect("opens");
        gate.hold();
        let swap = tokio::spawn({
            let reg = reg.clone();
            async move { reopen(&reg, "a", Access::ReadWrite).await }
        });
        gate.started(2).await;
        let back = tokio::spawn({
            let reg = reg.clone();
            async move { acquire(&reg, "a").await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        // the swap's open will find no file
        std::fs::rename(gate.dir.join("a.db"), gate.dir.join("moved.db")).expect("move");
        gate.release();
        assert!(swap.await.expect("joined").is_err(), "the file is gone");
        let Ok(back) = back.await.expect("joined") else {
            panic!("it was handed the failed swap's error");
        };
        assert!(Arc::ptr_eq(&old, &back), "not the pool the swap left");
        assert!(back.query("SELECT 1").await.is_ok(), "handed a closed pool");
    }

    /// Switches finish out of order: a slow one overtaken by a later one
    /// must not mark the later one's connection idle, and its own is.
    #[test]
    fn an_overtaken_switch_does_not_decide_what_is_idle() {
        let mut reg = Registry::new(Config::default());
        reg.insert("a", Arc::new(Db::clickhouse_offline()));
        reg.insert("b", Arc::new(Db::clickhouse_offline()));
        reg.switched("b", 2);
        reg.switched("a", 1);
        let (idle, _) = reg.take_idle(Duration::ZERO);
        assert_eq!(idle, ["a"], "the active connection went on the idle clock");
    }
}

//! Open connections, one per profile, opened on first use.
//!
//! Reconnecting on every switch is the obvious design and the wrong one: over
//! a VPN it is slow, and with `password_command` it means a GPG prompt each
//! time. So connections are kept — but not forever, because a laptop that
//! sleeps with several pools open wakes with several dead ones.

use crate::config::{Backend, Config, DefaultAccess, Group, Profile, group_of};
use crate::db::{Access, Creds, Db};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a connection nobody is using may stay open.
pub const IDLE_TIMEOUT: Duration = Duration::from_mins(5);

/// How often to look for idle connections. Far coarser than the timeout, so
/// the sweep is cheap and its cost does not scale with how long adit runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(30);

/// Which connection a spawned reply belongs to.
///
/// Every catalog and query task carries the generation it started under. A
/// reply that arrives after the user has switched away is dropped instead of
/// populating the new profile's tree with the old profile's tables — the kind
/// of bug that shows PostgreSQL's schemas under `ClickHouse` and looks like a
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

/// What the picker needs to draw a profile. Snapshotted once at startup: the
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

pub struct Registry {
    profiles: BTreeMap<String, Profile>,
    groups: BTreeMap<String, Group>,
    group_order: Vec<String>,
    /// `adit -g`: the only groups this run may reach. Empty is no limit.
    scope: Vec<String>,
    open: HashMap<String, Entry>,
    /// what the config says when a profile does not
    default_access: DefaultAccess,
    /// what the user last chose with `^R`. Once set it holds for every
    /// connection opened afterwards: choosing read-only and then opening
    /// another database should not quietly hand back a writable one.
    session_access: Option<Access>,
    /// `--read-only` was given. A floor nothing in the session can lift:
    /// not the profile, not `default_access`, not `␣r`.
    locked_read_only: bool,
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

    /// For the single-profile dev fallback, where there is no config at all.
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
        // picker, or the dev fallback would show an empty list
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
    /// can do loosens it: not `^R`, not `--allow-writes`.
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
    /// still takes a deliberate `^R` on the connection itself.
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
    pub async fn adopt(&mut self, mut config: Config) -> Vec<String> {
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
        for name in &stale {
            self.close(name).await;
        }
        stale
    }

    pub fn rows(&self) -> Vec<ProfileRow> {
        self.names()
            .into_iter()
            .map(|name| ProfileRow {
                production: self.is_production(&name),
                target: self
                    .profiles
                    .get(&name)
                    .map(Profile::fingerprint)
                    .unwrap_or_default(),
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
    pub async fn acquire(&mut self, name: &str) -> Result<Arc<Db>> {
        if let Some(entry) = self.open.get_mut(name) {
            entry.idle_since = None;
            return Ok(entry.db.clone());
        }
        let (profile_name, database) = split_conn(name);
        let mut profile = self
            .profiles
            .get(profile_name)
            .with_context(|| format!("unknown profile {profile_name:?}"))?
            .clone();
        // the one difference between a profile's connection and one of
        // its other databases, so everything else — the password
        // command, the access level, the verification — is identical
        if let Some(d) = database {
            profile.database = d.to_owned();
        }
        let access = self.access_for(profile_name);
        let db = Arc::new(open(name, &profile, access).await?);
        self.open.insert(
            name.to_owned(),
            Entry {
                db: db.clone(),
                idle_since: None,
            },
        );
        Ok(db)
    }

    /// Reopen a profile at a different access level.
    ///
    /// Access is fixed when a connection is built, so this is a swap rather
    /// than a flag: the old connection is closed and a new one opened, which
    /// means the read-only guard is established and confirmed by the same
    /// constructor as always. Switching to read-only really is read-only.
    pub async fn reopen_with(&mut self, name: &str, access: Access) -> Result<Arc<Db>> {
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
        // Opened before anything changes, so a failure leaves everything as
        // it was: the old connection open and registered, and no choice
        // recorded. Closing first left nothing open, and the UI holding a
        // pool that no longer answered, behind a badge saying "still".
        let db = Arc::new(open(name, &profile, access).await?);
        // an explicit choice, so it holds for everything opened afterwards
        self.session_access = Some(access);
        let old = self.open.insert(
            name.to_owned(),
            Entry {
                db: db.clone(),
                idle_since: None,
            },
        );
        // the level being left gives its sockets back now rather than
        // lingering until the idle sweep
        if let Some(entry) = old {
            entry.db.close().await;
        }
        Ok(db)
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
        match self.open.remove(name) {
            Some(entry) => {
                entry.db.close().await;
                true
            }
            None => false,
        }
    }

    /// Close whatever has been idle too long. Returns the names closed, for
    /// the status line: a connection that vanished silently and reopened
    /// silently is indistinguishable from one that was never closed, and the
    /// difference matters when a reopen is going to prompt for a password.
    pub async fn close_idle(&mut self, older_than: Duration) -> Vec<String> {
        let now = Instant::now();
        let stale: Vec<String> = self
            .open
            .iter()
            .filter(|(_, e)| e.idle_since.is_some_and(|t| now - t >= older_than))
            .map(|(n, _)| n.clone())
            .collect();
        for name in &stale {
            if let Some(entry) = self.open.remove(name) {
                entry.db.close().await;
            }
        }
        stale
    }

    /// Close everything, on the way out.
    pub async fn close_all(&mut self) {
        for (_, entry) in self.open.drain() {
            entry.db.close().await;
        }
    }
}

/// Resolve the password and connect. The password command runs on a blocking
/// thread: it may be `gopass`, which means GPG, which means a pinentry prompt.
async fn open(name: &str, profile: &Profile, access: Access) -> Result<Db> {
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
    /// `read_only = false`, not a session `^R`, not anything else loosens it.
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
    /// ^R on the connection, with its confirmation.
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
    /// The file is moved away so the new open fails while the old pool,
    /// whose connection already holds it, would still answer.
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
            std::fs::rename(
                std::path::Path::new(&dir).join("probe.db"),
                std::path::Path::new(&dir).join("moved.db"),
            )
            .expect("move the file");

            let swapped = reg.reopen_with("p", to).await;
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

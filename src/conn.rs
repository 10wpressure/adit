//! Open connections, one per profile, opened on first use.
//!
//! Reconnecting on every switch is the obvious design and the wrong one: over
//! a VPN it is slow, and with `password_command` it means a GPG prompt each
//! time. So connections are kept — but not forever, because a laptop that
//! sleeps with several pools open wakes with several dead ones.

use crate::config::{Backend, Config, Profile};
use crate::db::{Access, Db};
use anyhow::{Context, Result};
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
}

struct Entry {
    db: Arc<Db>,
    idle_since: Option<Instant>,
}

pub struct Registry {
    profiles: BTreeMap<String, Profile>,
    open: HashMap<String, Entry>,
}

impl Registry {
    pub fn new(config: Config) -> Self {
        Self {
            profiles: config.profiles,
            open: HashMap::new(),
        }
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
            open,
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
    }

    pub fn rows(&self) -> Vec<ProfileRow> {
        self.names()
            .into_iter()
            .map(|name| ProfileRow {
                production: self.is_production(&name),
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
        let profile = self
            .profiles
            .get(name)
            .with_context(|| format!("unknown profile {name:?}"))?
            .clone();
        let db = Arc::new(open(name, &profile).await?);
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
        let mut profile = self
            .profiles
            .get(name)
            .cloned()
            .with_context(|| format!("profile {name:?} is not in the config"))?;
        profile.read_only = access.is_read_only();

        // closed first, so the level being left gives its sockets back now
        // rather than lingering until the idle sweep
        if let Some(entry) = self.open.remove(name) {
            entry.db.close().await;
        }
        let db = Arc::new(open(name, &profile).await?);
        self.open.insert(
            name.to_owned(),
            Entry {
                db: db.clone(),
                idle_since: None,
            },
        );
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
async fn open(name: &str, profile: &Profile) -> Result<Db> {
    let p = profile.clone();
    let password = tokio::task::spawn_blocking(move || p.resolve_password())
        .await
        .context("password command panicked")?
        .with_context(|| format!("resolving the password for profile {name:?}"))?;

    let access = Access::read_only(profile.read_only);
    match profile.backend {
        Backend::ClickHouse => {
            Db::clickhouse(
                &profile.url,
                &profile.user,
                password.expose(),
                &profile.database,
                access,
            )
            .await
        }
        Backend::Postgres => Db::postgres(&profile.url, access).await,
        Backend::MySql => Db::mysql(&profile.url, access).await,
    }
    .with_context(|| format!("opening profile {name:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(url: &str, production: Option<bool>) -> Profile {
        Profile {
            backend: Backend::ClickHouse,
            url: url.into(),
            user: String::new(),
            database: String::new(),
            password_command: None,
            password_env: None,
            read_only: false,
            production,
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

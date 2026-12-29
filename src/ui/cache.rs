//! The catalog, kept on disk between sessions, so the tree draws at once.
//!
//! Every expand used to wait for a query — and on a real stack that is a
//! `WireGuard` round trip, a TLS handshake and a password command before the
//! first name appears. What was listed last time is almost always what is
//! there now, so it is drawn straight away and replaced when the server
//! answers.
//!
//! **A cache, not a record.** Losing it costs one slow expand, so it is
//! thrown away rather than repaired: a file that does not parse, from
//! another version, or saved for a profile that has since been pointed
//! somewhere else, is simply not used. Two adit windows writing it is fine
//! — the last one wins, and either answer is a real listing.
//!
//! **Never a connection.** Loading takes a path and returns data. Nothing
//! here can reach a registry or a sender, so a cache entry cannot make adit
//! connect anywhere — a password command can open a GPG prompt, and some
//! profiles are production. The connection you open is what refreshes it.
//!
//! **Not everything yet.** The picker's index is not kept; the file is
//! versioned so it can be added here rather than as a second cache.

use super::catalog::{Parent, TableList};
use crate::db::Schema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

// Older snapshots did not record whether a table listing was complete.
pub const VERSION: u32 = 4;

/// One profile's catalog, as last listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub version: u32,
    /// `Profile::fingerprint` when it was saved
    pub fingerprint: String,
    pub databases: Vec<String>,
    #[serde(default)]
    pub schemas: BTreeMap<String, Vec<Schema>>,
    #[serde(default)]
    pub tables: Vec<Level>,
    /// Rows that would not open last time.
    #[serde(default)]
    pub failures: Vec<Remembered>,
}

/// A failure, as saved: the row, when, and adit's own words for why —
/// never the server's, which name hosts and users.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remembered {
    pub key: Vec<String>,
    pub label: String,
    pub at: u64,
}

/// JSON object keys cannot encode a structured parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    pub parent: Parent,
    pub listing: TableList,
}

/// `$XDG_CACHE_HOME/adit/catalog`, else the platform cache directory
/// (`~/Library/Caches/adit/catalog` on macOS).
pub fn dir() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CACHE_HOME") {
        return Some(PathBuf::from(x).join("adit/catalog"));
    }
    dirs::cache_dir().map(|d| d.join("adit/catalog"))
}

/// The file for one profile. Anything outside `[A-Za-z0-9_-]` is written
/// as `%XX`, so two names can never share a file and none can climb out
/// of the directory.
pub fn file(dir: &Path, profile: &str) -> PathBuf {
    let mut name = String::new();
    for b in profile.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            name.push(char::from(b));
        } else {
            let _ = write!(name, "%{b:02X}");
        }
    }
    dir.join(format!("{name}.json"))
}

/// The saved catalog for `profile`, if there is one that still applies.
/// Missing, unreadable, another version, another target: all `None`.
pub fn load(dir: &Path, profile: &str, fingerprint: &str) -> Option<Entry> {
    let text = std::fs::read_to_string(file(dir, profile)).ok()?;
    let entry: Entry = serde_json::from_str(&text).ok()?;
    (entry.version == VERSION && entry.fingerprint == fingerprint).then_some(entry)
}

/// Write one profile's entry: the directory private to you, the file too,
/// through a temporary name and a rename so a reader never sees half of
/// one. Blocking IO, for `spawn_blocking`.
pub fn save(dir: &Path, profile: &str, text: &str) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)?;
    private(dir, 0o700)?;
    let path = file(dir, profile);
    // unique per write, not per process: two replies landing together in
    // one adit must not share a temporary file
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{n}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    private(&tmp, 0o600)?;
    std::fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A number for one save, taken on the thread that encoded it, so saves
/// can be put back in order whatever order their threads run in.
pub fn ticket() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// [`save`], unless a later ticket for this profile has already been
/// written. Two replies in a row start two writes; without this the older
/// one could finish last and put the older catalog back on disk.
pub fn save_in_order(dir: &Path, profile: &str, text: &str, ticket: u64) -> std::io::Result<()> {
    static WRITTEN: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);
    // held across the write, so saves of one profile never overlap
    let mut written = WRITTEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let latest = written.get_or_insert_with(HashMap::new);
    let path = file(dir, profile);
    if latest.get(&path).is_some_and(|&t| t > ticket) {
        return Ok(());
    }
    save(dir, profile, text)?;
    latest.insert(path, ticket);
    Ok(())
}

#[cfg(unix)]
fn private(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn private(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Kind, Relation};

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("adit-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn entry() -> Entry {
        Entry {
            version: VERSION,
            fingerprint: "abc".into(),
            databases: vec!["adit_dev".into(), "postgres".into()],
            schemas: BTreeMap::from([(
                "adit_dev".to_string(),
                vec![
                    Schema::from("public"),
                    Schema {
                        name: "audit".into(),
                        readable: false,
                    },
                ],
            )]),
            tables: vec![Level {
                parent: Parent::schema("adit_dev", "public"),
                listing: TableList {
                    incomplete: true,
                    relations: vec![
                        Relation::table("orders"),
                        Relation {
                            name: "events".into(),
                            kind: Kind::Partitioned { parts: 12 },
                            readable: true,
                        },
                    ],
                },
            }],
            failures: vec![Remembered {
                key: vec!["postgres".into()],
                label: "refused by the server's pg_hba.conf".into(),
                at: 1_790_000_000,
            }],
        }
    }

    #[test]
    fn what_is_saved_comes_back() {
        let d = dir("roundtrip");
        let e = entry();
        save(&d, "pg-dev", &serde_json::to_string(&e).expect("encode")).expect("save");
        assert_eq!(load(&d, "pg-dev", "abc"), Some(e));
        assert_eq!(load(&d, "ch-dev", "abc"), None, "another profile's entry");
    }

    /// Pointed somewhere else since it was saved: the old server's tables
    /// must not appear under the new one.
    #[test]
    fn a_changed_target_throws_it_away() {
        let d = dir("target");
        save(
            &d,
            "pg-dev",
            &serde_json::to_string(&entry()).expect("encode"),
        )
        .expect("save");
        assert_eq!(load(&d, "pg-dev", "def"), None);
    }

    #[test]
    fn a_broken_or_foreign_file_is_simply_not_used() {
        let d = dir("broken");
        save(&d, "pg-dev", "{ not json").expect("save");
        assert_eq!(load(&d, "pg-dev", "abc"), None);
        let mut old = entry();
        old.version = VERSION + 1;
        save(&d, "pg-dev", &serde_json::to_string(&old).expect("encode")).expect("save");
        assert_eq!(load(&d, "pg-dev", "abc"), None, "another version");
    }

    #[test]
    fn a_legacy_level_with_an_ambiguous_parent_is_a_cache_miss() {
        let d = dir("legacy");
        let old = r#"{"version":1,"fingerprint":"abc","databases":["shop"],
            "tables":[{"database":"shop","qualifier":"shop","relations":[]}],
            "failures":[{"key":["shop"],"label":"denied","at":1}]}"#;
        save(&d, "pg-dev", old).expect("save");
        assert_eq!(load(&d, "pg-dev", "abc"), None);
    }

    /// A profile name cannot reach outside the directory or collide with
    /// another's file.
    #[test]
    fn a_profile_name_is_escaped_into_one_file_name() {
        let d = Path::new("/c");
        assert_eq!(file(d, "pg-dev"), Path::new("/c/pg-dev.json"));
        assert_eq!(file(d, "../x"), Path::new("/c/%2E%2E%2Fx.json"));
        assert_ne!(file(d, "a.b"), file(d, "a_b"));
    }

    /// Saves whose threads finish out of order still leave the newest.
    #[test]
    fn an_older_save_finishing_last_does_not_win() {
        let d = dir("order");
        let (old, new) = (ticket(), ticket());
        save_in_order(&d, "pg-dev", "\"new\"", new).expect("new");
        save_in_order(&d, "pg-dev", "\"old\"", old).expect("old");
        assert_eq!(
            std::fs::read_to_string(file(&d, "pg-dev")).expect("read"),
            "\"new\""
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_you_alone() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("mode");
        save(&d, "pg-dev", "{}").expect("save");
        let mode = std::fs::metadata(file(&d, "pg-dev"))
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

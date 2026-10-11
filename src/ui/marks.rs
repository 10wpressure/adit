//! Favourites and hidden rows in the tree, kept between sessions.
//!
//! **State, not config.** `config.toml` is what you write by hand; this is
//! what a keypress records, so it lives apart from it, under the state
//! directory, and adit never edits the config to remember a click.
//!
//! **User intent, not a cache.** A hide made in one adit window must
//! survive a favourite made in another, so every change re-reads the file,
//! applies that one change, and writes it back through a rename — never a
//! save of whatever this process happened to load at startup. A file adit
//! cannot read is left alone: shown as nothing marked, warned about, and
//! never overwritten, because it may be the only copy of what you chose.
//!
//! **A view, nothing more.** Hidden rows are still in the catalog, the
//! picker and completion. This only decides what the tree draws.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Bumped when the shape changes; a file with another version is treated
/// like an unreadable one, and left alone.
const VERSION: u32 = 1;

/// Which list a change goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Hidden,
    Favourite,
}

/// A row's place in one connection's tree: `[database]`, `[database,
/// schema]`, or `[database, …, table]`. A list rather than a joined string,
/// because a Postgres identifier may contain any separator you pick.
pub type Key = Vec<String>;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Profile {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    hidden: BTreeSet<Key>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    favourites: BTreeSet<Key>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
}

#[derive(Debug, Default)]
pub struct Marks {
    file: File,
    /// where it is kept; `None` keeps everything in memory, for tests and
    /// for a machine with no home directory
    path: Option<PathBuf>,
    /// why the file could not be read, if it could not. Set, nothing is
    /// ever written over it.
    broken: Option<String>,
}

impl Marks {
    /// `$XDG_STATE_HOME/adit/tree.toml`, else `~/.local/state/adit/tree.toml`
    /// — the XDG layout on macOS too, as the config does, since that is
    /// where terminal tools keep their state.
    pub fn path() -> Option<PathBuf> {
        if let Some(x) = std::env::var_os("XDG_STATE_HOME") {
            return Some(PathBuf::from(x).join("adit/tree.toml"));
        }
        dirs::home_dir().map(|h| h.join(".local/state/adit/tree.toml"))
    }

    /// Nothing marked, kept nowhere.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Read the file, or start empty when there is none. An unreadable
    /// file comes back as nothing marked plus the reason, which the caller
    /// shows once.
    pub fn load(path: PathBuf) -> (Self, Option<String>) {
        match read(&path) {
            Ok(file) => (
                Self {
                    file,
                    path: Some(path),
                    broken: None,
                },
                None,
            ),
            Err(why) => {
                let warning = format!(
                    "{why} — favourites and hidden rows are off until it is fixed or removed"
                );
                (
                    Self {
                        file: File::default(),
                        path: Some(path),
                        broken: Some(why),
                    },
                    Some(warning),
                )
            }
        }
    }

    pub fn is(&self, mark: Mark, profile: &str, key: &[String]) -> bool {
        self.file
            .profiles
            .get(profile)
            .is_some_and(|p| list(p, mark).iter().any(|k| k == key))
    }

    /// Flip one mark, and say what it is now. Re-reads the file first and
    /// applies only this change, so another window's marks survive.
    pub fn toggle(&mut self, mark: Mark, profile: &str, key: &[String]) -> Result<bool, String> {
        if let Some(why) = &self.broken {
            return Err(format!("not saved: {why}"));
        }
        let on = !self.is(mark, profile, key);
        let mut fresh = match &self.path {
            Some(path) => read(path).map_err(|why| {
                self.broken = Some(why.clone());
                format!("not saved: {why}")
            })?,
            None => self.file.clone(),
        };
        let p = fresh.profiles.entry(profile.to_owned()).or_default();
        let set = list_mut(p, mark);
        if on {
            set.insert(key.to_vec());
        } else {
            set.remove(key);
        }
        fresh
            .profiles
            .retain(|_, p| !p.hidden.is_empty() || !p.favourites.is_empty());
        if let Some(path) = &self.path {
            write(path, &fresh)?;
        }
        self.file = fresh;
        Ok(on)
    }
}

fn list(p: &Profile, mark: Mark) -> &BTreeSet<Key> {
    match mark {
        Mark::Hidden => &p.hidden,
        Mark::Favourite => &p.favourites,
    }
}

fn list_mut(p: &mut Profile, mark: Mark) -> &mut BTreeSet<Key> {
    match mark {
        Mark::Hidden => &mut p.hidden,
        Mark::Favourite => &mut p.favourites,
    }
}

/// A missing file is an empty one; anything else that goes wrong is a
/// reason to leave the file alone.
fn read(path: &Path) -> Result<File, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(File {
                version: VERSION,
                ..File::default()
            });
        }
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let file: File =
        toml::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    if file.version != VERSION {
        return Err(format!(
            "{} is version {}, this adit reads {VERSION}",
            path.display(),
            file.version
        ));
    }
    Ok(file)
}

/// Through a temporary file and a rename, so a crash or a full disk leaves
/// the old file, never half of a new one.
fn write(path: &Path, file: &File) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let text = toml::to_string(file).map_err(|e| format!("cannot encode marks: {e}"))?;
    let tmp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("adit-marks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("temp dir");
        d
    }

    fn key(parts: &[&str]) -> Key {
        parts.iter().map(|p| (*p).to_string()).collect()
    }

    #[test]
    fn a_mark_survives_a_restart() {
        let path = dir("restart").join("tree.toml");
        let (mut m, warn) = Marks::load(path.clone());
        assert!(warn.is_none(), "a missing file is not a problem");
        assert_eq!(
            m.toggle(Mark::Hidden, "pg", &key(&["db_dev_2_test"])),
            Ok(true)
        );
        assert_eq!(
            m.toggle(Mark::Favourite, "pg", &key(&["rates", "public"])),
            Ok(true)
        );

        let (again, _) = Marks::load(path.clone());
        assert!(again.is(Mark::Hidden, "pg", &key(&["db_dev_2_test"])));
        assert!(again.is(Mark::Favourite, "pg", &key(&["rates", "public"])));
        assert!(
            !again.is(Mark::Hidden, "ch", &key(&["db_dev_2_test"])),
            "marks are per connection"
        );

        let (mut m, _) = Marks::load(path.clone());
        assert_eq!(
            m.toggle(Mark::Hidden, "pg", &key(&["db_dev_2_test"])),
            Ok(false)
        );
        let (after, _) = Marks::load(path);
        assert!(
            !after.is(Mark::Hidden, "pg", &key(&["db_dev_2_test"])),
            "unhide was not kept"
        );
    }

    /// Two windows, each loading the file once and then marking something.
    /// Saving whatever each had loaded would keep only the last window's.
    #[test]
    fn two_windows_do_not_lose_each_others_marks() {
        let path = dir("windows").join("tree.toml");
        let (mut one, _) = Marks::load(path.clone());
        let (mut two, _) = Marks::load(path.clone());
        one.toggle(Mark::Hidden, "pg", &key(&["a"])).expect("one");
        two.toggle(Mark::Favourite, "pg", &key(&["b"]))
            .expect("two");

        let (both, _) = Marks::load(path);
        assert!(
            both.is(Mark::Hidden, "pg", &key(&["a"])),
            "the first window's hide was lost"
        );
        assert!(both.is(Mark::Favourite, "pg", &key(&["b"])));
    }

    /// The file may be the only copy of what someone chose. Unreadable, it
    /// is reported and left exactly as it was.
    #[test]
    fn an_unreadable_file_is_never_overwritten() {
        let path = dir("broken").join("tree.toml");
        std::fs::write(&path, "this is [not toml").expect("write");
        let (mut m, warn) = Marks::load(path.clone());
        assert!(warn.is_some_and(|w| w.contains("cannot parse")));
        assert!(
            !m.is(Mark::Hidden, "pg", &key(&["a"])),
            "a broken file marks nothing"
        );
        assert!(m.toggle(Mark::Hidden, "pg", &key(&["a"])).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "this is [not toml"
        );
    }

    #[test]
    fn another_version_is_left_alone_too() {
        let path = dir("version").join("tree.toml");
        std::fs::write(&path, "version = 2\n").expect("write");
        let (mut m, warn) = Marks::load(path.clone());
        assert!(warn.is_some_and(|w| w.contains("version 2")));
        assert!(m.toggle(Mark::Favourite, "pg", &key(&["a"])).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "version = 2\n"
        );
    }

    /// A name with the separator a joined key would have used stays one name.
    #[test]
    fn a_key_is_its_parts_not_a_joined_string() {
        let mut m = Marks::in_memory();
        m.toggle(Mark::Hidden, "pg", &key(&["a/b"]))
            .expect("toggle");
        assert!(m.is(Mark::Hidden, "pg", &key(&["a/b"])));
        assert!(!m.is(Mark::Hidden, "pg", &key(&["a", "b"])));
    }
}

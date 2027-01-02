//! Local, opt-in worksheet snapshots. Only a committed file enables restoration.
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{ErrorKind, Write as _},
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Draft {
    pub number: usize,
    pub sql: String,
}

type Sheets = BTreeMap<String, Vec<Draft>>;
const FILE: &str = "worksheets.json";

pub(super) fn directory(config: &Path) -> Result<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/state")))
        .context("No local state directory for worksheet drafts")?;
    Ok(scoped(&state, &std::path::absolute(config)?))
}

fn scoped(state: &Path, config: &Path) -> PathBuf {
    use sha2::{Digest as _, Sha256};
    let id = Sha256::digest(config.as_os_str().as_encoded_bytes());
    state.join("adit/gui-drafts").join(format!("{id:x}"))
}

pub(super) struct Store {
    dir: PathBuf,
    // Lock the directory, since saving replaces the file's inode.
    _lock: File,
    pub sheets: Sheets,
}

fn private(path: &Path, directory: bool) -> Result<()> {
    const GROUP_AND_OTHER: u32 = 0o077;
    let meta = path.symlink_metadata()?;
    ensure!(
        (if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        }) && meta.uid() == rustix::process::getuid().as_raw()
            && meta.mode() & GROUP_AND_OTHER == 0,
        "Draft storage must be private and owned by you"
    );
    Ok(())
}

impl Store {
    fn lock(dir: PathBuf) -> Result<Self> {
        private(&dir, true)?;
        let lock = File::open(&dir)?;
        lock.try_lock()
            .context("Cannot lock drafts. Another Adit instance may be using them")?;
        Ok(Self {
            dir,
            _lock: lock,
            sheets: Sheets::new(),
        })
    }

    pub fn load(dir: PathBuf) -> Result<Option<Self>> {
        let path = dir.join(FILE);
        if !path.try_exists()? {
            return Ok(None);
        }
        let mut store = Self::lock(dir)?;
        private(&path, false)?;
        // Parser errors can quote saved SQL.
        store.sheets = serde_json::from_slice(&fs::read(path)?).map_err(|_| {
            anyhow::anyhow!("Cannot read saved drafts. The original file was preserved")
        })?;
        for tabs in store.sheets.values() {
            ensure!(
                tabs.iter()
                    .all(|tab| tab.number > 0 && tab.number < usize::MAX / 2)
                    && tabs.windows(2).all(|pair| pair[0].number < pair[1].number),
                "Invalid worksheet numbers in saved drafts"
            );
        }
        Ok(Some(store))
    }

    pub fn create(dir: PathBuf) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let store = Self::lock(dir)?;
        ensure!(
            !store.dir.join(FILE).try_exists()?,
            "Drafts already exist. Reopen Adit to restore them"
        );
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        private(&self.dir, true)?;
        let pending = self.dir.join("pending");
        // Only the lock holder can leave a partial write here after a crash.
        remove(&pending)?;
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        file.write_all(&serde_json::to_vec(&self.sheets)?)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&pending, self.dir.join(FILE)))
            .inspect_err(|_| {
                let _ = remove(&pending);
            })?;
        Ok(())
    }

    pub fn erase(&self) -> Result<()> {
        remove(&self.dir.join("pending"))?;
        remove(&self.dir.join(FILE))
    }
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location() -> PathBuf {
        std::env::temp_dir().join(format!("adit-drafts-{}", uuid::Uuid::new_v4()))
    }

    fn draft(number: usize, sql: &str) -> Draft {
        Draft {
            number,
            sql: sql.into(),
        }
    }

    #[tokio::test]
    async fn configs_and_resolved_files_do_not_share_drafts() -> Result<()> {
        use adit::{
            conn::conn_key,
            db::{Access, Db},
        };
        let root = location();
        let one = scoped(&root, &root.join("one/config.toml"));
        let two = scoped(&root, &root.join("two/config.toml"));
        let legacy = root.join("adit/gui-drafts/worksheets.json");
        fs::create_dir_all(legacy.parent().context("missing draft fixture")?)?;
        fs::write(&legacy, b"legacy")?;
        assert!(Store::load(one.clone())?.is_none());
        let mut ids = Vec::new();
        for file in ["a.sqlite", "b.sqlite", "a.sqlite"] {
            let path = root.join(file);
            if !path.exists() {
                File::create(&path)?;
            }
            let db = Db::sqlite(
                path.to_str().context("missing draft fixture")?,
                Access::ReadOnly,
            )
            .await?;
            ids.push(conn_key("shop", Some(&db.target_id())));
            db.close().await;
        }
        let mut a = Store::create(one.clone())?;
        a.sheets.insert(ids[0].clone(), vec![draft(1, "select 1")]);
        a.save()?;
        drop(a);
        assert!(Store::load(two.clone())?.is_none());
        let mut b = Store::create(two.clone())?;
        b.sheets.insert(ids[1].clone(), vec![draft(1, "select 2")]);
        b.save()?;
        let a = Store::load(one)?.context("missing draft fixture")?;
        assert_eq!(a.sheets[&ids[2]][0].sql, "select 1");
        assert!(!a.sheets.contains_key(&ids[1]));
        a.erase()?;
        drop(b);
        assert_eq!(
            Store::load(two)?.context("missing draft fixture")?.sheets[&ids[1]][0].sql,
            "select 2"
        );
        assert_eq!(fs::read(legacy)?, b"legacy");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn restart_keeps_tab_order_and_unopened_databases_until_erased() -> Result<()> {
        let dir = location();
        assert!(Store::load(dir.clone())?.is_none());
        assert!(!dir.exists());
        let mut store = Store::create(dir.clone())?;
        store.sheets.insert(
            "p/main".into(),
            vec![draft(1, "select 'привет'"), draft(3, "")],
        );
        store
            .sheets
            .insert("p/other".into(), vec![draft(1, "-- unfinished\nselect ")]);
        store.save()?;
        assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
        assert_eq!(dir.join(FILE).metadata()?.mode() & 0o777, 0o600);
        drop(store);

        let mut store = Store::load(dir.clone())?.context("no saved tabs")?;
        let tabs = store.sheets.get_mut("p/main").context("missing profile")?;
        assert_eq!(tabs[0].sql, "select 'привет'");
        assert_eq!(tabs[1].number, 3);
        tabs.remove(0);
        store.save()?;
        drop(store);
        let store = Store::load(dir.clone())?.context("no saved tabs")?;
        assert_eq!(store.sheets["p/main"].len(), 1);
        assert_eq!(store.sheets["p/main"][0].number, 3);
        assert_eq!(store.sheets["p/other"][0].sql, "-- unfinished\nselect ");
        store.erase()?;
        assert!(Store::load(dir.clone())?.is_none());
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn another_instance_cannot_replace_or_recreate_the_file() -> Result<()> {
        let dir = location();
        let store = Store::create(dir.clone())?;
        assert!(Store::create(dir.clone()).is_err());
        store.save()?;
        assert!(Store::load(dir.clone()).is_err());
        store.save()?;
        assert!(Store::load(dir.clone()).is_err());
        drop(store);
        assert!(Store::create(dir.clone()).is_err());
        Store::load(dir.clone())?
            .context("lock remained")?
            .erase()?;
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn interrupted_and_failed_writes_preserve_the_committed_snapshot() -> Result<()> {
        let dir = location();
        let mut store = Store::create(dir.clone())?;
        store.sheets.insert("p".into(), vec![draft(1, "saved")]);
        store.save()?;
        drop(store);
        let temp = dir.join("pending");
        fs::write(&temp, b"{")?;
        let mut store = Store::load(dir.clone())?.context("lost commit")?;
        assert_eq!(store.sheets["p"][0].sql, "saved");
        store.save()?;
        fs::create_dir(&temp)?;
        store.sheets.clear();
        assert!(store.save().is_err());
        fs::remove_dir(&temp)?;
        drop(store);
        let store = Store::load(dir.clone())?.context("lost previous file")?;
        assert_eq!(store.sheets["p"][0].sql, "saved");
        store.erase()?;
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn corrupt_or_exposed_drafts_are_not_loaded_or_overwritten() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = location();
        let store = Store::create(dir.clone())?;
        store.save()?;
        drop(store);
        let path = dir.join(FILE);
        let invalid = r#"{"p":[{"number":1,"sql":"private","secret":true}]}"#;
        fs::write(&path, invalid)?;
        let error = Store::load(dir.clone()).err().context("expected error")?;
        assert!(!format!("{error:#}").contains("secret"));
        assert!(Store::create(dir.clone()).is_err());
        assert_eq!(fs::read_to_string(&path)?, invalid);
        fs::write(&path, "{}")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(Store::load(dir.clone()).is_err());
        fs::remove_file(path)?;
        fs::remove_dir(dir)?;
        Ok(())
    }
}

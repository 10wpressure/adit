//! `adit --demo`: a database to look at, without installing one.
//!
//! The first thing a stranger has to do with adit is find a server to
//! point it at. That is a wall in front of the only thing that would
//! persuade them, so this takes it away: a few invented tables, opened
//! read-only, with no config and no network.
//!
//! The SQL ships rather than a `.db` file. It is smaller, it is readable
//! in the repository, it is reproducible, and it keeps a binary blob out
//! of the crate. The file is built in the cache directory on first use and
//! reused afterwards, until the SQL it was built from changes: it carries
//! a hash of that SQL, so an upgrade with a new demo rebuilds it rather
//! than showing the old one forever.
//!
//! This is the one place adit creates a database. It is its own scratch
//! file, not somebody's data — everywhere else `create_if_missing(false)`
//! stands, so that a typo in a path cannot quietly make one.

use adit::db::{Access, Db};
use anyhow::{Context, Result};
use std::path::PathBuf;

const DEMO_SQL: &str = include_str!("../assets/demo.sql");

/// Where the built file lives. Under the cache directory rather than the
/// config one: adit did not write it on the user's behalf, and deleting it
/// costs nothing.
pub fn path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("adit/demo.db")
}

/// Build it if it is not there or was built from other SQL, and hand back
/// a read-only connection.
pub async fn open() -> Result<(PathBuf, Db)> {
    open_at(path()).await
}

async fn open_at(path: PathBuf) -> Result<(PathBuf, Db)> {
    if stamp_of(&path).await != Some(stamp()) {
        build(&path).await?;
    }
    let url = path.to_string_lossy().to_string();
    let db = Db::sqlite(&url, Access::ReadOnly)
        .await
        .with_context(|| format!("opening the demo database at {}", path.display()))?;
    Ok((path, db))
}

/// FNV-1a of the shipped SQL, in the 32 bits `PRAGMA user_version` holds.
/// Not `DefaultHasher`, whose output may change between Rust releases and
/// would rebuild the file for nothing; nothing here needs it to be strong.
fn stamp() -> i32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in DEMO_SQL.bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    i32::from_ne_bytes(h.to_ne_bytes())
}

/// What the file at `path` was built from, or `None` when there is no file
/// or it cannot be read, either of which a rebuild answers.
async fn stamp_of(path: &std::path::Path) -> Option<i32> {
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{ConnectOptions, Connection};

    if !path.exists() {
        return None;
    }
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .connect()
        .await
        .ok()?;
    let v = sqlx::query_scalar::<_, i32>("PRAGMA user_version")
        .fetch_one(&mut conn)
        .await
        .ok();
    let _ = conn.close().await;
    v
}

async fn build(path: &std::path::Path) -> Result<()> {
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{ConnectOptions, Connection, Executor};

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // built beside the target and renamed, so an interrupted build cannot
    // leave a half-made database that every later run then opens happily
    // Another process may still have its own staging database open.
    let temp = tempfile::NamedTempFile::new_in(path.parent().context("missing demo directory")?)?
        .into_temp_path();

    let mut conn = SqliteConnectOptions::new()
        .filename(&temp)
        .create_if_missing(false)
        .connect()
        .await
        .with_context(|| format!("creating {}", temp.display()))?;
    conn.execute(DEMO_SQL)
        .await
        .context("filling the demo database")?;
    // a pragma takes no bound parameter; the value is ours, not input
    let pragma = format!("PRAGMA user_version = {}", stamp());
    conn.execute(sqlx::AssertSqlSafe(pragma))
        .await
        .context("stamping the demo database")?;
    conn.close().await.context("closing the demo database")?;

    temp.persist(path)
        .with_context(|| format!("moving the demo database into {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped SQL is in everyone's download, so it is worth knowing
    /// when it stops being small.
    #[test]
    fn the_demo_stays_small_and_obviously_invented() {
        assert!(
            DEMO_SQL.len() < 8 * 1024,
            "the demo is {} bytes and ships in the crate",
            DEMO_SQL.len()
        );
        assert!(DEMO_SQL.contains("CREATE TABLE"), "it builds nothing");
        // text money, because the demo is also an argument
        assert!(
            DEMO_SQL.contains("'19.99'"),
            "totals should be text, or the demo stops demonstrating the point"
        );
    }

    #[tokio::test]
    async fn it_builds_once_and_opens_read_only() {
        let dir = std::env::temp_dir().join(format!("adit-demo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("demo.db");

        build(&path).await.expect("build");
        assert!(path.exists());
        let before = std::fs::metadata(&path).expect("stat").len();

        let db = Db::sqlite(&path.to_string_lossy(), Access::ReadOnly)
            .await
            .expect("open");
        let r = db.query("SELECT count(*) FROM orders").await.expect("read");
        assert_eq!(r.rows[0][0], "7");
        assert!(
            db.query("DELETE FROM orders").await.is_err(),
            "the demo opened writable"
        );
        db.close().await;

        // and nothing was left behind by the build
        assert_eq!(std::fs::read_dir(&dir).expect("demo directory").count(), 1);
        assert_eq!(std::fs::metadata(&path).expect("stat").len(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_cold_and_stale_opens_publish_complete_databases() -> Result<()> {
        use sqlx::{ConnectOptions as _, Connection as _, Executor as _};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("demo.db");
        for stale in [false, true] {
            if stale {
                let mut db = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .connect()
                    .await?;
                db.execute("PRAGMA user_version = 1").await?;
                db.close().await?;
            }
            let start = tokio::sync::Barrier::new(6);
            let readers = (0..6).map(|_| async {
                start.wait().await;
                let (_, db) = open_at(path.clone()).await?;
                let data = db.query("SELECT count(*) FROM orders").await?;
                db.close().await;
                assert_eq!(data.rows[0][0], "7");
                Ok::<_, anyhow::Error>(())
            });
            futures::future::try_join_all(readers).await?;
            assert_eq!(stamp_of(&path).await, Some(stamp()));
            assert_eq!(dir.path().read_dir()?.count(), 1);
        }
        Ok(())
    }

    /// A demo built from older SQL used to be opened as it was for good,
    /// since only a missing file was rebuilt.
    #[tokio::test]
    async fn a_demo_built_from_other_sql_is_rebuilt() {
        use sqlx::sqlite::SqliteConnectOptions;
        use sqlx::{ConnectOptions, Connection, Executor};

        let dir = std::env::temp_dir().join(format!("adit-demo-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("demo.db");

        // what an older release left: other tables, another stamp
        let mut conn = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .connect()
            .await
            .expect("create");
        conn.execute("CREATE TABLE old_demo (x INTEGER); PRAGMA user_version = 1")
            .await
            .expect("fill");
        conn.close().await.expect("close");

        let (_, db) = open_at(path.clone()).await.expect("open");
        let r = db.query("SELECT count(*) FROM orders").await.expect("read");
        assert_eq!(r.rows[0][0], "7", "the old demo was opened as it was");
        db.close().await;
        assert_eq!(stamp_of(&path).await, Some(stamp()));

        // and one that is current is left alone
        let before = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .expect("stat");
        let (_, db) = open_at(path.clone()).await.expect("reopen");
        db.close().await;
        let after = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .expect("stat");
        assert_eq!(before, after, "a current demo was rebuilt");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

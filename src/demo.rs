//! `adit --demo`: a database to look at, without installing one.
//!
//! The first thing a stranger has to do with adit is find a server to
//! point it at. That is a wall in front of the only thing that would
//! persuade them, so this takes it away: a few invented tables, opened
//! read-only, with no config and no network.
//!
//! The SQL ships rather than a `.db` file. It is smaller, it is readable
//! in the repository, it is reproducible, and it keeps a binary blob out
//! of the crate. The file is built in a temp directory on first use and
//! reused afterwards.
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

/// Build it if it is not there, and hand back a read-only connection.
pub async fn open() -> Result<(PathBuf, Db)> {
    let path = path();
    if !path.exists() {
        build(&path).await?;
    }
    let url = path.to_string_lossy().to_string();
    let db = Db::sqlite(&url, Access::ReadOnly)
        .await
        .with_context(|| format!("opening the demo database at {}", path.display()))?;
    Ok((path, db))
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
    let temp = path.with_extension("building");
    let _ = std::fs::remove_file(&temp);

    let mut conn = SqliteConnectOptions::new()
        .filename(&temp)
        .create_if_missing(true)
        .connect()
        .await
        .with_context(|| format!("creating {}", temp.display()))?;
    conn.execute(DEMO_SQL)
        .await
        .context("filling the demo database")?;
    conn.close().await.context("closing the demo database")?;

    std::fs::rename(&temp, path)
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
        assert!(!path.with_extension("building").exists());
        assert_eq!(std::fs::metadata(&path).expect("stat").len(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

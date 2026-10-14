//! `adit --sqlite-check`: the two read-only layers, proved separately.
//!
//! Everywhere else adit asks a server to refuse writes. Here the refusal
//! has two independent layers — the file handle opened `SQLITE_OPEN_READONLY`,
//! and `PRAGMA query_only` behind it — and the claim is that *either* alone
//! would do. A check that only showed "a write failed" could not tell which
//! layer did it, or whether both were really there.
//!
//! So the pragma is **defeated on purpose** and the write tried again. If
//! the handle is what it should be, it refuses anyway.
//!
//! Needs no server and no docker: it builds its own file in a temp
//! directory, which is why this one also runs in CI without the compose
//! stack.

use adit::db::{Access, Db};
use anyhow::{Context, Result, ensure};

const MAKE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL)";
const SEED: &str = "INSERT INTO t VALUES (1, 'one'), (2, 'two')";
const WRITE: &str = "INSERT INTO t VALUES (3, 'three')";

fn scratch() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("adit-sqlite-check-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir.join("probe.db")
}

pub async fn sqlite_check() -> Result<()> {
    println!("sqlite-check");
    let path = scratch();
    let _ = std::fs::remove_file(&path);
    let url = path.to_string_lossy().to_string();

    let mut failures = 0;
    for (name, result) in [
        ("missing file", missing(&url).await),
        ("read-write", writable(&url).await),
        ("read-only", read_only(&url).await),
        ("layers", layers(&url).await),
        ("indexes", indexes(&url).await),
    ] {
        match result {
            Ok(note) => println!("  {name:<12} PASS ({note})"),
            Err(why) => {
                println!("  {name:<12} FAIL ({why:#})");
                failures += 1;
            }
        }
    }
    let _ = std::fs::remove_file(&path);

    ensure!(failures == 0, "{failures} check(s) failed");
    println!("\n  sqlite-check: PASS");
    Ok(())
}

/// A typo in a path must not become an empty database that looks like a
/// working connection to a server with no tables — and must not leave a
/// file behind.
async fn missing(url: &str) -> Result<String> {
    let opened = Db::sqlite(url, Access::ReadWrite).await;
    ensure!(
        opened.is_err(),
        "a missing file was opened rather than refused, so a typo creates one"
    );
    ensure!(
        !std::path::Path::new(url).exists(),
        "the refusal still created the file"
    );
    Ok("a path that is not there is refused, and not created".into())
}

/// The control for everything below: the adapter can read and write when
/// it is told to. Without this the refusals prove only that nothing works.
async fn writable(url: &str) -> Result<String> {
    let db = Db::sqlite(url, Access::ReadWrite).await;
    // created by hand first, since adit will not create one
    drop(db);
    create(url).await?;

    let db = Db::sqlite(url, Access::ReadWrite).await?;
    db.query(MAKE).await?;
    db.query(SEED).await?;
    let r = db.query("SELECT count(*) FROM t").await?;
    let got = r
        .rows
        .first()
        .and_then(|c| c.first())
        .cloned()
        .unwrap_or_default();
    ensure!(got == "2", "seeded two rows, counted {got:?}");
    db.query(WRITE).await?;
    db.query("DELETE FROM t WHERE id = 3").await?;
    db.close().await;
    Ok("reads, writes and deletes when told to".into())
}

async fn read_only(url: &str) -> Result<String> {
    let db = Db::sqlite(url, Access::ReadOnly).await?;
    let r = db.query("SELECT name FROM t ORDER BY id").await?;
    ensure!(r.rows.len() == 2, "read {} rows, expected 2", r.rows.len());

    let refused = db.query(WRITE).await;
    ensure!(refused.is_err(), "a read-only connection accepted a write");

    // the catalog still works, which is the whole point of read-only
    let tables = db.tables("main").await?;
    ensure!(
        tables.iter().any(|t| t.name == "t"),
        "the catalog is empty on a read-only connection: {tables:?}"
    );
    let s = db.structure("main", "t").await?;
    ensure!(
        s.rows.iter().any(|row| row[0] == "id" && row[3] == "PK"),
        "structure does not report the primary key"
    );
    db.close().await;
    Ok("reads and lists, refuses to write".into())
}

/// SQLite names where an index came from, and the view reports that
/// rather than flattening it into what the other engines would say.
async fn indexes(url: &str) -> Result<String> {
    let db = Db::sqlite(url, Access::ReadWrite).await?;
    db.query("CREATE TABLE idx_probe (id INTEGER PRIMARY KEY, a TEXT UNIQUE, b TEXT, c TEXT)")
        .await?;
    db.query("CREATE INDEX idx_probe_b ON idx_probe (b)")
        .await?;
    // an expression part has no name in any pragma, and a partial index's
    // WHERE is in none of them: both come from the kept CREATE INDEX text
    db.query("CREATE INDEX probe_expr ON idx_probe (b, lower(c))")
        .await?;
    db.query("CREATE UNIQUE INDEX probe_after ON idx_probe (b) WHERE a >= '2025'")
        .await?;

    let r = db.indexes("main", "idx_probe").await?;
    let got: Vec<&str> = r.columns.iter().map(|(n, _)| n.as_str()).collect();
    ensure!(
        got == ["name", "columns", "unique", "kind", "where"],
        "columns are {got:?}"
    );

    let find = |kind: &str| r.rows.iter().find(|row| row[3] == kind).cloned();
    let named = |name: &str| r.rows.iter().find(|row| row[0] == name).cloned();
    let made = named("idx_probe_b").context("the CREATE INDEX is missing")?;
    ensure!(made[3] == "index", "it is a {:?}", made[3]);
    ensure!(made[1] == "b", "it covers {:?}", made[1]);
    ensure!(made[2].is_empty(), "a plain index claims to be unique");
    ensure!(
        made[4].is_empty(),
        "a full index has a WHERE: {:?}",
        made[4]
    );

    let expr = named("probe_expr").context("the expression index is missing")?;
    ensure!(
        expr[1] == "b, lower(c)",
        "the expression index covers {:?}",
        expr[1]
    );
    let partial = named("probe_after").context("the partial index is missing")?;
    ensure!(
        partial[1] == "b" && partial[2] == "yes" && partial[4] == "a >= '2025'",
        "the partial index is {partial:?}"
    );

    let uniq = find("unique constraint").context("the UNIQUE column is missing")?;
    ensure!(uniq[1] == "a", "the unique index covers {:?}", uniq[1]);
    ensure!(uniq[2] == "yes", "it is not marked unique");

    // the control: `c` is indexed by nothing, so a view listing every
    // column would be caught here
    ensure!(
        !r.rows.iter().any(|row| row[1] == "c"),
        "an unindexed column is reported as an index"
    );

    db.query("DROP TABLE idx_probe").await?;
    db.close().await;
    Ok("a created index, a unique constraint, an expression, a partial index's WHERE, and nothing for an unindexed column".into())
}

/// What the two layers actually buy, stated as what can be proved.
///
/// An earlier version claimed a read-only handle will not let you clear
/// `query_only`. It does: the pragma is per connection, and that check
/// only passed because its re-read landed on another pooled connection
/// where the pragma was still set. Each statement pair below is one
/// query, so one connection, which is what makes the answer mean anything.
///
/// So the pragma is a request, and the handle is the guard: with the
/// pragma cleared on this very connection, the write is still refused.
async fn layers(url: &str) -> Result<String> {
    let db = Db::sqlite(url, Access::ReadOnly).await?;

    let r = db.query("PRAGMA query_only").await?;
    let got = r
        .rows
        .first()
        .and_then(|c| c.first())
        .cloned()
        .unwrap_or_default();
    ensure!(
        got == "1",
        "query_only is {got:?} on a read-only connection"
    );

    // the control: the pragma really is cleared here, so the refusal
    // below cannot be the pragma's doing
    let after = db.query("PRAGMA query_only = 0; PRAGMA query_only").await?;
    let now = after
        .rows
        .first()
        .and_then(|c| c.first())
        .cloned()
        .unwrap_or_default();
    ensure!(
        now == "0",
        "query_only read {now:?} straight after clearing it on the same \
         connection; the check is not measuring what it says"
    );

    let refused = db.query(&format!("PRAGMA query_only = 0; {WRITE}")).await;
    ensure!(refused.is_err(), "the write went through");
    let why = format!("{:#}", refused.err().unwrap_or_else(|| anyhow::anyhow!("")));
    ensure!(
        why.contains("readonly") || why.contains("read-only"),
        "refused, but not as a read-only database: {why}"
    );
    db.close().await;

    // and the control: read-write really is the other state, so the
    // assertions above are about the access level and not about SQLite
    // refusing everything
    let rw = Db::sqlite(url, Access::ReadWrite).await?;
    let r = rw.query("PRAGMA query_only").await?;
    let off = r
        .rows
        .first()
        .and_then(|c| c.first())
        .cloned()
        .unwrap_or_default();
    ensure!(
        off == "0",
        "query_only is {off:?} on a read-write connection"
    );
    rw.close().await;

    Ok(
        "with query_only cleared on the connection, the read-only handle still refuses the write"
            .into(),
    )
}

/// adit will not create a database, so the check makes its own.
async fn create(url: &str) -> Result<()> {
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{ConnectOptions, Connection};
    let conn = SqliteConnectOptions::new()
        .filename(url)
        .create_if_missing(true)
        .connect()
        .await?;
    conn.close().await?;
    Ok(())
}

//! Database backends.
//!
//! One enum rather than a trait object: the set of engines is known to this
//! binary, so exhaustive matching is worth more than open extensibility.

pub mod access;
pub mod clickhouse;
pub mod dsn;
pub mod error;
mod foreign_keys;
pub mod mysql;
mod page;
pub mod pg_text;
pub mod postgres;
pub mod sqlite;

use anyhow::Result;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub use access::Access;
pub use clickhouse::ClickHouseDb;
pub use error::{NotRun, ServerError};
pub use foreign_keys::{ForeignKey, KeyTable};
pub use mysql::MySqlDb;
pub use page::TablePage;
pub(crate) use page::{Equality, NextPage, PageRequest, PageResult, PgPage, SortKey};
pub use postgres::PgDb;
pub use sqlite::SqliteDb;

/// How many rows we are willing to hold. An unbounded `SELECT *` against a
/// large remote table is the main way this client can hang itself.
pub const ROW_CAP: usize = 10_000;

// too small is useless, too large defeats the point on a remote table
const _: () = assert!(ROW_CAP >= 1_000 && ROW_CAP <= 100_000);

/// Caps on retained text, because a row count alone does not bound memory:
/// ten thousand rows of forty columns holding five kilobytes each is two
/// gigabytes, and `torture` already carries a five-thousand-character cell.
pub const CELL_CAP: usize = 64 * 1024;
pub const ROW_BYTES_CAP: usize = 1024 * 1024;
pub const TOTAL_BYTES_CAP: usize = 16 * 1024 * 1024;

/// What a cell that was too long says instead of the rest of itself. Visible
/// on purpose: silently showing a prefix as if it were the value is worse
/// than showing less.
pub const ELIDED: &str = "…[truncated]";

/// The server's handle on each query running under an id the caller
/// chose — a Postgres backend pid, a `MySQL` connection id — for `kill` to
/// find.
///
/// Only the query's own task learns that handle, and it sends the cancel
/// itself once its token fires. On exit that is too late: the pool is
/// closed before the task gets to run, its cancel cannot get a connection,
/// and the statement goes on for a client that has gone. `kill` sends it
/// from here instead, while the pool is still open.
pub(crate) struct InFlight<T>(std::sync::Mutex<std::collections::HashMap<String, T>>);

impl<T: Copy> InFlight<T> {
    pub(crate) fn new() -> Self {
        Self(std::sync::Mutex::new(std::collections::HashMap::new()))
    }

    /// `handle` serves `id` until the returned guard is dropped. An empty
    /// id is the caller saying it will never ask.
    pub(crate) fn hold(&self, id: &str, handle: T) -> Held<'_, T> {
        if !id.is_empty() {
            self.lock().insert(id.to_owned(), handle);
        }
        Held {
            of: self,
            id: id.to_owned(),
        }
    }

    pub(crate) fn get(&self, id: &str) -> Option<T> {
        self.lock().get(id).copied()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, T>> {
        // a panic elsewhere while holding it leaves a map still worth reading
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(crate) struct Held<'a, T: Copy> {
    of: &'a InFlight<T>,
    id: String,
}

impl<T: Copy> Drop for Held<'_, T> {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            self.of.lock().remove(&self.id);
        }
    }
}

/// Bounds what a result may retain. Shared by all three backends so the
/// limits cannot drift apart, and so the row loop cannot forget them.
#[derive(Debug, Default)]
pub struct Budget {
    bytes: usize,
}

impl Budget {
    /// Trim the row to the per-cell and per-row caps and take it, or refuse
    /// it because the result is already as large as it may get. A refusal
    /// means the caller should stop and mark the result truncated.
    pub fn accept(&mut self, row: &mut [String], out: &mut QueryResult) -> bool {
        if self.bytes >= TOTAL_BYTES_CAP {
            return false;
        }
        let mut row_bytes = 0usize;
        for (col, cell) in row.iter_mut().enumerate() {
            let cell_cut = cell.len() > CELL_CAP;
            if cell_cut {
                // on a char boundary, or the String is invalid
                let mut end = CELL_CAP;
                while end > 0 && !cell.is_char_boundary(end) {
                    end -= 1;
                }
                cell.truncate(end);
                cell.push_str(ELIDED);
            }
            let row_cut = row_bytes + cell.len() > ROW_BYTES_CAP;
            if row_cut {
                cell.clear();
                cell.push_str(ELIDED);
            }
            if cell_cut || row_cut {
                out.truncated_cells.push((out.rows.len(), col));
            }
            row_bytes += cell.len();
        }
        self.bytes += row_bytes;
        true
    }
}

/// Client-side deadline. We cancel and kill when this elapses.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Checkout, transaction setup and execution share one client deadline.
/// Cleanup (backend cancellation and rollback) can outlive it.
#[derive(Clone, Copy)]
struct StatementDeadline {
    end: tokio::time::Instant,
    limit: Duration,
}

impl StatementDeadline {
    fn new(limit: Duration) -> Self {
        Self {
            end: tokio::time::Instant::now() + limit,
            limit,
        }
    }

    async fn setup<T>(
        self,
        cancel: &CancellationToken,
        work: impl Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(None),
            () = tokio::time::sleep_until(self.end) => anyhow::bail!("timed out during SQL setup"),
            result = work => result.map(Some),
        }
    }

    fn check(self) -> Result<()> {
        anyhow::ensure!(
            tokio::time::Instant::now() < self.end,
            "timed out before running the SQL statement"
        );
        Ok(())
    }
}

// Interrupting BEGIN can leave an open transaction without a transaction handle.
fn discard_connection(result: &Result<QueryResult>) -> bool {
    match result {
        Ok(out) => out.cancelled,
        Err(err) => !error::server_answered(err),
    }
}

fn cancelled() -> QueryResult {
    QueryResult {
        cancelled: true,
        ..Default::default()
    }
}

/// Bounded wait for cancelling queries or closing connections on exit.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

pub fn new_query_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("adit-{}-{n:x}", std::process::id())
}

/// Name and type of each column, as the grid and the CLI carry them.
///
/// The sqlx engines take these from the first row when there is one, and
/// from the prepared statement when there is not — reading them off a row
/// alone made an empty result `columns: []`, indistinguishable from a
/// statement that returns no result set at all.
pub(crate) fn columns_of<C: sqlx::Column>(columns: &[C]) -> Vec<(String, String)> {
    use sqlx::TypeInfo;
    columns
        .iter()
        .map(|c| (c.name().to_string(), c.type_info().name().to_string()))
        .collect()
}

/// What [`take_rows`] read off a statement.
pub(crate) struct Taken {
    pub out: QueryResult,
    /// whether any row came: with none, the columns are not known yet
    pub saw_row: bool,
    /// rows are still coming that nothing will keep, so the caller stops
    /// the statement or reads the rest away
    pub more: bool,
}

/// Rows off a statement as they arrive, kept until the row cap or the
/// byte budget says stop.
///
/// Read as a stream, not collected first: `fetch_all` held every row of
/// the result before the caps cut it, so a hundred times the cap took a
/// hundred times the memory. `cell` turns one value into text, given the
/// column's declared type; `is_null` says whether it was NULL.
pub(crate) async fn take_rows<R, S>(
    rows: &mut S,
    cell: impl Fn(&R, usize, &str) -> Option<String>,
    is_null: impl Fn(&R, usize) -> bool,
) -> Result<Taken>
where
    R: sqlx::Row,
    S: futures::Stream<Item = Result<R, sqlx::Error>> + Unpin,
{
    use anyhow::Context;
    use futures::TryStreamExt;

    let mut out = QueryResult::default();
    let mut budget = Budget::default();
    let mut saw_row = false;
    while let Some(row) = rows.try_next().await.context("running query")? {
        if !saw_row {
            out.columns = columns_of(row.columns());
            saw_row = true;
        }
        // a result of exactly the cap is whole; the one after it is not
        if out.rows.len() == ROW_CAP {
            out.truncated = true;
            return Ok(Taken {
                out,
                saw_row,
                more: true,
            });
        }
        let mut cells: Vec<String> = (0..out.columns.len())
            .map(|i| {
                cell(&row, i, &out.columns[i].1).unwrap_or_else(|| {
                    out.mark_unreadable(i);
                    String::new()
                })
            })
            .collect();
        if !budget.accept(&mut cells, &mut out) {
            out.truncated = true;
            return Ok(Taken {
                out,
                saw_row,
                more: true,
            });
        }
        let nulls = (0..out.columns.len())
            .filter(|&i| is_null(&row, i))
            .collect();
        out.push_row(cells, nulls);
    }
    Ok(Taken {
        out,
        saw_row,
        more: false,
    })
}

/// Read the rest of a statement and keep none of it. Its error is the
/// caller's to judge: after a cancel it is the cancel's.
pub(crate) async fn drain<R, S>(rows: &mut S) -> Result<(), sqlx::Error>
where
    S: futures::Stream<Item = Result<R, sqlx::Error>> + Unpin,
{
    use futures::TryStreamExt;
    while rows.try_next().await?.is_some() {}
    Ok(())
}

/// `0x` and the bytes, at most `limit` of them, then the elision mark: hex
/// is twice the value's size, and building all of it for a cell the
/// budget is about to cut wastes that twice over.
pub fn hex_capped(b: &[u8], limit: usize) -> String {
    let shown = &b[..b.len().min(limit)];
    let mut out = String::with_capacity(2 + shown.len() * 2);
    out.push_str("0x");
    for byte in shown {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02X}");
    }
    if shown.len() < b.len() {
        out.push_str(ELIDED);
    }
    out
}

/// A binary value as a cell: `0x` and uppercase hex, capped at what a
/// cell can hold.
pub(crate) fn hex(b: &[u8]) -> String {
    // The mark takes a capped value over CELL_CAP, so Budget records the cut.
    hex_capped(b, (CELL_CAP - 2) / 2)
}

/// Keep SQL timestamps stable across drivers. Fractions use zero, three or
/// six digits. Only PostgreSQL timestamptz is rendered as UTC.
fn datetime_text(value: time::PlainDateTime, utc: bool) -> String {
    use std::fmt::Write;

    let (h, m, s, us) = value.as_hms_micro();
    let sep = if utc { 'T' } else { ' ' };
    let mut out = format!("{}{sep}{h:02}:{m:02}:{s:02}", value.date());
    if us != 0 {
        if us.is_multiple_of(1000) {
            let _ = write!(out, ".{:03}", us / 1000);
        } else {
            let _ = write!(out, ".{us:06}");
        }
    }
    if utc {
        out.push_str("+00:00");
    }
    out
}

/// One connection opened directly, before any pool exists.
///
/// sqlx's pool treats a refused connect as a server still starting up and
/// retries it until the acquire deadline, then reports only `pool timed
/// out`: a stopped server, a wrong port and a firewall all took 30 s and
/// read the same. Opened here, the refusal arrives at once and says what
/// it was, and an address that never answers says it timed out connecting.
///
/// `database` is the one these options actually name, when it is not the
/// url's: a second Postgres database is opened with the profile's url and
/// another database set on the options.
pub(crate) async fn first_connection<C: sqlx::Connection>(
    opts: &C::Options,
    deadline: Duration,
    url: &str,
    database: &str,
) -> anyhow::Result<C> {
    use anyhow::Context;
    let target = || redact_url_for(url, database);
    match tokio::time::timeout(deadline, C::connect_with(opts)).await {
        Ok(opened) => opened.with_context(|| format!("connecting to {}", target())),
        Err(_) => anyhow::bail!(
            "timed out after {}s connecting to {}",
            deadline.as_secs(),
            target()
        ),
    }
}

#[derive(Debug, Default, Clone)]
pub struct QueryResult {
    /// (column name, declared type)
    pub columns: Vec<(String, String)>,
    pub rows: Vec<Vec<String>>,
    /// True when the row count or byte budget stopped us short of the full result.
    pub truncated: bool,
    /// Zero-based (row, column) pairs of retained cells cut by a size limit.
    pub truncated_cells: Vec<(usize, usize)>,
    /// true when the caller cancelled mid-stream
    pub cancelled: bool,
    /// why a cancel could not be confirmed, when it could not. The statement
    /// may still be running server-side, which the user has to be told: a
    /// missing privilege looks exactly like a successful cancel from here.
    pub cancel_error: Option<String>,
    /// Per row, the columns whose value is SQL NULL. The cell itself reads
    /// `NULL` for the grid, which is what a person wants to see — and is
    /// also exactly what the *text* `NULL` reads, so anything that hands
    /// rows to a program has to ask here instead. Empty for a row with no
    /// NULLs, which costs nothing; rows built without it have none.
    pub nulls: Vec<Vec<usize>>,
    /// `(row, column)` of each value adit could not read: a type it does
    /// not know, or one value of a known type it cannot represent, such as
    /// a timestamp outside the supported range. Per cell, so one bad value does not
    /// take the readable rows of its column with it. The cells are empty
    /// rather than a placeholder that reads as data, are null in JSON, and
    /// a caveat names the column with the cast that fixes it. Apart from
    /// `nulls`, which means SQL NULL and nothing else.
    pub unreadable: Vec<(usize, usize)>,
    /// `(row, column)` of each value that held bytes which are not UTF-8,
    /// shown with U+FFFD in their place: a `ClickHouse` `String` may hold
    /// any bytes. The text is kept, since the rest of it is the value, and
    /// a caveat says so, since a replaced byte reads as data.
    pub not_text: Vec<(usize, usize)>,
}

impl QueryResult {
    /// Metadata is used to reconstruct SQL. Check for loss before projecting away any fields.
    pub fn check_metadata(&self, kind: &str) -> Result<()> {
        anyhow::ensure!(
            !self.truncated
                && !self.cancelled
                && self.truncated_cells.is_empty()
                && self.unreadable.is_empty()
                && self.not_text.is_empty(),
            "{kind} metadata is incomplete"
        );
        Ok(())
    }

    /// Display text cannot recover an identifier after conversion lost bytes.
    fn damaged_identifiers(&self, columns: std::ops::Range<usize>) -> Vec<bool> {
        let mut damaged: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                row.len() < columns.end || columns.clone().any(|col| self.is_null(i, col))
            })
            .collect();
        for &(row, col) in self
            .truncated_cells
            .iter()
            .chain(&self.unreadable)
            .chain(&self.not_text)
        {
            if row < damaged.len() && columns.contains(&col) {
                damaged[row] = true;
            }
        }
        damaged
    }

    fn check_identifier(&self, col: usize, kind: &str) -> Result<()> {
        anyhow::ensure!(
            !self.damaged_identifiers(col..col + 1).contains(&true),
            "{kind} metadata is incomplete"
        );
        Ok(())
    }

    fn database_names(self, col: usize) -> Result<Vec<String>> {
        self.check_identifier(col, "database")?;
        Ok(self
            .rows
            .into_iter()
            .filter_map(|row| row.into_iter().nth(col))
            .collect())
    }

    /// Add a row and the columns of it that are NULL, keeping the two in
    /// step. The only way the engines add a row, so they cannot drift.
    pub fn push_row(&mut self, cells: Vec<String>, nulls: Vec<usize>) {
        self.nulls.resize_with(self.rows.len(), Vec::new);
        self.rows.push(cells);
        self.nulls.push(nulls);
    }

    /// Record that `col` of the row about to be pushed could not be read.
    pub fn mark_unreadable(&mut self, col: usize) {
        self.unreadable.push((self.rows.len(), col));
    }

    /// The columns with a value adit could not read, and how many, in
    /// column order. Marks on a row the budget then refused are not
    /// counted: that row is not in the result.
    pub fn unreadable_columns(&self) -> Vec<(usize, usize)> {
        self.per_column(&self.unreadable)
    }

    /// Record that `col` of the row about to be pushed held bytes that are
    /// not text.
    pub fn mark_not_text(&mut self, col: usize) {
        self.not_text.push((self.rows.len(), col));
    }

    /// The columns with a value whose bytes were not all text, and how
    /// many, counted as `unreadable_columns` counts.
    pub fn not_text_columns(&self) -> Vec<(usize, usize)> {
        self.per_column(&self.not_text)
    }

    fn per_column(&self, marks: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        for &(row, col) in marks {
            if row >= self.rows.len() {
                continue;
            }
            match out.iter_mut().find(|(c, _)| *c == col) {
                Some((_, n)) => *n += 1,
                None => out.push((col, 1)),
            }
        }
        out.sort_unstable();
        out
    }

    /// Whether `row`, `col` is SQL NULL, as opposed to a value that reads
    /// `NULL`.
    pub fn is_null(&self, row: usize, col: usize) -> bool {
        self.nulls.get(row).is_some_and(|n| n.contains(&col))
    }
}

/// What an engine can and cannot do, so the UI never branches on engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// postgres has database → schema → table; the others have two levels
    pub has_schemas: bool,
    /// whether a running query can be stopped inside the database engine
    pub can_cancel: bool,
}

/// What a listed name is. The tree marks anything that is not a plain
/// table, because a view and a table read the same until one of them is
/// slow, empty, or refuses an `UPDATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    #[default]
    Table,
    View,
    MaterializedView,
    /// a foreign table: the rows live on another server
    Foreign,
    /// a Postgres partitioned table. Its partitions are not listed — on a
    /// table partitioned by month they were most of the tree — so the
    /// count is all that says they exist.
    Partitioned {
        parts: u32,
    },
}

impl Kind {
    /// From the normalised spelling every engine's listing query emits.
    /// Anything unrecognised is a table, which is the claim that promises
    /// least.
    fn parse(kind: &str, parts: Option<&str>) -> Self {
        match kind {
            "view" => Kind::View,
            "mview" => Kind::MaterializedView,
            "foreign" => Kind::Foreign,
            "partitioned" => Kind::Partitioned {
                parts: parts.and_then(|p| p.parse().ok()).unwrap_or(0),
            },
            _ => Kind::Table,
        }
    }

    /// The short tag drawn beside the name, or `None` for a plain table.
    /// Short because the tree pane is narrow and names already fill it.
    pub fn tag(self) -> Option<String> {
        match self {
            Kind::Table => None,
            Kind::View => Some("view".into()),
            Kind::MaterializedView => Some("mview".into()),
            Kind::Foreign => Some("foreign".into()),
            Kind::Partitioned { parts: 1 } => Some("1 part".into()),
            Kind::Partitioned { parts } => Some(format!("{parts} parts")),
        }
    }
}

/// A name the catalog lists, and what kind of thing it is.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Relation {
    pub name: String,
    pub kind: Kind,
    /// Whether this role may `SELECT` from it, as far as the engine can say
    /// cheaply. Postgres lists names regardless of privilege, so a table
    /// you cannot read looked like any other until the query failed.
    /// Engines that cannot answer in the same query say `true`: this is a
    /// hint drawn in the tree, never a guard, so it errs towards offering.
    pub readable: bool,
}

impl Relation {
    pub fn table(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: Kind::Table,
            readable: true,
        }
    }

    /// The tags drawn after the name, in the tree and the picker alike.
    pub fn tags(&self) -> Vec<String> {
        let mut out: Vec<String> = self.kind.tag().into_iter().collect();
        if !self.readable {
            out.push(NO_ACCESS.into());
        }
        out
    }
}

/// What an unreadable relation or schema is tagged with.
pub const NO_ACCESS: &str = "no access";

/// A Postgres schema, and whether this role holds `USAGE` on it. Without
/// it nothing inside can be read, whatever the tables' own grants say.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Schema {
    pub name: String,
    pub readable: bool,
}

impl From<&str> for Schema {
    fn from(name: &str) -> Self {
        Self {
            name: name.into(),
            readable: true,
        }
    }
}

/// A privilege cell, as the listing queries spell it. Anything but an
/// explicit `false` reads as allowed, for the reason `Relation::readable`
/// gives.
fn allowed(cell: Option<&String>) -> bool {
    cell.is_none_or(|c| c != "false")
}

/// Rows of `(name, usage)` from a schema listing.
pub(crate) fn schemas(r: QueryResult) -> Vec<Schema> {
    r.rows
        .into_iter()
        .filter_map(|row| {
            Some(Schema {
                name: row.first()?.clone(),
                readable: allowed(row.get(1)),
            })
        })
        .collect()
}

/// A bare name is a plain table, the claim that promises least.
impl From<&str> for Relation {
    fn from(name: &str) -> Self {
        Self::table(name)
    }
}

/// Keep intact entries and report omissions just like a capped listing.
fn listing<T>(
    r: QueryResult,
    identifiers: usize,
    parse: impl Fn(&[String]) -> Option<T>,
) -> (Vec<T>, bool) {
    let damaged = r.damaged_identifiers(0..identifiers);
    let incomplete = r.truncated || r.cancelled || damaged.contains(&true);
    let rows = r
        .rows
        .into_iter()
        .zip(damaged)
        .filter_map(|(row, bad)| if bad { None } else { parse(&row) })
        .collect();
    (rows, incomplete)
}

pub(crate) fn relations(r: QueryResult) -> (Vec<Relation>, bool) {
    listing(r, 1, relation)
}

fn relation(cells: &[String]) -> Option<Relation> {
    let name = cells.first()?.clone();
    let kind = Kind::parse(cells.get(1)?, cells.get(2).map(String::as_str));
    Some(Relation {
        name,
        kind,
        readable: allowed(cells.get(3)),
    })
}

/// The index query returns the qualifier before the relation.
pub(crate) fn qualified(r: QueryResult) -> (Vec<(String, Relation)>, bool) {
    listing(r, 2, |row| {
        Some((row.first()?.clone(), relation(row.get(1..)?)?))
    })
}

pub(crate) fn render_cell(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "NULL".to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Statements in order, sharing a connection where supported. See `Db::session`.
pub struct Session<'a> {
    db: &'a Db,
    state: SessionState,
    deadline: Duration,
}

pub(super) struct SessionState {
    pinned: Pinned,
    lost: Option<String>,
}

enum Pinned {
    Postgres(sqlx::pool::PoolConnection<sqlx::Postgres>, Option<i32>),
    MySql(sqlx::pool::PoolConnection<sqlx::MySql>, u64),
    Sqlite(sqlx::pool::PoolConnection<sqlx::Sqlite>),
    Nothing,
}

impl Session<'_> {
    /// Each statement's deadline, `QUERY_TIMEOUT` unless set: a check that
    /// times one out need not wait half a minute for it.
    #[must_use]
    pub fn with_deadline(self, deadline: Duration) -> Self {
        Self { deadline, ..self }
    }

    /// Set the client deadline and the server's default for this SQL session.
    pub async fn with_statement_timeout(mut self, deadline: Duration) -> Result<Self> {
        use anyhow::Context;
        if deadline != QUERY_TIMEOUT {
            tokio::time::timeout(QUERY_TIMEOUT, async {
                match (self.db, &mut self.state.pinned) {
                    (Db::Postgres(_), Pinned::Postgres(conn, Some(_))) => {
                        sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                            .bind(deadline.as_millis().to_string())
                            .execute(&mut **conn)
                            .await?;
                    }
                    (Db::MySql(mysql), Pinned::MySql(conn, _)) => {
                        mysql.set_statement_timeout(conn, deadline).await?;
                    }
                    _ => {}
                }
                anyhow::Ok(())
            })
            .await
            .context("timed out configuring the statement deadline")??;
        }
        Ok(self.with_deadline(deadline))
    }

    pub async fn query_cancellable(
        &mut self,
        sql: &str,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<QueryResult> {
        self.state
            .query(self.db, sql, id, cancel, self.deadline)
            .await
    }

    /// `sql` on the session's connection.
    ///
    /// A failure that is not the server's own answer — a timeout, a
    /// dropped socket — leaves the connection in a state nobody knows: a
    /// statement may still be running on it, or a result half read. So it
    /// is closed, and every statement after is not run at all, as
    /// [`NotRun`]. Running them on a fresh connection instead would put
    /// the second half of a transaction outside it.
    pub async fn query(&mut self, sql: &str) -> Result<QueryResult> {
        self.query_cancellable(sql, &new_query_id(), &CancellationToken::new())
            .await
    }
}

impl SessionState {
    async fn open(db: &Db) -> Result<Self> {
        let pinned = match db {
            Db::Postgres(p) => {
                let mut c = p.acquire(QUERY_TIMEOUT).await?;
                let pid = if p.access().is_read_only() {
                    None // the backend is known only after BEGIN READ ONLY
                } else {
                    Some(
                        tokio::time::timeout(
                            QUERY_TIMEOUT,
                            p.prepare_backend(&mut c, QUERY_TIMEOUT),
                        )
                        .await??,
                    )
                };
                Pinned::Postgres(c, pid)
            }
            Db::MySql(m) => {
                let mut c = m.acquire(QUERY_TIMEOUT).await?;
                let id = sqlx::query_scalar("SELECT CONNECTION_ID()")
                    .fetch_one(&mut *c)
                    .await?;
                Pinned::MySql(c, id)
            }
            Db::Sqlite(s) => Pinned::Sqlite(s.acquire().await?),
            Db::ClickHouse(_) => Pinned::Nothing,
        };
        Ok(Self { pinned, lost: None })
    }

    async fn query(
        &mut self,
        db: &Db,
        sql: &str,
        id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        if let Some(why) = &self.lost {
            return Err(NotRun { why: why.clone() }.into());
        }
        if cancel.is_cancelled() {
            return Ok(QueryResult {
                cancelled: true,
                ..Default::default()
            });
        }
        let r = match (db, &mut self.pinned) {
            (Db::ClickHouse(ch), Pinned::Nothing) => {
                ch.query_with_statement_timeout(sql, id, cancel, deadline)
                    .await
            }
            (Db::Postgres(p), Pinned::Postgres(c, Some(pid))) if !p.access().is_read_only() => {
                p.run(
                    c,
                    postgres::PgStatement::Sql(sql),
                    id,
                    cancel,
                    StatementDeadline::new(deadline),
                    Some(*pid),
                )
                .await
            }
            (Db::Postgres(p), Pinned::Postgres(c, _)) => {
                p.query_on(c, sql, id, cancel, deadline).await
            }
            (Db::MySql(m), Pinned::MySql(c, conn_id)) if !m.access().is_read_only() => {
                m.run(
                    c,
                    sql,
                    id,
                    cancel,
                    StatementDeadline::new(deadline),
                    Some(*conn_id),
                )
                .await
            }
            (Db::MySql(m), Pinned::MySql(c, _)) => m.query_on(c, sql, id, cancel, deadline).await,
            (Db::Sqlite(s), Pinned::Sqlite(_)) => {
                // If this future is dropped, close the active connection and
                // refuse to resume the transaction on another one.
                let mut active = Self {
                    pinned: std::mem::replace(&mut self.pinned, Pinned::Nothing),
                    lost: None,
                };
                self.lost = Some("the SQLite statement was abandoned; start a new session".into());
                let Pinned::Sqlite(conn) = &mut active.pinned else {
                    unreachable!();
                };
                let result = s.query_on(conn, sql, cancel, deadline).await;
                self.pinned = std::mem::replace(&mut active.pinned, Pinned::Nothing);
                self.lost = None;
                result
            }
            (db, _) => db.query_cancellable(sql, id, cancel, deadline).await,
        };
        let uncertain = match &r {
            Err(e) if !error::server_answered(e) && !e.is::<clickhouse::UnsupportedFormat>() => {
                Some(ServerError::from_error(e).message)
            }
            Ok(r) if r.cancelled || r.cancel_error.is_some() => {
                Some("the statement was cancelled".into())
            }
            _ => None,
        };
        if let Some(why) = uncertain {
            self.lost = Some(if matches!(db, Db::ClickHouse(_)) {
                format!("the previous ClickHouse request has an unknown outcome ({why})")
            } else {
                format!(
                    "the SQL session was lost ({why}); its connection was closed and uncommitted \
                     work cannot be continued. Start a new session to continue"
                )
            });
            self.close();
        }
        r
    }

    fn close(&mut self) {
        // Never return user SQL's open transaction or locks to the catalog pool.
        match std::mem::replace(&mut self.pinned, Pinned::Nothing) {
            Pinned::Postgres(c, _) => drop(c.detach()),
            Pinned::MySql(c, _) => drop(c.detach()),
            Pinned::Sqlite(c) => drop(c.detach()),
            Pinned::Nothing => {}
        }
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        self.close();
    }
}

/// The set of engines is closed, so adding one will not compile until every
/// match below handles it.
pub enum Db {
    // boxed: the ClickHouse client is far larger than the sqlx pool handle,
    // and an unboxed variant would pad every Db to its size
    ClickHouse(Box<ClickHouseDb>),
    Postgres(PgDb),
    MySql(MySqlDb),
    Sqlite(SqliteDb),
}

/// The parts of a connection the config supplies separately from the URL.
///
/// A password belongs here and never in the URL: the config holds
/// references to credentials, never credential values, and a URL is a
/// value. Empty fields mean "whatever the URL already said", so a throwaway
/// `postgres://u:p@host/db` still works for the dev stack.
#[derive(Debug, Default, Clone, Copy)]
pub struct Creds<'a> {
    pub user: &'a str,
    pub password: &'a str,
    pub database: &'a str,
}

/// Never let a password reach an error message.
///
/// Three places a connection string carries one, and the first version of
/// this knew only the first — so the other two went out whole, in the
/// `connecting to …` line an agent then pasted into a task:
///
/// - the userinfo of a url
/// - a Go/`DataGrip` DSN, `user:pass@tcp(host)/db`, which has no `://` at all
/// - a `password=` (or `pass`, `pwd`, …) query parameter
///
/// The userinfo is taken to run to the *last* `@` in the whole string, not
/// to the first `?`, `/` or `(`: a password may hold any of those, and
/// stopping at one printed the rest. That over-redacts a url whose query
/// has an `@` in it, which is the right way round to be wrong.
pub fn redact_url(url: &str) -> String {
    let (head, rest) = match userinfo(url) {
        Some((start, at)) => (format!("{}…@", &url[..start]), &url[at + 1..]),
        None => (String::new(), url),
    };
    match rest.split_once('?') {
        Some((path, q)) => format!("{head}{path}?{}", redact_params(q)),
        None => format!("{head}{rest}"),
    }
}

/// [`redact_url`], naming `database` where the url names another.
///
/// The error for a second database read `connecting to …/adit_dev` — the
/// profile's own database — while the server's message beside it named the
/// one that was refused. Empty `database` is the url as it is.
pub fn redact_url_for(url: &str, database: &str) -> String {
    let shown = redact_url(url);
    if database.is_empty() {
        return shown;
    }
    let Some(scheme) = shown.find("://") else {
        return format!("{shown} (database {database})");
    };
    let start = scheme + 3;
    // the userinfo is already `…`, so the first `/` or `?` ends the host
    let host_end = shown[start..]
        .find(['/', '?'])
        .map_or(shown.len(), |i| start + i);
    let query = shown[host_end..]
        .find('?')
        .map_or("", |i| &shown[host_end + i..]);
    format!("{}/{database}{query}", &shown[..host_end])
}

/// Every credential value a connection string holds, for scrubbing error
/// text that came from somewhere other than `redact_url`: the userinfo and
/// the password in it, and secret query parameters, raw and
/// percent-decoded. The same span `redact_url` hides, so the two cannot
/// disagree about where a password ends.
pub fn url_secrets(url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let rest = match userinfo(url) {
        Some((start, at)) => {
            let info = &url[start..at];
            // the user alone is not a secret, but `user:password` is, and
            // so is the password after the first `:`
            if let Some((_, pw)) = info.split_once(':') {
                out.push(info.to_string());
                out.push(pw.to_string());
            }
            &url[at + 1..]
        }
        None => url,
    };
    let query = rest.split_once('?').map_or("", |(_, q)| q);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && is_secret_param(k)
        {
            out.push(v.to_string());
        }
    }
    let decoded: Vec<String> = out.iter().map(|s| percent_decode(s)).collect();
    out.extend(decoded);
    out.retain(|s| !s.is_empty());
    out.sort();
    out.dedup();
    out
}

/// The userinfo as `[start, at)`, `at` being the last `@` in the string:
/// after `scheme://`, or from the start (past a `jdbc:`) for a Go DSN.
fn userinfo(url: &str) -> Option<(usize, usize)> {
    let at = url.rfind('@')?;
    let start = match url.find("://") {
        Some(s) if s < at => s + 3,
        _ if url.starts_with("jdbc:") => 5,
        _ => 0,
    };
    Some((start, at))
}

fn is_secret_param(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "password" | "pass" | "pwd" | "passwd" | "sslpassword" | "secret" | "token"
    )
}

fn redact_params(query: &str) -> String {
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, _)) if is_secret_param(k) => format!("{k}=…"),
            _ => pair.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(u8::try_from(h * 16 + l).unwrap_or(b'?'));
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every secret a connection in this process has resolved.
///
/// `open` scrubs its own errors, but a connection's later errors — a
/// query, a catalog read, a pool reconnecting, a read-write `ClickHouse`
/// client that does no IO until its first query — are raised long after,
/// from code that never saw the profile. Kept here, the text funnel every
/// one of those passes through (`ServerError::from_error`) can scrub them
/// too. Never printed, never written anywhere: it lives as long as the
/// process and only ever shrinks text.
static KNOWN_SECRETS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Add to [`KNOWN_SECRETS`].
pub fn remember_secrets(secrets: &[String]) {
    if let Ok(mut known) = KNOWN_SECRETS.lock() {
        for s in secrets {
            if !s.is_empty() && !known.contains(s) {
                known.push(s.clone());
            }
        }
    }
}

/// `text` with every secret this process has resolved cut out.
pub fn scrub_known(text: &str) -> String {
    match KNOWN_SECRETS.lock() {
        Ok(known) => scrub(text, &known),
        // a poisoned lock is a panic elsewhere; err towards saying less
        Err(_) => "(error text withheld)".into(),
    }
}

/// `text` with every secret in it replaced by `…`.
///
/// The backstop behind `redact_url`: an error is text from sqlx, a server
/// or a TLS library, and none of those promise to leave a credential out.
/// Secrets shorter than four characters are left to the structural
/// redaction above — replacing every `ab` in a message garbles it for a
/// password nobody should have.
pub fn scrub(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    let mut long: Vec<&String> = secrets.iter().filter(|s| s.chars().count() >= 4).collect();
    // longest first, so a secret that contains another is replaced whole
    long.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for s in long {
        out = out.replace(s.as_str(), "…");
    }
    out
}

/// Every constructor below verifies a read-only guard before returning, which
/// is why they are all async and fallible even where connecting itself is not.
/// The alternative — a separate `verify` the caller is trusted to remember —
/// held for exactly as long as there was one call site: the UI draws its badge
/// from `access()`, so an unverified read-only `Db` would claim a protection
/// nobody established. The per-engine `connect` functions stay public and
/// unverified for `--readonly-check`, which needs to build that exact
/// connection on purpose.
impl Db {
    /// Dialect of this connection.
    pub fn backend(&self) -> crate::config::Backend {
        use crate::config::Backend;
        match self {
            Self::ClickHouse(_) => Backend::ClickHouse,
            Self::Postgres(_) => Backend::Postgres,
            Self::MySql(_) => Backend::MySql,
            Self::Sqlite(_) => Backend::Sqlite,
        }
    }

    pub async fn clickhouse(url: &str, creds: Creds<'_>, access: Access) -> Result<Self> {
        let db = ClickHouseDb::connect(url, creds, access)?;
        // the client does no IO until a query, so without one here a wrong
        // host, port or password opened fine and failed at the first query
        // instead — and "test connection" passed it. The read-only check is
        // a round trip already; a writable connection gets one of its own.
        if access.is_read_only() {
            db.verify_read_only().await?;
        } else {
            db.ping().await?;
        }
        Ok(Db::ClickHouse(Box::new(db)))
    }

    /// A read-write `ClickHouse` client that has asked the server nothing:
    /// for tests of what adit does with a `Db`, never of the database. Test
    /// builds only, so nothing real can open a connection unchecked.
    #[cfg(test)]
    pub(crate) fn clickhouse_offline() -> Self {
        Db::ClickHouse(Box::new(
            ClickHouseDb::connect("http://x", Creds::default(), Access::ReadWrite)
                .expect("building a ClickHouse client is offline"),
        ))
    }

    /// A Postgres client bound to `database` that has asked the server
    /// nothing, for tests of which connection adit picks.
    #[cfg(test)]
    pub(crate) fn postgres_offline(database: &str) -> Self {
        Db::Postgres(PgDb::offline(database))
    }

    pub async fn postgres(url: &str, creds: Creds<'_>, access: Access) -> Result<Self> {
        let db = PgDb::connect(url, creds, QUERY_TIMEOUT, access).await?;
        if access.is_read_only() {
            db.verify_read_only().await?;
        }
        Ok(Db::Postgres(db))
    }

    pub async fn mysql(url: &str, creds: Creds<'_>, access: Access) -> Result<Self> {
        let db = MySqlDb::connect(url, creds, QUERY_TIMEOUT, access).await?;
        if access.is_read_only() {
            db.verify_read_only().await?;
        }
        Ok(Db::MySql(db))
    }

    /// A file, not a server. `creds` is not taken: there is nowhere for a
    /// user or a password to go, and accepting them would imply otherwise.
    pub async fn sqlite(url: &str, access: Access) -> Result<Self> {
        let db = SqliteDb::connect(url, QUERY_TIMEOUT, access).await?;
        if access.is_read_only() {
            db.verify_read_only().await?;
        }
        Ok(Db::Sqlite(db))
    }

    /// Give the sockets back. A laptop that sleeps with several pools open
    /// wakes with several dead ones, so idle connections are closed rather
    /// than left to fail on next use.
    pub async fn close(&self) {
        match self {
            // HTTP: there is no session, and reqwest drops its own keep-alives
            Db::ClickHouse(_) => {}
            Db::Postgres(p) => p.close().await,
            Db::MySql(m) => m.close().await,
            Db::Sqlite(s) => s.close().await,
        }
    }

    pub fn access(&self) -> Access {
        match self {
            Db::ClickHouse(c) => c.access(),
            Db::Postgres(p) => p.access(),
            Db::MySql(m) => m.access(),
            Db::Sqlite(s) => s.access(),
        }
    }

    // ClickHouse and MySQL happen to agree today; keeping the arms apart
    // so they can diverge without restructuring
    #[allow(clippy::match_same_arms)]
    pub fn capabilities(&self) -> Capabilities {
        match self {
            Db::ClickHouse(_) => Capabilities {
                has_schemas: false,
                can_cancel: true,
            },
            Db::Postgres(_) => Capabilities {
                has_schemas: true,
                can_cancel: true,
            },
            Db::MySql(_) => Capabilities {
                has_schemas: false,
                can_cancel: true,
            },
            Db::Sqlite(_) => Capabilities {
                has_schemas: false,
                can_cancel: true,
            },
        }
    }

    pub async fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_cancellable(sql, "", &CancellationToken::new(), QUERY_TIMEOUT)
            .await
    }

    pub async fn query_cancellable(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        match self {
            Db::ClickHouse(c) => c.query_cancellable(sql, query_id, cancel, deadline).await,
            Db::Postgres(p) => p.query_cancellable(sql, query_id, cancel, deadline).await,
            Db::MySql(m) => m.query_cancellable(sql, query_id, cancel, deadline).await,
            Db::Sqlite(s) => s.query_cancellable(sql, query_id, cancel, deadline).await,
        }
    }

    /// One connection for several statements, so a transaction written
    /// across them holds. Each `query` checks a connection out of the pool
    /// afresh, and sqlx puts one back only after pinging it, on a task of
    /// its own — so the next statement usually gets the other one, and a
    /// `BEGIN; INSERT …; ROLLBACK` kept the insert. `ClickHouse` has no
    /// transactions and no connection to hold.
    pub async fn session(&self) -> Result<Session<'_>> {
        Ok(Session {
            db: self,
            state: SessionState::open(self).await?,
            deadline: QUERY_TIMEOUT,
        })
    }

    fn session_slot(&self) -> Option<&tokio::sync::Mutex<Option<SessionState>>> {
        if self.access().is_read_only() {
            return None;
        }
        match self {
            Db::Postgres(p) => Some(&p.session),
            Db::MySql(m) => Some(&m.session),
            Db::Sqlite(s) => Some(&s.session),
            Db::ClickHouse(_) => None,
        }
    }

    /// Writable TUI sessions survive switches and idle sweeps.
    pub fn keeps_session(&self) -> bool {
        self.session_slot().is_some()
    }

    pub fn session_status(&self) -> Option<&'static str> {
        let slot = self.session_slot()?;
        Some(
            if slot
                .try_lock()
                .is_ok_and(|s| s.as_ref().is_some_and(|s| s.lost.is_some()))
            {
                "session lost · reconnect"
            } else {
                "shared session"
            },
        )
    }

    /// The TUI's SQL connection; catalog operations continue to use the pool.
    pub async fn query_session_cancellable(
        &self,
        sql: &str,
        id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        let Some(slot) = self.session_slot() else {
            return self.query_cancellable(sql, id, cancel, deadline).await;
        };
        let end = tokio::time::Instant::now() + deadline;
        let mut held = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(QueryResult { cancelled: true, ..Default::default() }),
            r = tokio::time::timeout_at(end, slot.lock()) => r.map_err(|_| anyhow::anyhow!("timed out waiting for the shared SQL session"))?,
        };
        let session = match held.as_mut() {
            Some(s) => s,
            None => held.insert(tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(QueryResult { cancelled: true, ..Default::default() }),
                r = tokio::time::timeout_at(end, SessionState::open(self)) => {
                    r.map_err(|_| anyhow::anyhow!("timed out opening the SQL session"))??
                }
            }),
        };
        let remaining = end.saturating_duration_since(tokio::time::Instant::now());
        anyhow::ensure!(
            !remaining.is_zero(),
            "timed out before running the SQL statement"
        );
        session.query(self, sql, id, cancel, remaining).await
    }

    pub async fn kill(&self, query_id: &str) -> Result<()> {
        match self {
            Db::ClickHouse(c) => c.kill(query_id).await,
            Db::Postgres(p) => p.kill(query_id).await,
            Db::MySql(m) => m.kill(query_id).await,
            Db::Sqlite(s) => s.kill(query_id).await,
        }
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        match self {
            Db::ClickHouse(c) => c.databases().await,
            Db::Postgres(p) => p.databases().await,
            Db::MySql(m) => m.databases().await,
            Db::Sqlite(s) => s.databases().await,
        }
    }

    /// One table's columns, as a result grid.
    ///
    /// A `QueryResult` rather than a typed struct: it renders in the pane
    /// that already exists, scrolls and copies with the keys already bound,
    /// and cannot drift out of step with a second renderer. The five
    /// columns are the same on every engine — name, type, nullable, key,
    /// default — so no UI code branches on backend.
    pub async fn structure(&self, database: &str, table: &str) -> Result<QueryResult> {
        let columns = match self {
            Db::ClickHouse(c) => c.structure(database, table).await,
            Db::Postgres(p) => p.structure(database, table).await,
            Db::MySql(m) => m.structure(database, table).await,
            Db::Sqlite(s) => s.structure(database, table).await,
        }?;
        columns.check_identifier(0, "column")?;
        Ok(columns)
    }

    /// Stable identity of the resolved target, excluding passwords and raw DSNs.
    #[cfg(feature = "gui")]
    pub fn target_id(&self) -> String {
        match self {
            Self::Postgres(db) => {
                let opts = db.pool.connect_options();
                server_id(
                    b"postgres",
                    opts.get_host(),
                    opts.get_port(),
                    opts.get_socket(),
                    opts.get_username(),
                    db.database(),
                )
            }
            Self::MySql(db) => {
                let opts = db.pool.connect_options();
                server_id(
                    b"mysql",
                    opts.get_host(),
                    opts.get_port(),
                    opts.get_socket(),
                    opts.get_username(),
                    opts.get_database().unwrap_or_default(),
                )
            }
            Self::ClickHouse(db) => db.target.clone(),
            Self::Sqlite(db) => db.target.clone(),
        }
    }

    /// The database this connection is bound to.
    ///
    /// Only Postgres is bound: the other two can name any database in a
    /// query, which is why they have no schema level and no second
    /// connection to open.
    pub fn connected_database(&self) -> Option<&str> {
        match self {
            Db::Postgres(p) => Some(p.database()),
            Db::ClickHouse(_) | Db::MySql(_) | Db::Sqlite(_) => None,
        }
    }

    /// The schemas of the connected database, where the engine has them.
    pub async fn schemas(&self) -> Result<Vec<Schema>> {
        match self {
            Db::Postgres(p) => p.schemas().await,
            Db::ClickHouse(_) | Db::MySql(_) | Db::Sqlite(_) => Ok(Vec::new()),
        }
    }

    pub async fn tables(&self, database: &str) -> Result<Vec<Relation>> {
        self.tables_with_truncation(database)
            .await
            .map(|(rows, _)| rows)
    }

    pub async fn tables_with_truncation(&self, database: &str) -> Result<(Vec<Relation>, bool)> {
        match self {
            Db::ClickHouse(c) => c.tables(database).await,
            Db::Postgres(p) => p.tables(database).await,
            Db::MySql(m) => m.tables(database).await,
            Db::Sqlite(s) => s.tables(database).await,
        }
    }

    /// Indexes on one table, as `(name, columns, unique, kind)`.
    ///
    /// Four columns on every engine, each answering with its own truth —
    /// `kind` is a btree on Postgres, a sorting key on `ClickHouse`, a
    /// primary-key origin on SQLite. The view reports what the engine
    /// says rather than a normalised fiction, which is the rule
    /// `structure` already follows.
    pub async fn indexes(&self, database: &str, table: &str) -> Result<QueryResult> {
        match self {
            Db::ClickHouse(c) => c.indexes(database, table).await,
            Db::Postgres(p) => p.indexes(database, table).await,
            Db::MySql(m) => m.indexes(database, table).await,
            Db::Sqlite(s) => s.indexes(database, table).await,
        }
    }

    /// Every table the connection can see, as `(database, qualifier,
    /// name)` — the three parts `catalog::Node::Table` is keyed by.
    ///
    /// One round trip per connection, for the picker, rather than the
    /// lazy per-schema fetch the tree uses. On the two-level engines the
    /// database *is* the qualifier; on Postgres the qualifier is the
    /// schema and the database is whichever one this connection is bound
    /// to, since it cannot see the others.
    pub async fn all_tables(&self) -> Result<(Vec<(String, String, Relation)>, bool)> {
        let (pairs, truncated) = match self {
            Db::ClickHouse(c) => c.all_tables().await?,
            Db::Postgres(p) => p.all_tables().await?,
            Db::MySql(m) => m.all_tables().await?,
            Db::Sqlite(s) => s.all_tables().await?,
        };
        let bound = self.connected_database().map(ToOwned::to_owned);
        let rows = pairs
            .into_iter()
            .map(|(qualifier, name)| match &bound {
                // Postgres: the qualifier is a schema inside this database
                Some(db) if self.capabilities().has_schemas => (db.clone(), qualifier, name),
                // ClickHouse and MySQL: the qualifier is the database
                _ => (qualifier.clone(), qualifier, name),
            })
            .collect();
        Ok((rows, truncated))
    }

    /// Quote an identifier the way this engine expects.
    pub fn quote(&self, parts: &[&str]) -> String {
        match self {
            Db::ClickHouse(_) => parts
                .iter()
                .map(|p| format!("`{}`", p.replace('\\', "\\\\").replace('`', "``")))
                .collect::<Vec<_>>()
                .join("."),
            Db::Postgres(_) => parts
                .iter()
                .map(|p| format!("\"{}\"", p.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join("."),
            // SQLite quotes like Postgres
            Db::Sqlite(_) => parts
                .iter()
                .map(|p| format!("\"{}\"", p.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join("."),
            // MySQL uses backticks like ClickHouse
            Db::MySql(_) => parts
                .iter()
                .map(|p| format!("`{}`", p.replace('`', "``")))
                .collect::<Vec<_>>()
                .join("."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn deadline_fixtures() -> Result<[(Db, &'static str); 2]> {
        let pg = Db::postgres(
            "postgres://adit:adit@127.0.0.1:15432/adit_dev",
            Creds::default(),
            Access::ReadOnly,
        )
        .await?;
        let my = Db::mysql(
            "mysql://adit:adit@127.0.0.1:13306/adit_dev?ssl-mode=REQUIRED",
            Creds::default(),
            Access::ReadOnly,
        )
        .await?;
        Ok([(pg, "SELECT pg_sleep(0.8)"), (my, "SELECT SLEEP(0.8)")])
    }

    #[tokio::test]
    #[ignore = "requires the PostgreSQL and MySQL fixtures from mise run up"]
    async fn pooled_statement_cancel_during_checkout() -> Result<()> {
        for (db, _) in deadline_fixtures().await? {
            let mut occupied = Vec::new();
            for _ in 0..4 {
                occupied.push(db.session().await?);
            }
            let cancel = CancellationToken::new();
            let query = db.query_cancellable("SELECT 1", "waiting", &cancel, QUERY_TIMEOUT);
            tokio::pin!(query);
            tokio::select! {
                r = &mut query => panic!("finished with a full pool: {r:?}"),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            cancel.cancel();
            let out = tokio::time::timeout(Duration::from_secs(1), &mut query).await??;
            assert!(out.cancelled);
            drop(occupied);
            assert_eq!(db.query("SELECT 1").await?.rows[0][0], "1");
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the PostgreSQL and MySQL fixtures from mise run up"]
    async fn pooled_statement_checkout_reduces_execution_time() -> Result<()> {
        for (db, sql) in deadline_fixtures().await? {
            let mut occupied = Vec::new();
            for _ in 0..4 {
                occupied.push(db.session().await?);
            }
            let cancel = CancellationToken::new();
            let query = db.query_session_cancellable(sql, "late", &cancel, Duration::from_secs(1));
            let (result, ()) = tokio::join!(query, async {
                tokio::time::sleep(Duration::from_millis(550)).await;
                // Leave one more slot for the backend cancellation query.
                occupied.truncate(2);
            });
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("timed out after 1s"),
                "{error:#}"
            );
            assert_eq!(db.query("SELECT 1").await?.rows[0][0], "1");
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_session_setup_sends_no_sql_and_allows_retry() -> Result<()> {
        let path = std::env::temp_dir().join(format!("adit-setup-{}.db", std::process::id()));
        std::fs::File::create_new(&path)?;
        let db = Db::sqlite(path.to_str().unwrap(), Access::ReadWrite).await?;
        let mut occupied = Vec::new();
        for _ in 0..4 {
            occupied.push(db.session().await?);
        }
        let cancel = CancellationToken::new();
        let pending = db.query_session_cancellable(
            "CREATE TABLE must_not_exist (a int)",
            "setup",
            &cancel,
            Duration::from_secs(5),
        );
        tokio::pin!(pending);
        tokio::select! {
            r = &mut pending => panic!("setup finished with the pool full: {r:?}"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        cancel.cancel();
        let out = tokio::time::timeout(Duration::from_millis(300), &mut pending).await??;
        assert!(out.cancelled && out.cancel_error.is_none());
        assert!(db.session_slot().unwrap().lock().await.is_none());
        drop(occupied);
        let out = db
            .query_session_cancellable(
                "SELECT count(*) FROM sqlite_master WHERE name = 'must_not_exist'",
                "retry",
                &CancellationToken::new(),
                QUERY_TIMEOUT,
            )
            .await?;
        assert_eq!(out.rows[0][0], "0");
        db.close().await;
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn session_lock_and_open_share_one_deadline() -> Result<()> {
        let db = Db::sqlite("sqlite::memory:", Access::ReadWrite).await?;
        let mut occupied = Vec::new();
        for _ in 0..4 {
            occupied.push(db.session().await?);
        }
        let held = db.session_slot().unwrap().lock().await;
        let cancel = CancellationToken::new();
        let pending = db.query_session_cancellable(
            "SELECT 1",
            "deadline",
            &cancel,
            Duration::from_millis(500),
        );
        tokio::pin!(pending);
        let start = tokio::time::Instant::now();
        tokio::select! {
            r = &mut pending => panic!("setup finished with the slot locked: {r:?}"),
            () = tokio::time::sleep(Duration::from_millis(400)) => {}
        }
        drop(held);
        let error = tokio::time::timeout(Duration::from_millis(250), &mut pending)
            .await?
            .unwrap_err();
        assert!(error.to_string().contains("timed out opening"));
        assert!(start.elapsed() < Duration::from_millis(700));
        assert!(db.session_slot().unwrap().lock().await.is_none());
        drop(occupied);
        db.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn session_lock_and_execution_share_one_deadline() -> Result<()> {
        let db = Db::sqlite("sqlite::memory:", Access::ReadWrite).await?;
        let cancel = CancellationToken::new();
        db.query_session_cancellable("SELECT 1", "open", &cancel, QUERY_TIMEOUT)
            .await?;
        let held = db.session_slot().unwrap().lock().await;
        let pending = db.query_session_cancellable(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<5000000) \
             SELECT sum(i) FROM s",
            "deadline",
            &cancel,
            Duration::from_millis(500),
        );
        tokio::pin!(pending);
        tokio::select! {
            r = &mut pending => panic!("query finished with the slot locked: {r:?}"),
            () = tokio::time::sleep(Duration::from_millis(400)) => {}
        }
        drop(held);
        let error = tokio::time::timeout(Duration::from_millis(250), &mut pending)
            .await?
            .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        let error = db
            .query_session_cancellable("SELECT 1", "after", &cancel, QUERY_TIMEOUT)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<NotRun>().is_some());
        db.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn dropping_sqlite_execution_discards_the_writable_session() -> Result<()> {
        let path = std::env::temp_dir().join(format!("adit-drop-{}.db", std::process::id()));
        std::fs::File::create_new(&path)?;
        let db = Db::sqlite(path.to_str().unwrap(), Access::ReadWrite).await?;
        let cancel = CancellationToken::new();
        let run = |sql| db.query_session_cancellable(sql, "", &cancel, QUERY_TIMEOUT);
        run("CREATE TABLE probe (value int)").await?;
        run("BEGIN").await?;
        run("INSERT INTO probe VALUES (1)").await?;

        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                run(
                    "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<50000000)
                     SELECT sum(i) FROM s"
                )
            )
            .await
            .is_err()
        );
        assert!(run("COMMIT").await.unwrap_err().is::<NotRun>());
        // A new connection can write promptly once the old transaction rolls back.
        tokio::time::timeout(
            Duration::from_secs(1),
            db.query("INSERT INTO probe VALUES (2)"),
        )
        .await??;
        assert_eq!(db.query("SELECT value FROM probe").await?.rows, [["2"]]);
        db.close().await;
        std::fs::remove_file(path)?;
        Ok(())
    }

    /// `kill` finds a query by its id only while it runs: afterwards the
    /// pid may serve someone else's query, and cancelling it would stop
    /// that instead.
    #[test]
    fn a_running_query_is_found_by_its_id_until_it_returns() {
        let running = InFlight::new();
        {
            let _held = running.hold("q1", 42);
            let _anonymous = running.hold("", 7);
            assert_eq!(running.get("q1"), Some(42));
            assert_eq!(running.get(""), None, "an empty id is never asked for");
        }
        assert_eq!(running.get("q1"), None, "kept after it returned");
    }

    /// Capped before it is built, and marked as cut so the caveat fires.
    #[test]
    fn hex_is_capped_before_it_is_built() {
        assert_eq!(hex_capped(&[0xde, 0xad], 10), "0xDEAD");
        assert_eq!(hex_capped(&[1, 2, 3], 2), format!("0x0102{ELIDED}"));
        let big = vec![0_u8; CELL_CAP];
        assert!(hex(&big).len() <= CELL_CAP + ELIDED.len());
    }

    #[tokio::test]
    async fn identifiers_are_quoted_per_engine() {
        let ch = Db::clickhouse_offline();
        assert_eq!(ch.quote(&["db", "tbl"]), "`db`.`tbl`");
        assert_eq!(ch.quote(&["we`ird"]), "`we``ird`");
    }

    fn rows(cells: &[&[&str]]) -> QueryResult {
        QueryResult {
            rows: cells
                .iter()
                .map(|r| r.iter().map(|c| (*c).to_string()).collect())
                .collect(),
            ..QueryResult::default()
        }
    }

    #[test]
    fn every_engine_spelling_becomes_a_kind() {
        let (got, truncated) = relations(rows(&[
            &["orders", "table", "0"],
            &["recent", "view"],
            &["counts", "mview"],
            &["remote", "foreign"],
            &["events", "partitioned", "12"],
            &["odd", "something new"],
            &["short"],
        ]));
        assert!(!truncated);
        let kinds: Vec<(&str, Kind)> = got.iter().map(|r| (r.name.as_str(), r.kind)).collect();
        assert_eq!(
            kinds,
            [
                ("orders", Kind::Table),
                ("recent", Kind::View),
                ("counts", Kind::MaterializedView),
                ("remote", Kind::Foreign),
                ("events", Kind::Partitioned { parts: 12 }),
                // unknown is a table: the claim that promises least
                ("odd", Kind::Table),
            ],
            "a row with no kind is dropped rather than guessed at"
        );
    }

    /// Only an explicit `false` closes a row: a hint drawn in the tree
    /// errs towards offering, and engines that cannot say send nothing.
    #[test]
    fn a_privilege_is_closed_only_when_the_server_says_false() {
        let (got, _) = relations(rows(&[
            &["mine", "table", "0", "true"],
            &["theirs", "table", "0", "false"],
            &["unknown", "view"],
        ]));
        let open: Vec<(&str, bool)> = got.iter().map(|r| (r.name.as_str(), r.readable)).collect();
        assert_eq!(open, [("mine", true), ("theirs", false), ("unknown", true)]);
        assert_eq!(got[1].tags(), ["no access"]);

        let s = schemas(rows(&[&["public", "true"], &["audit", "false"], &["old"]]));
        assert_eq!(
            s.iter()
                .map(|s| (s.name.as_str(), s.readable))
                .collect::<Vec<_>>(),
            [("public", true), ("audit", false), ("old", true)]
        );
    }

    #[test]
    fn a_plain_table_has_no_tag_and_the_rest_are_short() {
        assert_eq!(Kind::Table.tag(), None);
        assert_eq!(Kind::View.tag().as_deref(), Some("view"));
        assert_eq!(Kind::MaterializedView.tag().as_deref(), Some("mview"));
        assert_eq!(
            Kind::Partitioned { parts: 1 }.tag().as_deref(),
            Some("1 part")
        );
        assert_eq!(
            Kind::Partitioned { parts: 3 }.tag().as_deref(),
            Some("3 parts")
        );
    }

    #[test]
    fn damaged_identifiers_are_omitted_by_position() {
        let mut r = rows(&[
            &["cut", "orders", "table"],
            &["public", "cut", "view"],
            &["public", "", "table"],
            &["lossy", "orders", "table"],
            &["public", "NULL", "table"],
            &["NULL", ELIDED, "table"],
        ]);
        r.truncated_cells = vec![(0, 0), (1, 1)];
        r.unreadable = vec![(2, 1)];
        r.not_text = vec![(3, 0)];
        r.nulls.resize(5, vec![]);
        r.nulls[4].push(1);
        let (got, incomplete) = qualified(r);
        assert!(incomplete);
        assert_eq!(got, [("NULL".to_owned(), Relation::table(ELIDED))]);
    }

    #[test]
    fn only_identifier_cells_affect_name_conversion() {
        let mut dbs = rows(&[&["0", "main", "path"]]);
        dbs.truncated_cells = vec![(0, 2), (1, 1)];
        assert_eq!(dbs.clone().database_names(1).unwrap(), ["main"]);
        dbs.not_text.push((0, 1));
        assert!(dbs.database_names(1).is_err());

        let mut columns = rows(&[&["id", "int"]]);
        columns.unreadable.push((0, 0));
        assert!(columns.check_identifier(0, "column").is_err());
    }

    #[test]
    fn the_index_rows_keep_their_qualifier_and_their_cap() {
        let mut r = rows(&[
            &["public", "orders", "table"],
            &["public", "recent", "view"],
            &["x"],
        ]);
        r.truncated = true;
        let (got, truncated) = qualified(r);
        assert!(truncated, "a capped index must say so");
        assert_eq!(
            got,
            [
                ("public".to_string(), Relation::table("orders")),
                (
                    "public".to_string(),
                    Relation {
                        name: "recent".into(),
                        kind: Kind::View,
                        readable: true,
                    }
                ),
            ]
        );
    }

    #[tokio::test]
    async fn only_postgres_reports_schemas() {
        let ch = Db::clickhouse_offline();
        assert!(!ch.capabilities().has_schemas);
    }
}

#[cfg(test)]
mod backend_tests {
    use super::*;

    #[tokio::test]
    async fn identifier_quoting_differs_by_engine() {
        let ch = Db::clickhouse_offline();
        assert_eq!(ch.quote(&["db", "t"]), "`db`.`t`");
        // postgres and mysql are covered once a connection can be built
        // without a server; quoting itself is pure and shares these rules
    }

    #[test]
    fn credentials_never_appear_in_connection_errors() {
        assert_eq!(
            redact_url("mysql://user:hunter2@host:3306/db?ssl-mode=REQUIRED"),
            "mysql://…@host:3306/db?ssl-mode=REQUIRED"
        );
        assert!(!redact_url("postgres://u:secret@h/d").contains("secret"));
    }

    /// A second database is opened with the profile's url and another
    /// database on the options; the message names the one being opened.
    #[test]
    fn the_url_shown_names_the_database_being_opened() {
        let cases = [
            (
                "postgres://u:pw@h:5432/main",
                "other",
                "postgres://…@h:5432/other",
            ),
            (
                "postgres://u:pw@h/main?sslmode=require&password=x",
                "other",
                "postgres://…@h/other?sslmode=require&password=…",
            ),
            ("postgres://h:5432", "other", "postgres://h:5432/other"),
            ("mysql://h:3306/main", "", "mysql://h:3306/main"),
            (
                "host=h dbname=main",
                "other",
                "host=h dbname=main (database other)",
            ),
        ];
        for (url, database, shown) in cases {
            let got = redact_url_for(url, database);
            assert_eq!(got, shown, "{url} with {database:?}");
            assert!(!got.contains("pw"), "{got}");
        }
    }

    /// The shapes the first version let through whole, each with the part
    /// that must survive so the message still says where it was going.
    #[test]
    fn every_shape_of_credential_is_redacted() {
        for (url, keeps) in [
            (
                "user:S3cretGo@tcp(db.example:3306)/x",
                "@tcp(db.example:3306)/x",
            ),
            (
                "jdbc:mysql://u:S3cretJdbc@h:3306/d",
                "jdbc:mysql://…@h:3306/d",
            ),
            (
                "postgres://u:S3cret@AtSign@h:5432/d",
                "postgres://…@h:5432/d",
            ),
            (
                "postgres://h/d?user=u&password=S3cretQ&sslmode=require",
                "user=u&password=…&sslmode=require",
            ),
            ("mysql://u:p%40S3cretPct@h/d", "mysql://…@h/d"),
            // a `?` or `(` inside the password must not end the search early
            ("postgres://u:S3c?ret@h/d", "postgres://…@h/d"),
            ("u:S3c(ret@tcp(h:3306)/d", "@tcp(h:3306)/d"),
            ("u:S3c?ret@tcp(h:3306)/d", "@tcp(h:3306)/d"),
        ] {
            let r = redact_url(url);
            assert!(!r.contains("S3cret"), "{url} -> {r}");
            assert!(r.contains(keeps), "{url} -> {r}, lost {keeps:?}");
        }
        // and nothing to hide is left alone
        assert_eq!(
            redact_url("postgres://h:5432/d?sslmode=require"),
            "postgres://h:5432/d?sslmode=require"
        );
        assert_eq!(redact_url("/data/app.db"), "/data/app.db");
    }

    #[test]
    fn a_secret_is_scrubbed_wherever_the_text_came_from() {
        let secrets = url_secrets("mysql://u:p%40ss-word@h/d?pwd=t0ken-xyz");
        for want in ["p%40ss-word", "p@ss-word", "t0ken-xyz"] {
            assert!(
                secrets.iter().any(|s| s == want),
                "{want} not in {secrets:?}"
            );
        }
        assert!(!secrets.iter().any(|s| s == "u"), "a user is not a secret");
        let text = "access denied for p@ss-word (also t0ken-xyz)";
        assert_eq!(scrub(text, &secrets), "access denied for … (also …)");
        assert_eq!(
            scrub("port 3306", &["33".into()]),
            "port 3306",
            "too short to scrub"
        );
    }
}

#[cfg(test)]
mod null_tests {
    use super::*;

    /// Rows added without null information (fixtures, older paths) must
    /// not shift which later row a NULL belongs to.
    #[test]
    fn nulls_stay_with_their_row() {
        let mut r = QueryResult::default();
        r.rows.push(vec!["a".into()]);
        r.push_row(vec!["NULL".into(), "NULL".into()], vec![0]);
        assert!(!r.is_null(0, 0), "a row added without nulls has none");
        assert!(r.is_null(1, 0), "the SQL NULL");
        assert!(!r.is_null(1, 1), "the text NULL");
        assert!(!r.is_null(9, 0), "past the end is not null");
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn row(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn an_ordinary_row_passes_through_unchanged() {
        let mut b = Budget::default();
        let mut out = QueryResult::default();
        let mut r = row(&["1", "alpha", "NULL"]);
        assert!(b.accept(&mut r, &mut out));
        assert_eq!(r, ["1", "alpha", "NULL"]);
        assert_eq!(out.truncated_cells, [] as [(usize, usize); 0]);
    }

    /// `torture` carries a five-thousand-character cell; a wide table of
    /// those would retain gigabytes behind a row count that looks harmless.
    #[test]
    fn an_oversized_cell_is_cut_and_says_so() {
        let mut b = Budget::default();
        let mut out = QueryResult::default();
        out.push_row(row(&["1"]), Vec::new());
        let mut r = vec![
            "x".repeat(CELL_CAP),
            "x".repeat(CELL_CAP + 1),
            hex(&vec![0xab; (CELL_CAP - 2) / 2 + 1]),
            format!("literal{ELIDED}"),
        ];
        assert!(b.accept(&mut r, &mut out));
        assert_eq!(out.truncated_cells, [(1, 1), (1, 2)]);
        assert_eq!(r[0].len(), CELL_CAP);
        assert!(r[1].ends_with(ELIDED), "the cut is invisible");
        assert_eq!(r[2].len(), CELL_CAP + ELIDED.len());
        assert_eq!(r[3], format!("literal{ELIDED}"));
    }

    /// Cutting mid-codepoint would panic or produce mojibake.
    #[test]
    fn a_cut_lands_on_a_character_boundary() {
        let mut b = Budget::default();
        let mut out = QueryResult::default();
        // one byte short of the cap, so the cut falls inside the next 3-byte char
        let mut s = "a".repeat(CELL_CAP - 1);
        s.push_str(&"日".repeat(10));
        let mut r = row(&[s.as_str()]);
        assert!(b.accept(&mut r, &mut out));
        assert!(r[0].ends_with(ELIDED));
        // the String is still valid utf8 by construction; assert the prefix survived
        assert!(r[0].starts_with("aaa"));
    }

    #[test]
    fn a_result_stops_growing_at_the_total_cap() {
        let mut b = Budget::default();
        let mut out = QueryResult::default();
        let big = "y".repeat(CELL_CAP);
        let mut taken = 0;
        for _ in 0..10_000 {
            let mut r = row(&[big.as_str()]);
            if !b.accept(&mut r, &mut out) {
                break;
            }
            taken += 1;
        }
        assert!(taken > 0, "nothing was accepted at all");
        assert!(
            taken <= TOTAL_BYTES_CAP / CELL_CAP + 1,
            "retained {taken} rows of {CELL_CAP} bytes, past the {TOTAL_BYTES_CAP} cap"
        );
    }

    #[test]
    fn a_single_enormous_row_is_bounded_too() {
        let mut b = Budget::default();
        let mut out = QueryResult::default();
        let cell = "z".repeat(CELL_CAP);
        let mut r: Vec<String> = (0..200).map(|_| cell.clone()).collect();
        assert!(b.accept(&mut r, &mut out));
        assert_eq!(out.truncated_cells.len(), 200 - ROW_BYTES_CAP / CELL_CAP);
        assert_eq!(out.truncated_cells[0], (0, ROW_BYTES_CAP / CELL_CAP));
        let total: usize = r.iter().map(String::len).sum();
        assert!(
            total <= ROW_BYTES_CAP + 200 * ELIDED.len(),
            "one row retained {total} bytes"
        );
    }
}

#[cfg(feature = "gui")]
fn target_id(parts: &[&[u8]]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.len().to_le_bytes());
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

#[cfg(feature = "gui")]
fn server_id(
    engine: &[u8],
    host: &str,
    port: u16,
    socket: Option<&std::path::PathBuf>,
    user: &str,
    database: &str,
) -> String {
    let socket = socket.map_or(&[][..], |p| p.as_os_str().as_encoded_bytes());
    target_id(&[
        engine,
        host.as_bytes(),
        &port.to_le_bytes(),
        socket,
        user.as_bytes(),
        database.as_bytes(),
    ])
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn resolved_targets_separate_servers_and_databases() {
    let key = |host, db| server_id(b"postgres", host, 5432, None, "reader", db);
    assert_ne!(key("one", "main"), key("two", "main"));
    assert_ne!(key("one", "main"), key("one", "other"));
    assert!(!key("one", "main").contains("reader"));
}

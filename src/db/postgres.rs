//! PostgreSQL over sqlx.
//!
//! Unlike `ClickHouse`, sqlx gives typed rows with runtime metadata, so
//! values are converted to text here rather than parsed out of a stream.

use super::access::{Access, PG_BEGIN_READ_ONLY};
use super::{PgPage, QueryResult, Relation, Schema, StatementDeadline, cancelled};
use anyhow::{Context, Result};
use sqlx::{
    AssertSqlSafe, Connection, Executor, PgConnection, Postgres, Row, SqlSafeStr, Statement,
    pool::PoolConnection, postgres::PgConnectOptions, postgres::PgPoolOptions, postgres::PgRow,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) enum PgStatement<'a> {
    Sql(&'a str),
    Page(&'a PgPage),
}

pub struct PgDb {
    pub(super) pool: sqlx::PgPool,
    access: Access,
    /// which database this connection is bound to, asked of the server
    /// rather than read off the URL — urls arrive from `url_command`, in
    /// JDBC and Go forms, and with `Creds.database` overriding them, so
    /// the server is the only source that is right in every case
    database: String,
    /// the backend serving each running query, for `kill`
    in_flight: super::InFlight<i32>,
    pub(super) session: tokio::sync::Mutex<Option<super::SessionState>>,
}

impl PgDb {
    pub async fn connect(
        url: &str,
        creds: super::Creds<'_>,
        deadline: Duration,
        access: Access,
    ) -> Result<Self> {
        // built from options rather than handed the url, so a password
        // resolved from gopass never has to be written into the config
        let mut opts: PgConnectOptions = super::dsn::strip_jdbc(url)
            .parse()
            .with_context(|| format!("parsing {}", super::redact_url(url)))?;
        if !creds.user.is_empty() {
            opts = opts.username(creds.user);
        }
        if !creds.password.is_empty() {
            opts = opts.password(creds.password);
        }
        if !creds.database.is_empty() {
            opts = opts.database(creds.database);
        }
        // Poolers can reject statement_timeout in the startup packet.
        // Use the same startup options for the probe and the pool.
        let mut first: PgConnection =
            super::first_connection(&opts, deadline, url, creds.database).await?;
        let database: String = tokio::time::timeout(
            deadline,
            sqlx::query_scalar("SELECT current_database()").fetch_one(&mut first),
        )
        .await
        .context("timed out asking for the current database")?
        .context("asking which database this connection is bound to")?;
        let _ = first.close().await;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(deadline)
            .connect_lazy_with(opts);
        Ok(Self {
            pool,
            access,
            database,
            in_flight: super::InFlight::new(),
            session: tokio::sync::Mutex::new(None),
        })
    }

    /// A client bound to `database` that has asked no server anything,
    /// and whose first query fails at once: nothing listens on port 1.
    #[cfg(test)]
    pub(crate) fn offline(database: &str) -> Self {
        let opts = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(1)
            .database(database);
        Self {
            pool: PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(2))
                .connect_lazy_with(opts),
            access: Access::ReadOnly,
            database: database.to_owned(),
            in_flight: super::InFlight::new(),
            session: tokio::sync::Mutex::new(None),
        }
    }

    /// Postgres cannot query across databases, so this is the only one
    /// this connection can reach.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Databases this role may actually open. `datallowconn` and the
    /// template flag are not enough: a restricted role sees rows it
    /// cannot connect to, and offering those is offering a failure.
    pub async fn databases_on_server(&self) -> Result<Vec<String>> {
        let r = self
            .query_cancellable(
                "SELECT datname FROM pg_database \
                 WHERE datallowconn AND NOT datistemplate \
                   AND has_database_privilege(datname, 'CONNECT') \
                 ORDER BY datname",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await?;
        r.database_names(0)
    }

    /// Schemas of the connected database, and whether this role may use
    /// each one. Asked in the same query, so knowing costs no round trip.
    pub async fn schemas(&self) -> Result<Vec<Schema>> {
        let r = self
            .query_cancellable(
                "SELECT nspname, has_schema_privilege(oid, 'USAGE')::text FROM pg_namespace \
                 WHERE nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' \
                 ORDER BY nspname",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await?;
        r.check_identifier(0, "schema")?;
        Ok(super::schemas(r))
    }

    pub fn access(&self) -> Access {
        self.access
    }

    pub async fn close(&self) {
        let mut session = self.session.lock().await;
        drop(session.take());
        self.pool.close().await;
    }

    /// Runs through the same guarded path the user's SQL takes, so it proves
    /// the guard rather than reading a setting on some other connection.
    pub async fn verify_read_only(&self) -> Result<()> {
        let r = self
            .query_cancellable(
                "SELECT current_setting('transaction_read_only')",
                "",
                &CancellationToken::new(),
                super::QUERY_TIMEOUT,
            )
            .await
            .context("checking that statements run read-only")?;
        let got = r
            .rows
            .first()
            .and_then(|c| c.first())
            .map_or("", String::as_str);
        anyhow::ensure!(
            got == "on",
            "statements run with transaction_read_only={got:?}; refusing to open a read-only connection"
        );
        Ok(())
    }

    pub async fn query_cancellable(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        self.pooled(PgStatement::Sql(sql), query_id, cancel, deadline)
            .await
    }

    async fn pooled(
        &self,
        statement: PgStatement<'_>,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        let budget = StatementDeadline::new(deadline);
        let Some(mut conn) = budget.setup(cancel, self.acquire(deadline)).await? else {
            return Ok(cancelled());
        };
        let result = self
            .execute(&mut conn, statement, query_id, cancel, budget)
            .await;
        if super::discard_connection(&result) {
            conn.close_on_drop();
        }
        result
    }

    /// A connection of the pool's own, for statements that must all run on
    /// one; see `Db::session`.
    pub async fn acquire(&self, deadline: Duration) -> Result<PoolConnection<Postgres>> {
        tokio::time::timeout(deadline, self.pool.acquire())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out after {}s acquiring a connection",
                    deadline.as_secs()
                )
            })?
            .context("acquiring a connection")
    }

    /// `sql` on `conn`, under this connection's access.
    pub async fn query_on(
        &self,
        conn: &mut PgConnection,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        self.execute(
            conn,
            PgStatement::Sql(sql),
            query_id,
            cancel,
            StatementDeadline::new(deadline),
        )
        .await
    }

    pub(super) async fn page(
        &self,
        page: &PgPage,
        id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        anyhow::ensure!(
            self.access.is_read_only(),
            "Browse requires read-only access"
        );
        self.pooled(PgStatement::Page(page), id, cancel, deadline)
            .await
    }

    async fn execute(
        &self,
        conn: &mut PgConnection,
        statement: PgStatement<'_>,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: StatementDeadline,
    ) -> Result<QueryResult> {
        if cancel.is_cancelled() {
            return Ok(cancelled());
        }

        if !self.access.is_read_only() {
            return self
                .run(conn, statement, query_id, cancel, deadline, None)
                .await;
        }

        let Some(mut tx) = deadline
            .setup(cancel, async {
                conn.begin_with(PG_BEGIN_READ_ONLY)
                    .await
                    .context("starting a read-only transaction")
            })
            .await?
        else {
            return Ok(cancelled());
        };
        let out = self
            .run(&mut tx, statement, query_id, cancel, deadline, None)
            .await;
        // nothing was written, so a failure to roll back is not worth
        // replacing the query's own error with; dropping tx queues one too
        let _ = tx.rollback().await;
        out
    }

    // A pooler can assign a different backend to each read-only transaction.
    // Keep its timeout local. A writable session sets its default once so
    // the user's SET and transaction control still work across statements.
    pub(super) async fn prepare_backend(
        &self,
        conn: &mut PgConnection,
        timeout: Duration,
    ) -> Result<i32> {
        sqlx::query_scalar(
            "SELECT pg_backend_pid(), pg_catalog.set_config('statement_timeout', $1, $2)",
        )
        .bind(timeout.as_millis().max(1).to_string())
        .bind(self.access.is_read_only())
        .fetch_one(conn)
        .await
        .context("reading backend pid and setting the statement timeout")
    }

    pub(super) async fn run(
        &self,
        conn: &mut PgConnection,
        statement: PgStatement<'_>,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: StatementDeadline,
        pid: Option<i32>,
    ) -> Result<QueryResult> {
        // Postgres identifies a query by the backend serving it, so the id
        // comes from this connection rather than from the caller. Under the
        // read-only guard this doubles as the first statement of the
        // transaction, which is what freezes its access mode: after it,
        // SET TRANSACTION READ WRITE is refused.
        let pid = if let Some(id) = pid {
            id
        } else {
            let Some(id) = deadline
                .setup(cancel, self.prepare_backend(conn, deadline.limit))
                .await?
            else {
                return Ok(cancelled());
            };
            id
        };
        deadline.check()?;
        // until this returns, `kill` can stop it from outside
        let _held = self.in_flight.hold(query_id, pid);

        let (sql, query) = match statement {
            PgStatement::Sql(sql) => (sql, sqlx::query(AssertSqlSafe(sql.to_owned()))),
            PgStatement::Page(page) => (
                page.sql(),
                sqlx::query_with(AssertSqlSafe(page.sql().to_owned()), page.arguments.clone()),
            ),
        };
        let mut rows = query.fetch(&mut *conn);
        let read = async {
            let taken =
                super::take_rows(&mut rows, |r, i, _| cell_to_string(r, i), is_null).await?;
            if taken.more {
                self.finish_unread(pid, &mut rows).await?;
            }
            anyhow::Ok(taken)
        };
        let taken = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let cancel_error = self.cancel_backend(pid).await;
                return Ok(QueryResult { cancelled: true, cancel_error, ..Default::default() });
            }
            r = tokio::time::timeout_at(deadline.end, read) => {
                let Ok(taken) = r else {
                    // a timeout leaves the statement running server-side
                    let why = self.cancel_backend(pid).await;
                    anyhow::bail!(
                        "timed out after {}s{}",
                        deadline.limit.as_secs(),
                        why.map_or_else(String::new, |w| format!("; {w}"))
                    )
                };
                taken?
            },
        };
        drop(rows);

        let mut out = taken.out;
        if !taken.saw_row {
            // no row to read them from, but the statement knows: sqlx
            // cached it when it ran, so preparing it again is a lookup, not
            // a round trip. Should that fail, an empty column list is the
            // old answer, not a reason to fail a query that succeeded.
            out.columns = (&mut *conn)
                .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
                .await
                .map_or_default(|s| super::columns_of(s.columns()));
        }
        Ok(out)
    }

    /// Rows the result will not keep are still coming. On a read-only
    /// connection nothing the statement does can be lost, so it is stopped
    /// and what was already sent is read away. On a writable one it is not:
    /// `INSERT … RETURNING` commits only when it finishes, and a cancel
    /// would roll back the write the grid had shown rows of. Read to the
    /// end, keeping none of it, as `fetch_all` used to and still keep.
    async fn finish_unread<S>(&self, pid: i32, rows: &mut S) -> Result<()>
    where
        S: futures::Stream<Item = Result<PgRow, sqlx::Error>> + Unpin,
    {
        if self.access.is_read_only() {
            let _ = self.cancel_backend(pid).await;
            // the end, or the cancel's own error: both mean it stopped
            let _ = super::drain(rows).await;
            return Ok(());
        }
        super::drain(rows).await.context("running query")
    }

    /// Cancel the query running under `query_id`, on its backend. One that
    /// has finished, or never started, has nothing left to stop.
    pub async fn kill(&self, query_id: &str) -> Result<()> {
        match self.in_flight.get(query_id) {
            Some(pid) => self
                .cancel_backend(pid)
                .await
                .map_or(Ok(()), |why| Err(anyhow::anyhow!(why))),
            None => Ok(()),
        }
    }

    /// On a second connection, because the first one is busy. Returns the
    /// reason rather than printing it: while the TUI owns the screen, a
    /// message written to stderr is lost, and an unconfirmed cancel is
    /// exactly what the user needs to see.
    async fn cancel_backend(&self, pid: i32) -> Option<String> {
        sqlx::query("SELECT pg_cancel_backend($1)")
            .bind(pid)
            .execute(&self.pool)
            .await
            .err()
            .map(|e| format!("could not cancel backend {pid}: {e}"))
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        self.databases_on_server().await
    }

    pub(super) async fn foreign_key_columns(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<QueryResult> {
        let escape = |name: &str| name.replace('\\', "\\\\").replace('\'', "''");
        let sql = format!(
            "SELECT ns.nspname, src.relname, c.conname, a.attname,
                    nt.nspname, dst.relname, b.attname
             FROM pg_catalog.pg_constraint c
             JOIN pg_catalog.pg_class src ON src.oid = c.conrelid
             JOIN pg_catalog.pg_namespace ns ON ns.oid = src.relnamespace
             JOIN pg_catalog.pg_class dst ON dst.oid = c.confrelid
             JOIN pg_catalog.pg_namespace nt ON nt.oid = dst.relnamespace
             CROSS JOIN LATERAL generate_subscripts(c.conkey, 1) AS pos(i)
             LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = src.oid AND a.attnum = c.conkey[i]
             LEFT JOIN pg_catalog.pg_attribute b ON b.attrelid = dst.oid AND b.attnum = c.confkey[i]
             WHERE c.contype = 'f' AND ns.nspname::text = E'{}' AND src.relname::text = E'{}'
             ORDER BY c.oid, i",
            escape(schema),
            escape(table)
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }

    /// Columns, types, nullability and key membership.
    ///
    /// The catalogs rather than `information_schema`: `format_type` gives
    /// the type as declared — `numeric(18,4)`, `text[]` — where
    /// `information_schema` flattens those to `numeric` and `ARRAY`, which
    /// is the detail someone opens this view to see.
    pub async fn structure(&self, schema: &str, table: &str) -> Result<QueryResult> {
        let sql = format!(
            "SELECT a.attname AS \"name\", \
             format_type(a.atttypid, a.atttypmod) AS \"type\", \
             CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END AS \"nullable\", \
             CASE WHEN c.contype = 'p' THEN 'PK' ELSE '' END AS \"key\", \
             COALESCE(pg_get_expr(d.adbin, d.adrelid), '') AS \"default\" \
             FROM pg_attribute a \
             JOIN pg_class t ON t.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             LEFT JOIN pg_attrdef d ON d.adrelid = t.oid AND d.adnum = a.attnum \
             LEFT JOIN pg_constraint c ON c.conrelid = t.oid \
               AND c.contype = 'p' AND a.attnum = ANY(c.conkey) \
             WHERE n.nspname = '{}' AND t.relname = '{}' \
               AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
            schema.replace('\'', "''"),
            table.replace('\'', "''")
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }

    /// Relations in one schema, with their kind.
    ///
    /// `pg_class` rather than `pg_tables`, which has two faults: it leaves
    /// out views, materialized views and foreign tables — which the other
    /// engines list — and it lists every partition as a table of its own,
    /// so a table partitioned by month buried the schema in
    /// `events_2026_01`… rows. Partitions are left out here and counted on
    /// their parent instead.
    pub async fn tables(&self, schema: &str) -> Result<(Vec<Relation>, bool)> {
        let sql = format!(
            "SELECT {RELATION} {FROM_RELATIONS} AND n.nspname = '{}' ORDER BY c.relname",
            schema.replace('\'', "''")
        );
        let res = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        Ok(super::relations(res))
    }

    /// Indexes on one table.
    ///
    /// `pg_index` rather than `pg_indexes`, because the view gives the
    /// `CREATE INDEX` text and what the pane wants is the parts: a name,
    /// the columns, whether it is unique, and what kind. Reconstructing
    /// those from DDL is parsing SQL to avoid asking a question.
    ///
    /// Each part comes from `pg_get_indexdef(index, n)`, which is the
    /// column name for a plain part and the expression for one like
    /// `lower(name)` — joining `indkey` to `pg_attribute` instead silently
    /// dropped those. `where` is a partial index's predicate: a unique index
    /// on `tx` that only holds after 2025 is not a unique index on `tx`, and
    /// reporting it as one is a wrong answer rather than a missing one.
    /// For the same reason `INCLUDE` columns are written as such after the
    /// key: `UNIQUE (a) INCLUDE (b)` is unique on `a`, not on both.
    pub async fn indexes(&self, schema: &str, table: &str) -> Result<QueryResult> {
        let sql = format!(
            "SELECT c.relname AS \"name\", \
             (SELECT string_agg(pg_get_indexdef(i.indexrelid, k, false), ', ' ORDER BY k) \
              FROM generate_series(1, i.indnkeyatts) AS k) \
             || COALESCE(' INCLUDE (' || \
                  (SELECT string_agg(pg_get_indexdef(i.indexrelid, k, false), ', ' ORDER BY k) \
                   FROM generate_series(i.indnkeyatts + 1, i.indnatts) AS k) || ')', '') \
               AS \"columns\", \
             CASE WHEN i.indisunique THEN 'yes' ELSE '' END AS \"unique\", \
             CASE WHEN i.indisprimary THEN 'primary key' ELSE am.amname END AS \"kind\", \
             COALESCE(pg_get_expr(i.indpred, i.indrelid, false), '') AS \"where\" \
             FROM pg_index i \
             JOIN pg_class c ON c.oid = i.indexrelid \
             JOIN pg_class t ON t.oid = i.indrelid \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             JOIN pg_am am ON am.oid = c.relam \
             WHERE n.nspname = '{}' AND t.relname = '{}' \
             ORDER BY i.indisprimary DESC, c.relname",
            schema.replace('\'', "''"),
            table.replace('\'', "''")
        );
        self.query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await
    }

    /// Every table this connection can see, for the picker.
    ///
    /// Only this database: Postgres cannot query across them, so the
    /// others are a different connection's index and belong to that
    /// connection's entry.
    ///
    /// The same relations as [`Self::tables`] and the same schemas as
    /// [`Self::schemas`], so the picker never offers what the tree does not
    /// list.
    pub async fn all_tables(&self) -> Result<(Vec<(String, Relation)>, bool)> {
        let sql = format!(
            "SELECT n.nspname, {RELATION} {FROM_RELATIONS} \
               AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
             ORDER BY n.nspname, c.relname"
        );
        let res = self
            .query_cancellable(&sql, "", &CancellationToken::new(), super::QUERY_TIMEOUT)
            .await?;
        Ok(super::qualified(res))
    }
}

/// `(name, kind, parts, readable)` for one relation, in the spelling
/// `db::Kind::parse` reads. `parts` counts direct partitions and means
/// nothing for anything but a partitioned table. `readable` is
/// `has_any_column_privilege` rather than `has_table_privilege`: a role
/// granted `SELECT` on some columns can still read those, and marking the
/// table as closed to it would be wrong.
const RELATION: &str = "c.relname, \
     CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'mview' \
       WHEN 'f' THEN 'foreign' WHEN 'p' THEN 'partitioned' ELSE 'table' END, \
     (SELECT count(*) FROM pg_inherits i WHERE i.inhparent = c.oid)::text, \
     has_any_column_privilege(c.oid, 'SELECT')::text";

/// Tables, views, materialized views and foreign tables — not indexes,
/// sequences or toast — and not partitions, which their parent counts.
const FROM_RELATIONS: &str = "FROM pg_class c \
     JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition";

/// Values become text without passing through `f64`; numerics keep their
/// exact decimal representation.
fn is_null(row: &PgRow, i: usize) -> bool {
    use sqlx::ValueRef;
    row.try_get_raw(i).is_ok_and(|v| v.is_null())
}

/// The cell's text, read from the column's declared type. `None` when
/// the type is one adit cannot read — the caller records that and says
/// so, rather than putting a placeholder where a value would go.
fn cell_to_string(row: &PgRow, i: usize) -> Option<String> {
    use sqlx::ValueRef;
    if is_null(row, i) {
        return Some("NULL".into());
    }
    let raw = row.try_get_raw(i).ok()?;
    let ty = raw.type_info().into_owned();
    let bytes = raw.as_bytes().ok()?;
    render(&ty, bytes)
}

/// The OID of the type a domain is built on, through any number of them,
/// so an array of a domain over `int` is numbers like one of `int`.
fn base_oid(ty: &sqlx::postgres::PgTypeInfo) -> u32 {
    match ty.kind() {
        sqlx::postgres::PgTypeKind::Domain(base) => base_oid(base),
        _ => ty.oid().map_or(0, |o| o.0),
    }
}

/// One value of `ty`, by its kind: a domain is its base type, an enum is
/// its label, and arrays and ranges are read element by element with the
/// element's own type.
fn render(ty: &sqlx::postgres::PgTypeInfo, bytes: &[u8]) -> Option<String> {
    use sqlx::TypeInfo;
    use sqlx::postgres::PgTypeKind;
    match ty.kind() {
        PgTypeKind::Domain(base) => render(base, bytes),
        PgTypeKind::Enum(_) => String::from_utf8(bytes.to_vec()).ok(),
        PgTypeKind::Array(elem) => {
            let oid = base_oid(elem);
            super::pg_text::array(bytes, &|b| render(elem, b), &|t| {
                super::pg_text::json_bare(oid, t)
            })
        }
        PgTypeKind::Range(elem) => super::pg_text::range(bytes, &|b| render(elem, b)),
        PgTypeKind::Simple | PgTypeKind::Pseudo | PgTypeKind::Composite(_) => {
            let oid = ty.oid()?.0;
            super::pg_text::scalar(oid, bytes).or_else(|| {
                // an extension's text type: its oid is not fixed, but its
                // name is, and its binary form is the text
                (ty.name() == "citext")
                    .then(|| String::from_utf8(bytes.to_vec()).ok())
                    .flatten()
            })
        }
    }
}

#[tokio::test]
#[ignore = "requires the PostgreSQL fixture from mise run up"]
async fn pooled_statement_timeout_stays_in_the_read_only_transaction() -> Result<()> {
    use super::{Creds, QUERY_TIMEOUT};

    let url = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
    let db = PgDb::connect(url, Creds::default(), QUERY_TIMEOUT, Access::ReadOnly).await?;
    let supplied: PgConnectOptions = url.parse()?;
    let unchanged = db.pool.connect_options().get_options() == supplied.get_options();
    assert!(unchanged, "Adit changed the PostgreSQL startup options");

    // Simulate a backend borrowed from a pooler with its own timeout.
    let mut conn = db.acquire(QUERY_TIMEOUT).await?;
    sqlx::query("SET statement_timeout = '17s'")
        .execute(&mut *conn)
        .await?;
    for timeout in [QUERY_TIMEOUT, Duration::from_secs(8)] {
        let result = db.query_on(
            &mut conn,
            "SELECT current_setting('statement_timeout'), current_setting('transaction_read_only')",
            "",
            &CancellationToken::new(),
            timeout,
        ).await?;
        assert_eq!(
            result.rows,
            [vec![format!("{}s", timeout.as_secs()), "on".to_owned()]]
        );
        let after: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *conn)
            .await?;
        assert_eq!(after, "17s");
    }
    Ok(())
}

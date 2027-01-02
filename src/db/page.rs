//! Server-side table pages. A single extra row tells us whether Next is useful.
use super::{Db, PgDb, QueryResult};
use anyhow::{Context as _, Result, ensure};
use sqlx::{Arguments, Encode, Postgres, Type, postgres::PgArguments};
use std::{
    fmt::{Debug, Write},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const PREVIEW_SIZE: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NextPage {
    More,
    End,
    Unknown,
}

pub(crate) struct Equality<'a> {
    pub column: &'a str,
    pub kind: &'a str,
    pub value: &'a str,
}

pub(crate) struct SortKey<'a> {
    pub column: &'a str,
    pub descending: bool,
}

pub(crate) struct PageRequest<'a> {
    pub database: &'a str,
    pub schema: &'a str,
    pub table: &'a str,
    pub filter: Option<Equality<'a>>,
    pub order: [Option<SortKey<'a>>; 2],
    pub offset: usize,
}

/// Only the adapter can prepare a page. SQL and arguments stay together
/// from the read-only check through execution and display.
#[derive(Clone)]
pub(crate) struct PgPage {
    database: String,
    sql: String,
    bindings: String,
    pub(super) arguments: PgArguments,
}

impl PgPage {
    fn new(database: &str) -> Self {
        Self {
            database: database.to_owned(),
            sql: String::new(),
            bindings: String::new(),
            arguments: PgArguments::default(),
        }
    }

    pub const SIZE: usize = 25;

    pub fn sql(&self) -> &str {
        &self.sql
    }

    pub fn bindings(&self) -> &str {
        &self.bindings
    }

    fn bind<'q, T>(&mut self, kind: Option<&str>, value: T) -> Result<String>
    where
        T: Encode<'q, Postgres> + Type<Postgres> + Debug,
    {
        let shown = format!("{value:?}");
        self.arguments
            .add(value)
            .map_err(anyhow::Error::from_boxed)?;
        let mut placeholder = String::new();
        self.arguments.format_placeholder(&mut placeholder)?;
        if let Some(kind) = kind {
            write!(self.bindings, " · {placeholder} ({kind}) = {shown}")?;
        } else {
            write!(self.bindings, "{placeholder} = {shown}")?;
        }
        Ok(placeholder)
    }

    fn equality(&mut self, filter: &Equality<'_>) -> Result<String> {
        let kind = Some(filter.kind);
        let value = filter.value;
        match filter.kind {
            "TEXT" | "VARCHAR" => self.bind(kind, value),
            "INT2" => self.bind(kind, value.parse::<i16>()?),
            "INT4" => self.bind(kind, value.parse::<i32>()?),
            "INT8" => self.bind(kind, value.parse::<i64>()?),
            "BOOL" => self.bind(kind, value.parse::<bool>()?),
            "UUID" => self.bind(kind, value.parse::<uuid::Uuid>()?),
            other => anyhow::bail!("Browse cannot filter {other} columns"),
        }
    }
}

pub(crate) struct PageResult {
    pub data: QueryResult,
    pub next: NextPage,
}

impl PageResult {
    pub fn new(mut data: QueryResult) -> Self {
        let next = data.retain_page(PgPage::SIZE);
        Self { data, next }
    }
}

impl Db {
    fn browse_postgres(&self, database: &str) -> Result<&PgDb> {
        match self {
            Self::Postgres(pg) if pg.database() == database && pg.access().is_read_only() => Ok(pg),
            _ => {
                anyhow::bail!("Browse requires a read-only PostgreSQL connection to this database")
            }
        }
    }

    pub(crate) fn prepare_page(&self, request: PageRequest<'_>) -> Result<PgPage> {
        self.browse_postgres(request.database)?;
        let [first, second] = &request.order;
        ensure!(
            second
                .as_ref()
                .is_none_or(|b| first.as_ref().is_some_and(|a| a.column != b.column)),
            "choose a first sort column and a distinct tie-breaker"
        );
        ensure!(
            request.offset == 0 || first.is_some(),
            "choose a server order before paging"
        );
        ensure!(
            request.offset.is_multiple_of(PgPage::SIZE),
            "invalid Browse page offset"
        );
        let mut page = PgPage::new(request.database);
        let offset = page.bind(None, i64::try_from(request.offset)?)?;
        let filter = match request.filter {
            Some(f) => Some((f.column, Some(page.equality(&f)?))),
            None => None,
        };
        page.sql = self.page_sql(
            [request.schema, request.table],
            filter,
            request
                .order
                .into_iter()
                .flatten()
                .map(|key| (key.column, key.descending)),
            PgPage::SIZE,
            &offset,
        );
        Ok(page)
    }

    pub(crate) async fn fetch_page(
        &self,
        page: &PgPage,
        id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<PageResult> {
        let pg = self.browse_postgres(&page.database)?;
        let data = pg.page(page, id, cancel, deadline).await?;
        Ok(PageResult::new(data))
    }

    /// PostgreSQL Browse binds the offset and optional equality value. An
    /// unfiltered desktop preview is also executable when copied into an editor.
    fn page_sql<'a>(
        &self,
        table: [&str; 2],
        filter: Option<(&str, Option<String>)>,
        order: impl Iterator<Item = (&'a str, bool)>,
        size: usize,
        offset: &str,
    ) -> String {
        let mut sql = format!("SELECT * FROM {}", self.quote(&table));
        if let Some((column, placeholder)) = filter {
            let _ = write!(sql, " WHERE {}", self.quote(&[column]));
            if let Some(value) = placeholder {
                let _ = write!(sql, " = {value}");
            } else {
                sql.push_str(" IS NULL");
            }
        }
        for (i, (column, desc)) in order.enumerate() {
            sql.push_str(if i == 0 { " ORDER BY " } else { ", " });
            sql.push_str(&self.quote(&[column]));
            sql.push_str(if desc { " DESC" } else { " ASC" });
        }
        let _ = write!(sql, " LIMIT {} OFFSET {offset}", size + 1);
        sql
    }
}

impl QueryResult {
    /// Remove just the suffix so retained cell coordinates never change.
    /// A retention limit can leave us without enough evidence for either answer.
    fn retain_page(&mut self, size: usize) -> NextPage {
        let more = if self.rows.len() > size {
            NextPage::More
        } else if self.truncated || self.cancelled || self.cancel_error.is_some() {
            NextPage::Unknown
        } else {
            NextPage::End
        };
        self.rows.truncate(size);
        self.nulls.truncate(self.rows.len());
        for marks in [
            &mut self.unreadable,
            &mut self.not_text,
            &mut self.truncated_cells,
        ] {
            marks.retain(|&(row, _)| row < self.rows.len());
        }
        more
    }
}

#[derive(Clone)]
struct PreviewFilter {
    column: String,
    placeholder: Option<String>,
    query: PgPage,
}

/// The desktop preview's table, ordering and bounds. Clone before requesting a
/// change so a failed fetch cannot alter the page currently on screen.
#[derive(Clone)]
pub struct TablePage {
    namespace: String,
    table: String,
    key: Option<Vec<String>>,
    filter: Option<std::sync::Arc<PreviewFilter>>,
    order: Option<(String, bool)>,
    offset: usize,
    visible: usize,
    more: NextPage,
}

impl TablePage {
    pub fn new(namespace: String, table: String) -> Self {
        Self {
            namespace,
            table,
            key: None,
            filter: None,
            order: None,
            offset: 0,
            visible: 0,
            more: NextPage::Unknown,
        }
    }

    /// Bind the original cell with its database type. A display placeholder
    /// for a failed decode must never become a SQL NULL predicate.
    pub fn filtered(&self, db: &Db, data: &QueryResult, cell: (usize, usize)) -> Result<Self> {
        let database = db
            .connected_database()
            .context("Filtering requires PostgreSQL")?;
        db.browse_postgres(database)?;
        let (row, col) = cell;
        let (column, kind) = data.columns.get(col).context("Missing column")?;
        let value = data
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .context("Missing value")?;
        ensure!(
            !data.unreadable.contains(&cell)
                && !data.truncated_cells.contains(&cell)
                && !data.not_text.contains(&cell),
            "Cannot filter by an incomplete value"
        );
        let mut query = PgPage::new(database);
        let placeholder = if data.is_null(row, col) {
            None
        } else {
            Some(query.equality(&Equality {
                column,
                kind,
                value,
            })?)
        };
        let mut page = self.cleared();
        page.filter = Some(std::sync::Arc::new(PreviewFilter {
            column: column.clone(),
            placeholder,
            query,
        }));
        Ok(page)
    }

    #[must_use]
    pub fn cleared(&self) -> Self {
        Self {
            filter: None,
            offset: 0,
            ..self.clone()
        }
    }

    pub fn filter_bindings(&self) -> Option<&str> {
        self.filter.as_ref().map(|f| f.query.bindings())
    }

    /// Use all declared key columns, including composite keys. A `ClickHouse`
    /// sorting key doesn't identify a row. Metadata may be unavailable on views.
    async fn primary_key(&self, db: &Db) -> Vec<String> {
        // The structure queries on server engines interpolate string literals.
        // Skip optional metadata if backslash interpretation depends on server settings.
        if matches!(db, Db::ClickHouse(_))
            || (!matches!(db, Db::Sqlite(_))
                && (self.namespace.contains('\\') || self.table.contains('\\')))
        {
            return vec![];
        }
        let Ok(columns) = db.structure(&self.namespace, &self.table).await else {
            return vec![];
        };
        if columns.check_metadata("column").is_err() {
            return vec![];
        }
        columns
            .rows
            .into_iter()
            .filter(|row| matches!(row.get(3).map(String::as_str), Some("PK" | "PRI")))
            .filter_map(|row| row.into_iter().next())
            .collect()
    }

    pub async fn sql(&mut self, db: &Db, cancel: &CancellationToken) -> anyhow::Result<String> {
        anyhow::ensure!(
            db.access().is_read_only(),
            "Table previews require read-only access"
        );
        if self.key.is_none() {
            self.key = Some(tokio::select! {
                biased;
                () = cancel.cancelled() => anyhow::bail!("Preview cancelled"),
                key = self.primary_key(db) => key,
            });
        }
        let order = self.order.iter().map(|(name, desc)| (name.as_str(), *desc));
        let ties = self
            .key
            .iter()
            .flatten()
            .filter(|name| self.direction(name).is_none())
            .map(|name| (name.as_str(), false));
        Ok(db.page_sql(
            [&self.namespace, &self.table],
            self.filter
                .as_ref()
                .map(|f| (f.column.as_str(), f.placeholder.clone())),
            order.chain(ties),
            PREVIEW_SIZE,
            &self.offset.to_string(),
        ))
    }

    /// Keep generated SQL and parameters together through execution.
    pub async fn fetch(
        &mut self,
        db: &Db,
        id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<(String, Result<QueryResult>)> {
        let sql = self.sql(db, cancel).await?;
        let result = if let Some(filter) = &self.filter {
            let pg = db.browse_postgres(&filter.query.database)?;
            let mut query = filter.query.clone();
            query.sql.clone_from(&sql);
            pg.page(&query, id, cancel, deadline).await
        } else {
            db.query_cancellable(&sql, id, cancel, deadline).await
        };
        Ok((sql, result))
    }

    pub fn retain_visible(&mut self, data: &mut QueryResult) {
        self.more = data.retain_page(PREVIEW_SIZE);
        self.visible = data.rows.len();
    }

    pub fn direction(&self, name: &str) -> Option<bool> {
        self.order
            .as_ref()
            .filter(|(key, _)| key == name)
            .map(|(_, desc)| *desc)
    }

    #[must_use]
    pub fn sorted(&self, name: &str) -> Self {
        let mut page = self.clone();
        page.offset = 0;
        page.order = match self.direction(name) {
            None => Some((name.to_owned(), false)),
            Some(false) => Some((name.to_owned(), true)),
            Some(true) => None,
        };
        page
    }

    pub fn previous(&self) -> Option<Self> {
        Some(Self {
            offset: self.offset.checked_sub(PREVIEW_SIZE)?,
            ..self.clone()
        })
    }

    pub fn next(&self) -> Option<Self> {
        if self.more != NextPage::More {
            return None;
        }
        Some(Self {
            offset: self.offset.checked_add(PREVIEW_SIZE)?,
            ..self.clone()
        })
    }

    pub fn range(&self) -> String {
        if self.visible == 0 {
            return "0 rows".into();
        }
        format!("Rows {}–{}", self.offset + 1, self.offset + self.visible)
    }

    pub fn hint(&self) -> &'static str {
        if self.more == NextPage::Unknown {
            "Next page unknown · Retention limit reached"
        } else if self.key.as_ref().is_some_and(|k| !k.is_empty()) {
            "Ordered with primary key · Live changes can shift rows"
        } else if self.order.is_some() {
            "Ties or live changes can shift rows"
        } else {
            "Unordered · Rows can move between pages"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Access, new_query_id};

    fn request() -> PageRequest<'static> {
        PageRequest {
            database: "adit_dev",
            schema: "public",
            table: "snapshots",
            filter: None,
            order: [None, None],
            offset: 0,
        }
    }

    fn asc(column: &str) -> SortKey<'_> {
        SortKey {
            column,
            descending: false,
        }
    }

    #[tokio::test]
    async fn browse_binds_data_and_quotes_each_identifier() -> Result<()> {
        let db = Db::postgres_offline("adit_dev");
        let plain = db.prepare_page(request())?;
        assert_eq!(
            plain.sql(),
            r#"SELECT * FROM "public"."snapshots" LIMIT 26 OFFSET $1"#
        );
        assert_eq!(plain.bindings(), "$1 = 0");
        let page = db.prepare_page(PageRequest {
            schema: "sch\"ema",
            table: "daily.quotes",
            filter: Some(Equality {
                column: "na\"me",
                kind: "VARCHAR",
                value: "a'\n$1",
            }),
            order: [
                Some(SortKey {
                    column: "t\"ime",
                    descending: true,
                }),
                Some(asc("id")),
            ],
            offset: 25,
            ..request()
        })?;
        assert_eq!(
            page.sql(),
            r#"SELECT * FROM "sch""ema"."daily.quotes" WHERE "na""me" = $2 ORDER BY "t""ime" DESC, "id" ASC LIMIT 26 OFFSET $1"#
        );
        assert_eq!(page.bindings(), r#"$1 = 25 · $2 (VARCHAR) = "a'\n$1""#);
        assert_eq!(page.arguments.len(), 2);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let out = db
            .fetch_page(&page, "cancel", &cancel, Duration::ZERO)
            .await?;
        assert!(out.data.cancelled);
        assert_eq!(out.next, NextPage::Unknown);
        for other in [Db::postgres_offline("other"), Db::clickhouse_offline()] {
            assert!(
                other
                    .fetch_page(&page, "wrong", &cancel, Duration::ZERO)
                    .await
                    .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn browse_rejects_invalid_filters_order_and_bounds_before_checkout() {
        let db = Db::postgres_offline("adit_dev");
        for (kind, value) in [
            ("INT2", "32768"),
            ("INT4", "42x"),
            ("INT8", "9223372036854775808"),
            ("BOOL", "1"),
            ("UUID", "invalid"),
            ("NUMERIC", "1.0"),
        ] {
            let filter = Some(Equality {
                column: "x",
                kind,
                value,
            });
            assert!(
                db.prepare_page(PageRequest {
                    filter,
                    ..request()
                })
                .is_err(),
                "{kind}"
            );
        }
        for (offset, order) in [
            (0, [None, Some(asc("b"))]),
            (0, [Some(asc("a")), Some(asc("a"))]),
            (25, [None, None]),
            (1, [Some(asc("a")), None]),
        ] {
            assert!(
                db.prepare_page(PageRequest {
                    order,
                    offset,
                    ..request()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn browse_does_not_infer_an_extra_page_from_a_full_page() {
        for (count, truncated, next) in [
            (0, false, NextPage::End),
            (25, false, NextPage::End),
            (25, true, NextPage::Unknown),
            (26, false, NextPage::More),
        ] {
            let result = PageResult::new(QueryResult {
                rows: vec![vec!["a".into()]; count],
                truncated,
                ..QueryResult::default()
            });
            assert_eq!(result.next, next);
            assert_eq!(result.data.rows.len(), count.min(25));
        }
    }

    #[tokio::test]
    #[ignore = "requires the loopback PostgreSQL fixture from mise run up"]
    async fn browse_postgres_pages_bind_each_supported_type() -> Result<()> {
        use crate::db::{Creds, QUERY_TIMEOUT};

        const URL: &str = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
        let db = Db::postgres(URL, Creds::default(), Access::ReadOnly).await?;
        let fixture = sqlx::PgPool::connect(URL).await?;
        let name = new_query_id();
        let relation = db.quote(&["public", &name]);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE VIEW {relation} AS SELECT n, n > 1 AS flag, n::smallint AS small,
             n::bigint AS big, n::text AS label, n::varchar AS code, lpad(n::text, 32, '0')::uuid AS uid
             FROM generate_series(1, 3) AS t(n)"
        ))).execute(&fixture).await?;
        let cancel = CancellationToken::new();
        for (column, kind, value) in [
            ("flag", "BOOL", "false"),
            ("small", "INT2", "1"),
            ("n", "INT4", "01"),
            ("big", "INT8", "1"),
            ("label", "TEXT", "1"),
            ("code", "VARCHAR", "1"),
            ("uid", "UUID", "00000000-0000-0000-0000-000000000001"),
        ] {
            let request = db.prepare_page(PageRequest {
                table: &name,
                filter: Some(Equality {
                    column,
                    kind,
                    value,
                }),
                ..request()
            })?;
            let result = db
                .fetch_page(&request, &new_query_id(), &cancel, QUERY_TIMEOUT)
                .await?;
            assert_eq!(result.next, NextPage::End);
            assert_eq!(result.data.rows.len(), 1, "{kind}");
            assert_eq!(result.data.rows[0][0], "1", "{kind}");
        }
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP VIEW {relation}")))
            .execute(&fixture)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the loopback PostgreSQL fixture from mise run up"]
    async fn browse_postgres_pages_filter_desktop_previews() -> Result<()> {
        use crate::db::{Creds, QUERY_TIMEOUT};
        const URL: &str = "postgres://adit:adit@127.0.0.1:15432/adit_dev";
        let db = Db::postgres(URL, Creds::default(), Access::ReadOnly).await?;
        let fixture = sqlx::PgPool::connect(URL).await?;
        let name = new_query_id();
        let relation = db.quote(&["public", &name]);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE VIEW {relation} AS SELECT n, CASE WHEN n % 2 = 1 THEN 'a''b' END AS label, lpad(n::text,32,'0')::uuid AS uid FROM generate_series(1,405) AS t(n)"
        ))).execute(&fixture).await?;
        let mut page = TablePage::new("public".into(), name).sorted("n");
        let cancel = CancellationToken::new();
        let mut data = page
            .fetch(&db, &new_query_id(), &cancel, QUERY_TIMEOUT)
            .await?
            .1?;
        page.retain_visible(&mut data);
        let mut quoted = page.filtered(&db, &data, (0, 1))?;
        let (sql, first) = quoted
            .fetch(&db, &new_query_id(), &cancel, QUERY_TIMEOUT)
            .await?;
        assert!(sql.contains(" = $1") && !sql.contains("a'b"));
        let mut first = first?;
        quoted.retain_visible(&mut first);
        let mut next = quoted.next().context("missing second page")?;
        let tail = next
            .fetch(&db, &new_query_id(), &cancel, QUERY_TIMEOUT)
            .await?
            .1?;
        assert_eq!(tail.rows.len(), 3);
        assert_eq!(tail.rows[0][0], "401");
        assert_eq!(next.cleared().offset, 0);
        let mut null = next.filtered(&db, &data, (1, 1))?;
        let (sql, rows) = null
            .fetch(&db, &new_query_id(), &cancel, QUERY_TIMEOUT)
            .await?;
        assert!(sql.contains(" IS NULL"));
        assert_eq!(rows?.rows[0][0], "2");
        let mut uuid = page.filtered(&db, &data, (1, 2))?.sorted("n");
        assert_eq!(
            uuid.fetch(&db, &new_query_id(), &cancel, QUERY_TIMEOUT)
                .await?
                .1?
                .rows
                .len(),
            1
        );
        data.truncated_cells.push((0, 1));
        data.unreadable.push((1, 1));
        assert!(page.filtered(&db, &data, (0, 1)).is_err());
        assert!(page.filtered(&db, &data, (1, 1)).is_err());
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP VIEW {relation}")))
            .execute(&fixture)
            .await?;
        Ok(())
    }

    async fn fetch(db: &Db, page: &mut TablePage) -> anyhow::Result<QueryResult> {
        let sql = page.sql(db, &CancellationToken::new()).await?;
        let mut data = db.query(&sql).await?;
        page.retain_visible(&mut data);
        Ok(data)
    }

    #[tokio::test]
    async fn previews_sort_before_limiting_and_stop_at_the_last_page() -> anyhow::Result<()> {
        let file = std::env::temp_dir().join(new_query_id());
        std::fs::File::create_new(&file)?;
        let path = file.to_str().unwrap();
        let writer = Db::sqlite(path, Access::ReadWrite).await?;
        let cancel = CancellationToken::new();
        for count in [0, 200, 201, 401] {
            writer
                .query(&format!(
                    r#"CREATE TABLE "t""{count}" (
                id integer primary key, "sort""key" integer, v text)"#
                ))
                .await?;
            writer
                .query(&format!(
                    r#"WITH RECURSIVE n(i) AS
                (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < {count})
                INSERT INTO "t""{count}" SELECT i, CASE WHEN i=401 THEN 91 ELSE i%2 END,
                CASE WHEN i%2=0 THEN 'NULL' END FROM n WHERE i <= {count}"#
                ))
                .await?;
        }
        let mut page = TablePage::new("main".into(), "t\"401".into());
        assert!(page.sql(&writer, &cancel).await.is_err());
        writer.close().await;
        let db = Db::sqlite(path, Access::ReadOnly).await?;
        for count in [0, 200, 201, 401] {
            let mut current = TablePage::new("main".into(), format!("t\"{count}"));
            let mut seen = Vec::new();
            loop {
                let data = fetch(&db, &mut current).await?;
                assert!(data.rows.len() <= 200);
                assert_eq!(current.previous().is_some(), !seen.is_empty());
                seen.extend(data.rows.into_iter().map(|r| r[0].clone()));
                assert!(seen.len() <= count);
                let Some(next) = current.next() else { break };
                current = next;
            }
            assert_eq!(seen, (1..=count).map(|n| n.to_string()).collect::<Vec<_>>());
            if count == 401 {
                assert_eq!(current.range(), "Rows 401–401");
                page = current;
            }
        }
        let column = "sort\"key";
        let mut asc = page.sorted(column);
        let first = fetch(&db, &mut asc).await?;
        assert_eq!(asc.range(), "Rows 1–200");
        assert_eq!(first.rows[0][0], "2");
        assert_eq!(first.rows[199][0], "400");
        assert!(!first.is_null(0, 2));
        let mut desc = asc.sorted(column);
        assert_eq!(
            desc.sql(&db, &cancel).await?,
            r#"SELECT * FROM "main"."t""401" ORDER BY "sort""key" DESC, "id" ASC LIMIT 201 OFFSET 0"#
        );
        let data = fetch(&db, &mut desc).await?;
        assert_eq!(data.rows[0][0], "401");
        assert!(data.is_null(0, 2));
        let mut cleared = desc.sorted(column);
        assert_eq!(fetch(&db, &mut cleared).await?.rows[0][0], "1");
        assert!(cleared.direction(column).is_none());
        assert_eq!(page.range(), "Rows 401–401");
        db.close().await;
        std::fs::remove_file(file)?;
        Ok(())
    }

    #[tokio::test]
    async fn preview_order_uses_each_key_once_and_warns_without_a_key() -> anyhow::Result<()> {
        let cancel = CancellationToken::new();
        let db = Db::postgres_offline("db");
        let mut page = TablePage::new("public".into(), "example".into());
        page.key = Some(vec!["a".into(), "b".into()]);
        let mut sorted = page.sorted("b").sorted("b");
        assert!(
            sorted
                .sql(&db, &cancel)
                .await?
                .contains(r#"ORDER BY "b" DESC, "a" ASC LIMIT"#)
        );
        let ch = Db::ClickHouse(Box::new(crate::db::ClickHouseDb::connect(
            "http://x",
            crate::db::Creds::default(),
            Access::ReadOnly,
        )?));
        let mut plain = TablePage::new("db".into(), "t".into());
        plain.retain_visible(&mut QueryResult::default());
        assert_eq!(
            plain.sql(&ch, &cancel).await?,
            "SELECT * FROM `db`.`t` LIMIT 201 OFFSET 0"
        );
        assert!(plain.hint().contains("Unordered"));
        let mut sorted = plain.sorted(r"a\`b");
        assert!(
            sorted
                .sql(&ch, &cancel)
                .await?
                .contains(r"ORDER BY `a\\``b` ASC")
        );
        assert!(sorted.hint().contains("Ties"));
        sorted.retain_visible(&mut QueryResult {
            truncated: true,
            ..QueryResult::default()
        });
        assert!(sorted.next().is_none());
        assert!(sorted.hint().contains("unknown"));
        Ok(())
    }
}

//! Server-side table pages. A single extra row tells us whether Next is useful.
use super::{Db, QueryResult};
use std::fmt::Write;
use tokio_util::sync::CancellationToken;

const PREVIEW_SIZE: usize = 200;

impl Db {
    /// PostgreSQL Browse binds the offset and optional equality value. An
    /// unfiltered desktop preview is also executable when copied into an editor.
    pub(crate) fn page_sql<'a>(
        &self,
        table: [&str; 2],
        filter: Option<&str>,
        order: impl Iterator<Item = (&'a str, bool)>,
        size: usize,
        offset: Option<usize>,
    ) -> String {
        let mut sql = format!("SELECT * FROM {}", self.quote(&table));
        if let Some(column) = filter {
            let _ = write!(sql, " WHERE {} = $2", self.quote(&[column]));
        }
        for (i, (column, desc)) in order.enumerate() {
            sql.push_str(if i == 0 { " ORDER BY " } else { ", " });
            sql.push_str(&self.quote(&[column]));
            sql.push_str(if desc { " DESC" } else { " ASC" });
        }
        let _ = write!(sql, " LIMIT {} OFFSET ", size + 1);
        match offset {
            None => sql.push_str("$1"),
            Some(n) => {
                let _ = write!(sql, "{n}");
            }
        }
        sql
    }
}

impl QueryResult {
    /// Remove just the suffix so retained cell coordinates never change.
    /// A retention limit can leave us without enough evidence for either answer.
    pub(crate) fn retain_page(&mut self, size: usize) -> Option<bool> {
        let more = if self.rows.len() > size {
            Some(true)
        } else if self.truncated {
            None
        } else {
            Some(false)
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

/// The desktop preview's table, ordering and bounds. Clone before requesting a
/// change so a failed fetch cannot alter the page currently on screen.
#[derive(Clone)]
pub struct TablePage {
    namespace: String,
    table: String,
    key: Option<Vec<String>>,
    order: Option<(String, bool)>,
    offset: usize,
    visible: usize,
    more: Option<bool>,
}

impl TablePage {
    pub fn new(namespace: String, table: String) -> Self {
        Self {
            namespace,
            table,
            key: None,
            order: None,
            offset: 0,
            visible: 0,
            more: None,
        }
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
            None,
            order.chain(ties),
            PREVIEW_SIZE,
            Some(self.offset),
        ))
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
        if self.more != Some(true) {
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
        if self.more.is_none() {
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

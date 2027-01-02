//! GPUI owns the menu, focus and document revision. Each worksheet connection
//! owns a separate metadata cache shared by its editors.
use super::{desktop::Worker, worksheet::Worksheet};
use adit::{
    db::Db,
    ui::complete::{self, Candidate, Lookup, Tables, Want},
};
use gpui_kit::{
    App, Task, WeakEntity, Window,
    component::input::{CompletionProvider, Rope, RopeExt as _},
};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionResponse, CompletionTriggerKind, Range, TextEdit,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

#[derive(Default)]
struct Catalog {
    tables: Option<Tables>,
    partial: bool,
    failed: bool,
    lookup: Lookup,
}

impl Catalog {
    async fn load(&mut self, db: &Db) -> anyhow::Result<()> {
        let (rows, partial) = db.all_tables().await?;
        let mut tables = Tables::new();
        for (_, qualifier, relation) in rows {
            if relation.readable {
                tables.entry(qualifier).or_default().push(relation.name);
            }
        }
        self.tables = Some(tables);
        self.partial = partial;
        Ok(())
    }

    async fn suggest(
        &mut self,
        db: &Db,
        ctx: &complete::Context,
        explicit: bool,
    ) -> Vec<Candidate> {
        if self.tables.is_none()
            && (explicit || !self.failed)
            && !matches!(&ctx.want, Want::Anything { tables } if tables.is_empty() && !explicit)
        {
            self.failed = self.load(db).await.is_err();
        }
        let empty = Tables::new();
        let tables = self.tables.as_ref().unwrap_or(&empty);
        let (mut items, mut missing) =
            complete::candidates(&ctx.want, tables, &self.lookup.columns);
        if !missing.is_empty() {
            missing.sort_unstable();
            missing.dedup();
            for key in missing {
                if !tables
                    .get(&key.0)
                    .is_some_and(|names| names.contains(&key.1))
                    || !self.lookup.request(&key, explicit)
                {
                    continue;
                }
                let names = complete::column_names(db, &key).await;
                self.lookup.finish(self.lookup.generation, key, names);
            }
            items = complete::candidates(&ctx.want, tables, &self.lookup.columns).0;
        }
        complete::rank(&ctx.prefix, items)
    }
}

#[derive(Clone)]
pub(super) struct Session {
    db: Arc<Db>,
    worker: Worker,
    catalog: Arc<Mutex<Catalog>>,
}

impl Session {
    pub(super) async fn tables(&self) -> anyhow::Result<(Tables, bool)> {
        let mut cache = self.catalog.lock().await;
        if cache.tables.is_none() {
            cache.load(&self.db).await?;
        }
        Ok((cache.tables.clone().unwrap_or_default(), cache.partial))
    }

    pub fn new(db: Arc<Db>, worker: Worker) -> Self {
        Self {
            db,
            worker,
            catalog: Arc::default(),
        }
    }
}

pub(super) struct Provider(pub WeakEntity<Worksheet>);

fn request(text: &Rope, offset: usize, explicit: bool) -> Option<(complete::Context, Range)> {
    let sql = text.to_string();
    let cursor = sql.get(..offset)?.chars().count();
    let ctx = complete::context(&sql, cursor)?;
    if !explicit && matches!(ctx.want, Want::Anything { .. }) && ctx.prefix.chars().count() < 2 {
        return None;
    }
    let start = offset - ctx.prefix.len();
    let end = offset
        + sql[offset..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .map(char::len_utf8)
            .sum::<usize>();
    let range = Range::new(text.offset_to_position(start), text.offset_to_position(end));
    Some((ctx, range))
}

fn item(candidate: Candidate, range: Range, db: &Db) -> CompletionItem {
    let Candidate { text, detail } = candidate;
    let plain = text.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_alphanumeric() || c == '_');
    let keyword = complete::is_keyword(&text);
    let preserve_case = matches!(db, Db::Postgres(_)) && text.chars().any(char::is_uppercase);
    let sql_keyword = keyword && detail == "keyword";
    let new_text = if sql_keyword || (plain && !keyword && !preserve_case) {
        text.clone()
    } else {
        db.quote(&[&text])
    };
    CompletionItem {
        label: text,
        detail: Some(detail),
        text_edit: Some(TextEdit::new(range, new_text).into()),
        ..Default::default()
    }
}

impl CompletionProvider for Provider {
    fn is_completion_trigger(&self, _: usize, input: &str, _: &mut App) -> bool {
        input.chars().count() == 1
            && input.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | ' '))
    }

    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let explicit = trigger.trigger_kind == CompletionTriggerKind::INVOKED;
        let empty = || Ok(CompletionResponse::Array(Vec::new()));
        let Some(session) = self.0.upgrade().and_then(|s| s.read(cx).completion.clone()) else {
            return Task::ready(empty());
        };
        let text = text.clone();
        let owner = self.0.clone();
        let delay = cx.background_executor().timer(Duration::from_millis(100));
        cx.spawn(async move |cx| {
            if !explicit {
                delay.await;
            }
            // Cancelled menus drop their waiters. An in-flight lookup can still
            // fill this cache for the next keystroke, never the refreshed one.
            let mut cache = session.catalog.clone().lock_owned().await;
            let db = session.db;
            let items = session
                .worker
                .tasks
                .spawn_on(
                    async move {
                        let Some((ctx, range)) = request(&text, offset, explicit) else {
                            return Vec::new();
                        };
                        cache
                            .suggest(&db, &ctx, explicit)
                            .await
                            .into_iter()
                            .map(|candidate| item(candidate, range, &db))
                            .collect()
                    },
                    &session.worker.runtime,
                )
                .await?;
            let current = owner
                .read_with(cx, |sheet, _| {
                    sheet
                        .completion
                        .as_ref()
                        .is_some_and(|s| Arc::ptr_eq(&s.catalog, &session.catalog))
                })
                .unwrap_or(false);
            if !current {
                return empty();
            }
            Ok(CompletionResponse::Array(items))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adit::db::{Access, QUERY_TIMEOUT, SqliteDb};
    use anyhow::Context as _;

    fn at(marked: &str) -> Option<(complete::Context, Range)> {
        request(
            &Rope::from(marked.replace('|', "").as_str()),
            marked.find('|')?,
            true,
        )
    }

    #[test]
    fn edits_only_the_identifier_around_a_multibyte_caret() -> anyhow::Result<()> {
        let (ctx, range) = at("select 1;\nselect '雪🦀', o.to|tal, u.id from public.orders o join users u on o.id=u.id")
            .context("context")?;
        assert_eq!(ctx.prefix, "to");
        assert_eq!(
            ctx.want,
            Want::ColumnsOf(vec![complete::Qualified {
                database: Some("public".into()),
                table: "orders".into(),
            }])
        );
        assert_eq!(range.start.line, 1);
        assert_eq!(range.start.character, 15);
        assert_eq!(range.end.character, 20);
        for sql in [
            "select 'ord|ers'",
            "select '--' -- comment|\nfrom orders",
            "/* o.| */ select 1",
        ] {
            assert!(at(sql).is_none());
        }
        assert!(request(&Rope::from("s"), 1, false).is_none());
        assert!(request(&Rope::from("se"), 2, false).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn failed_columns_retry_explicitly_but_empty_columns_stay_cached() -> anyhow::Result<()> {
        let db = Db::Sqlite(
            SqliteDb::connect("sqlite::memory:", QUERY_TIMEOUT, Access::ReadWrite).await?,
        );
        let (ctx, _) = at("select o.| from main.orders o").context("request")?;
        db.query("create view orders as select * from missing")
            .await?;
        let mut catalog = Catalog::default();
        assert_eq!(catalog.suggest(&db, &ctx, false).await, []);
        db.query("create table missing (amount integer)").await?;
        assert_eq!(catalog.suggest(&db, &ctx, false).await, []);
        assert_eq!(catalog.suggest(&db, &ctx, true).await[0].text, "amount");

        // SQLite returns no columns if a table disappears after catalog load.
        let mut empty = Catalog::default();
        let (tables, _) = at("select * from |").context("tables")?;
        assert_eq!(empty.suggest(&db, &tables, false).await.len(), 2);
        db.query("drop view orders").await?;
        assert_eq!(empty.suggest(&db, &ctx, false).await, []);
        db.query("create table orders (added text)").await?;
        assert_eq!(empty.suggest(&db, &ctx, true).await, []);
        Ok(())
    }

    #[tokio::test]
    async fn columns_are_scoped_to_the_catalog_and_refreshed_on_reload() -> anyhow::Result<()> {
        let (ctx, _) = at("select o.| from main.orders o join main.users u on u.id=o.id")
            .context("column request")?;
        for name in ["alpha_total", "beta_total"] {
            let db = Db::Sqlite(
                SqliteDb::connect("sqlite::memory:", QUERY_TIMEOUT, Access::ReadWrite).await?,
            );
            db.query(&format!("create table orders ({name} integer)"))
                .await?;
            db.query("create table users (username text)").await?;
            let mut catalog = Catalog::default();
            let items = catalog.suggest(&db, &ctx, false).await;
            assert_eq!(
                items,
                [Candidate {
                    text: name.into(),
                    detail: "orders".into()
                }]
            );
            let (user, _) = at("select u.| from main.orders o join main.users u on u.id=o.id")
                .context("user request")?;
            assert_eq!(catalog.suggest(&db, &user, false).await[0].text, "username");
            db.query("alter table orders add column added text").await?;
            assert_eq!(catalog.suggest(&db, &ctx, true).await, items);
            assert_eq!(Catalog::default().suggest(&db, &ctx, false).await.len(), 2);
        }
        Ok(())
    }
}

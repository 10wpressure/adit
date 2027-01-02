use super::grid::Grid;
use adit::{
    db::{QueryResult, TablePage, error::whole},
    output,
};
use gpui_kit::{
    App, AppContext as _, Entity, EntityId, SharedString, Window,
    component::{input::EditorState, table::TableState},
};
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

enum Kind {
    Worksheet(usize, Entity<EditorState>),
    Preview,
}

struct Request {
    id: Uuid,
    cancel: CancellationToken,
    started: Instant,
}

pub(super) struct PageReply {
    pub page: TablePage,
    pub sql: String,
    pub result: anyhow::Result<QueryResult>,
}

pub(super) struct Display<T> {
    pub sql: SharedString,
    pub table: Option<T>,
    pub status: String,
}

impl<T> Display<T> {
    fn empty(sql: SharedString) -> Self {
        Self {
            sql,
            table: None,
            status: String::new(),
        }
    }
}

pub(super) struct Tab<T = Entity<TableState<Grid>>> {
    pub title: String,
    kind: Kind,
    pub shown: Display<T>,
    pub notice: String,
    running: Option<Request>,
}

impl Tab {
    pub fn page<'a>(&self, cx: &'a App) -> Option<(EntityId, &'a TablePage)> {
        let table = self.shown.table.as_ref()?;
        Some((table.entity_id(), table.read(cx).delegate().page()?))
    }
}

impl<T> Tab<T> {
    fn new(title: String, kind: Kind) -> Self {
        Self {
            title,
            kind,
            shown: Display::empty(SharedString::default()),
            notice: String::new(),
            running: None,
        }
    }

    pub fn editor(&self) -> Option<&Entity<EditorState>> {
        match &self.kind {
            Kind::Worksheet(_, editor) => Some(editor),
            Kind::Preview => None,
        }
    }

    pub fn snapshot(&self, cx: &App) -> Option<super::drafts::Draft> {
        let Kind::Worksheet(number, editor) = &self.kind else {
            return None;
        };
        Some(super::drafts::Draft {
            number: *number,
            sql: editor.read(cx).value().to_string(),
        })
    }

    pub fn has_draft(&self, cx: &App) -> bool {
        self.editor()
            .is_some_and(|editor| editor.read(cx).text().len() > 0)
    }

    pub fn is_preview(&self) -> bool {
        matches!(self.kind, Kind::Preview)
    }

    pub fn open_preview(tabs: &mut Vec<Self>, title: String) -> usize {
        let preview = Self::new(title, Kind::Preview);
        if let Some(i) = tabs.iter().position(Self::is_preview) {
            tabs[i] = preview;
            i
        } else {
            tabs.push(preview);
            tabs.len() - 1
        }
    }

    pub fn draft(number: usize, sql: SharedString, window: &mut Window, cx: &mut App) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .placeholder("Write a SQL query…")
                .line_number(true)
                .default_value(sql)
        });
        Self::new(format!("SQL {number}"), Kind::Worksheet(number, editor))
    }

    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub fn cancel(&mut self) {
        if let Some(request) = &self.running {
            request.cancel.cancel();
            self.notice = "Cancelling…".into();
        }
    }

    fn begin(&mut self, cancel: CancellationToken) -> Option<Uuid> {
        if self.busy() {
            return None;
        }
        let id = Uuid::new_v4();
        self.notice = "Running…".into();
        self.running = Some(Request {
            id,
            cancel,
            started: Instant::now(),
        });
        Some(id)
    }

    pub fn start_query(
        &mut self,
        cancel: CancellationToken,
        backend: adit::config::Backend,
        cx: &App,
    ) -> Option<(Uuid, SharedString)> {
        let editor = self.editor()?.read(cx);
        if self.busy() {
            return None;
        }
        let selected = editor.selected_range();
        let text = editor.value();
        let sql = match adit::batch::at_cursor(
            &text,
            backend,
            editor.cursor(),
            (!selected.is_empty()).then_some(selected),
        ) {
            Ok(Some(statement)) => SharedString::from(statement.to_owned()),
            other => {
                self.notice = other.err().unwrap_or("Nothing to run").into();
                return None;
            }
        };
        let id = self.begin(cancel)?;
        self.shown = Display::empty(sql.clone());
        Some((id, sql))
    }

    pub fn start_page(&mut self, cancel: CancellationToken) -> Option<Uuid> {
        if !self.is_preview() {
            return None;
        }
        self.begin(cancel)
    }

    // Tab positions change and the preview slot can already hold another table.
    fn finish(tabs: &mut [Self], id: Uuid) -> Option<(&mut Self, Request)> {
        let tab = tabs
            .iter_mut()
            .find(|tab| tab.running.as_ref().is_some_and(|request| request.id == id))?;
        tab.notice.clear();
        let request = tab.running.take()?;
        Some((tab, request))
    }

    pub fn finish_query(
        tabs: &mut [Self],
        id: Uuid,
        result: anyhow::Result<QueryResult>,
        table: impl FnOnce(QueryResult) -> T,
    ) {
        let Some((tab, request)) = Self::finish(tabs, id) else {
            return;
        };
        match result {
            Ok(data) => {
                tab.shown.status = result_status(&data, request.started);
                tab.shown.table = Some(table(data));
            }
            Err(e) => tab.shown.status = whole(&e),
        }
    }

    pub fn finish_page(
        tabs: &mut [Self],
        id: Uuid,
        reply: anyhow::Result<PageReply>,
        table: impl FnOnce(QueryResult, TablePage) -> T,
    ) {
        let Some((tab, request)) = Self::finish(tabs, id) else {
            return;
        };
        let result = reply.and_then(|mut reply| {
            let sql = SharedString::from(reply.sql);
            // A failed first query can still be copied or opened for editing.
            if tab.shown.table.is_none() {
                tab.shown.sql = sql.clone();
            }
            let mut data = reply.result?;
            if let Some(reason) = &data.cancel_error {
                anyhow::bail!("Cancellation unconfirmed · {reason}");
            }
            anyhow::ensure!(
                !data.cancelled && !request.cancel.is_cancelled(),
                "Preview cancelled"
            );
            reply.page.retain_visible(&mut data);
            Ok(Display {
                sql,
                status: result_status(&data, request.started),
                table: Some(table(data, reply.page)),
            })
        });
        match result {
            Ok(shown) => tab.shown = shown,
            Err(e) if tab.shown.table.is_some() => {
                tab.notice = format!("Showing previous result · {}", whole(&e));
            }
            Err(e) => tab.notice = whole(&e),
        }
    }
}

impl<T> Drop for Tab<T> {
    fn drop(&mut self) {
        if let Some(request) = &self.running {
            request.cancel.cancel();
        }
    }
}

fn result_status(data: &QueryResult, started: Instant) -> String {
    let count = data.rows.len();
    let unit = if count == 1 { "row" } else { "rows" };
    let mut notes = vec![format!(
        "{count} {unit} · {} ms",
        started.elapsed().as_millis()
    )];
    notes.extend(output::caveats(data));
    if let Some(reason) = &data.cancel_error {
        notes.push(format!("Cancellation unconfirmed · {reason}"));
    }
    notes.join("  ·  ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    // Keep the page and rows directly so transitions need no window.
    type Preview = Tab<(QueryResult, TablePage)>;

    fn reply(column: &str, result: anyhow::Result<QueryResult>) -> PageReply {
        PageReply {
            page: TablePage::new("main".into(), "items".into()).sorted(column),
            sql: format!("select * from items order by {column}"),
            result,
        }
    }

    fn start(tab: &mut Preview) -> anyhow::Result<Uuid> {
        tab.start_page(CancellationToken::new())
            .context("preview busy")
    }

    #[test]
    fn first_failure_keeps_generated_sql_without_a_grid() -> anyhow::Result<()> {
        let mut tabs = [Preview::new("items".into(), Kind::Preview)];
        assert!(tabs[0].editor().is_none());
        let id = start(&mut tabs[0])?;
        Preview::finish_page(
            &mut tabs,
            id,
            Err(anyhow::anyhow!("no metadata")),
            |r, p| (r, p),
        );
        assert!(tabs[0].shown.sql.is_empty());
        assert_eq!(tabs[0].notice, "no metadata");
        let id = start(&mut tabs[0])?;
        let failed = reply("id", Err(anyhow::anyhow!("query failed")));
        Preview::finish_page(&mut tabs, id, Ok(failed), |r, p| (r, p));
        assert_eq!(
            tabs[0].shown.sql.as_ref(),
            "select * from items order by id"
        );
        assert!(tabs[0].shown.table.is_none());
        assert_eq!(tabs[0].notice, "query failed");
        assert!(!tabs[0].busy());
        Ok(())
    }

    #[test]
    fn only_a_successful_page_replaces_sql_rows_and_order() -> anyhow::Result<()> {
        let mut tabs = [Preview::new("items".into(), Kind::Preview)];
        let id = start(&mut tabs[0])?;
        let data = QueryResult {
            rows: vec![vec!["old".into()]],
            ..Default::default()
        };
        Preview::finish_page(&mut tabs, id, Ok(reply("first", Ok(data))), |r, p| (r, p));
        let status = tabs[0].shown.status.clone();
        assert!(status.starts_with("1 row ·"));
        for (result, cancel, message) in [
            (Err(anyhow::anyhow!("failed")), false, "failed"),
            (
                Ok(QueryResult {
                    cancelled: true,
                    ..Default::default()
                }),
                false,
                "Preview cancelled",
            ),
            (Ok(QueryResult::default()), true, "Preview cancelled"),
            (
                Ok(QueryResult {
                    cancel_error: Some("offline".into()),
                    ..Default::default()
                }),
                true,
                "Cancellation unconfirmed · offline",
            ),
        ] {
            let id = start(&mut tabs[0])?;
            assert!(tabs[0].start_page(CancellationToken::new()).is_none());
            if cancel {
                tabs[0].cancel();
            }
            Preview::finish_page(&mut tabs, id, Ok(reply("next", result)), |r, p| (r, p));
            let tab = &tabs[0];
            assert_eq!(tab.notice, format!("Showing previous result · {message}"));
            assert_eq!(tab.shown.sql.as_ref(), "select * from items order by first");
            assert_eq!(tab.shown.status, status);
            let (data, page) = tab.shown.table.as_ref().context("lost grid")?;
            assert_eq!(data.rows, [["old"]]);
            assert_eq!(page.direction("first"), Some(false));
            assert_eq!(page.range(), "Rows 1–1");
        }
        let id = start(&mut tabs[0])?;
        Preview::finish_page(
            &mut tabs,
            id,
            Ok(reply("next", Ok(QueryResult::default()))),
            |r, p| (r, p),
        );
        let tab = &tabs[0];
        assert_eq!(tab.notice, "");
        assert_eq!(tab.shown.sql.as_ref(), "select * from items order by next");
        assert!(tab.shown.status.starts_with("0 rows ·"));
        assert!(tab.shown.table.as_ref().is_some_and(
            |(data, page)| data.rows.is_empty() && page.direction("next") == Some(false)
        ));
        Ok(())
    }

    #[test]
    fn replacing_a_preview_rejects_its_late_reply() -> anyhow::Result<()> {
        let mut tabs = Vec::new();
        let i = Preview::open_preview(&mut tabs, "first".into());
        let old = CancellationToken::new();
        let first = tabs[i].start_page(old.clone()).context("preview busy")?;
        let j = Preview::open_preview(&mut tabs, "second".into());
        assert_eq!(tabs.len(), 1);
        assert!(old.is_cancelled());
        let second = start(&mut tabs[j])?;
        Preview::finish_page(
            &mut tabs,
            first,
            Ok(reply("late", Ok(QueryResult::default()))),
            |r, p| (r, p),
        );
        assert!(tabs[j].shown.sql.is_empty());
        assert!(Preview::finish(&mut tabs, second).is_some());
        assert!(Preview::finish(&mut tabs, second).is_none());
        Ok(())
    }

    #[test]
    fn closing_a_tab_cancels_only_its_request_and_survives_reindexing() -> anyhow::Result<()> {
        let mut tabs = vec![
            Preview::new("one".into(), Kind::Preview),
            Preview::new("two".into(), Kind::Preview),
        ];
        let stop = CancellationToken::new();
        let closed = stop.child_token();
        let kept = stop.child_token();
        let first = tabs[0].start_page(closed.clone()).context("preview busy")?;
        let second = tabs[1].start_page(kept.clone()).context("preview busy")?;
        tabs.remove(0);
        assert!(closed.is_cancelled());
        assert!(!kept.is_cancelled());
        assert!(Preview::finish(&mut tabs, first).is_none());
        assert_eq!(
            Preview::finish(&mut tabs, second).map(|(t, _)| t.title.as_str()),
            Some("two")
        );
        Ok(())
    }
}

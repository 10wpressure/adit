use super::grid::Grid;
use gpui_kit::{
    App, AppContext as _, Entity, SharedString, Window,
    component::{input::EditorState, table::TableState},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Only worksheets own editors. A preview is replaceable because there is
/// nowhere to type a draft into it. SQL always records the submitted text.
pub(super) struct Tab {
    pub title: String,
    pub editor: Option<Entity<EditorState>>,
    pub sql: SharedString,
    pub table: Option<Entity<TableState<Grid>>>,
    pub status: String,
    pub notice: String,
    pub running: Option<(Uuid, CancellationToken)>,
}

impl Tab {
    fn new(title: String, editor: Option<Entity<EditorState>>) -> Self {
        Self {
            title,
            editor,
            sql: SharedString::default(),
            table: None,
            status: String::new(),
            notice: String::new(),
            running: None,
        }
    }

    pub fn has_draft(&self, cx: &App) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.read(cx).text().len() > 0)
    }

    pub fn open_preview(tabs: &mut Vec<Self>, title: String) -> usize {
        let preview = Self::new(title, None);
        if let Some(i) = tabs.iter().position(|tab| tab.editor.is_none()) {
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
        Self::new(format!("SQL {number}"), Some(editor))
    }

    pub fn start(&mut self, sql: SharedString, cancel: CancellationToken) -> Uuid {
        self.sql = sql;
        self.table = None;
        self.status.clear();
        self.begin(cancel)
    }

    /// Paging leaves the committed SQL, grid and warnings untouched until success.
    pub fn begin(&mut self, cancel: CancellationToken) -> Uuid {
        let id = Uuid::new_v4();
        self.notice = "Running…".into();
        self.running = Some((id, cancel));
        id
    }

    /// Positions can change and a preview slot can already hold a different
    /// table. Only the live request can accept the reply.
    pub fn finish(tabs: &mut [Self], id: Uuid) -> Option<&mut Self> {
        let tab = tabs.iter_mut().find(|tab| {
            tab.running
                .as_ref()
                .is_some_and(|(pending, _)| *pending == id)
        })?;
        tab.running = None;
        tab.notice.clear();
        Some(tab)
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        if let Some((_, cancel)) = &self.running {
            cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_preview_rejects_its_late_reply() {
        let mut tabs = Vec::new();
        let i = Tab::open_preview(&mut tabs, "first".into());
        let old = CancellationToken::new();
        let first = tabs[i].start("select 1".into(), old.clone());
        let j = Tab::open_preview(&mut tabs, "second".into());
        assert_eq!(tabs.len(), 1);
        assert!(old.is_cancelled());
        let second = tabs[j].start("select 2".into(), CancellationToken::new());
        assert!(Tab::finish(&mut tabs, first).is_none());
        assert_eq!(
            Tab::finish(&mut tabs, second).map(|t| t.sql.as_ref()),
            Some("select 2")
        );
        assert!(Tab::finish(&mut tabs, second).is_none());
    }

    #[test]
    fn closing_a_tab_cancels_only_its_request_and_survives_reindexing() {
        let mut tabs = vec![Tab::new("one".into(), None), Tab::new("two".into(), None)];
        let stop = CancellationToken::new();
        let closed = stop.child_token();
        let kept = stop.child_token();
        let first = tabs[0].start("select 1".into(), closed.clone());
        let second = tabs[1].start("select 2".into(), kept.clone());
        tabs.remove(0);
        assert!(closed.is_cancelled());
        assert!(!kept.is_cancelled());
        assert!(Tab::finish(&mut tabs, first).is_none());
        assert_eq!(
            Tab::finish(&mut tabs, second).map(|t| t.title.as_str()),
            Some("two")
        );
    }
}

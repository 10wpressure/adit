use adit::db::QueryResult;
use gpui_kit::component::{
    ActiveTheme as _,
    table::{Column, TableDelegate, TableState},
};
use gpui_kit::{
    App, Context, Focusable as _, IntoElement, MouseButton, Window, div, prelude::*, px,
};

type Cell = (usize, usize);

pub(super) struct Grid {
    data: QueryResult,
    selection: Option<(Cell, Cell)>,
}

impl Grid {
    pub fn new(data: QueryResult) -> Self {
        Self {
            data,
            selection: None,
        }
    }

    /// Use raw cell text for one cell, and spreadsheet-compatible TSV for a range.
    pub fn copy(&self, whole_row: bool) -> Option<String> {
        let ((a, b), (c, d)) = self.selection?;
        let (left, right) = if whole_row {
            (0, self.data.columns.len().checked_sub(1)?)
        } else {
            (b.min(d), b.max(d))
        };
        if a == c && left == right {
            return self.data.rows.get(a)?.get(left).cloned();
        }
        let mut out = String::new();
        for row in a.min(c)..=a.max(c) {
            if row > a.min(c) {
                out.push('\n');
            }
            for col in left..=right {
                if col > left {
                    out.push('\t');
                }
                let value = self.data.rows.get(row)?.get(col)?;
                if value.contains(['\t', '\r', '\n', '"']) {
                    out.push('"');
                    out.push_str(&value.replace('"', "\"\""));
                    out.push('"');
                } else {
                    out.push_str(value);
                }
            }
        }
        Some(out)
    }
}

impl TableDelegate for Grid {
    fn rows_count(&self, _: &App) -> usize {
        self.data.rows.len()
    }
    fn columns_count(&self, _: &App) -> usize {
        self.data.columns.len()
    }
    fn column(&self, ix: usize, _: &App) -> Column {
        Column::new(ix.to_string(), self.data.columns[ix].0.clone()).width(px(180.))
    }
    fn cell_text(&self, row: usize, col: usize, _: &App) -> String {
        self.data
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .cloned()
            .unwrap_or_default()
    }
    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let here = (row, col);
        let selected = self.selection.is_some_and(|((a, b), (c, d))| {
            (a.min(c)..=a.max(c)).contains(&row) && (b.min(d)..=b.max(d)).contains(&col)
        });
        let value = self.cell_text(row, col, cx);
        let is_null = self.data.is_null(row, col);
        div()
            .id(("result-cell", col))
            .role(gpui_kit::Role::Cell)
            .aria_label(format!(
                "{}: {}",
                self.data.columns[col].0,
                if is_null { "SQL NULL" } else { &value }
            ))
            .aria_selected(selected)
            .size_full()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .when(selected, |d| d.bg(cx.theme().list_active))
            .when(is_null, |d| {
                d.italic().text_color(cx.theme().muted_foreground)
            })
            .child(value)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, e: &gpui_kit::MouseDownEvent, w, cx| {
                    w.focus(&table.focus_handle(cx), cx);
                    let grid = table.delegate_mut();
                    let anchor = if e.modifiers.shift {
                        grid.selection.map_or(here, |(anchor, _)| anchor)
                    } else {
                        here
                    };
                    grid.selection = Some((anchor, here));
                    cx.notify();
                }),
            )
            .on_mouse_move(
                cx.listener(move |table, e: &gpui_kit::MouseMoveEvent, _, cx| {
                    if e.pressed_button == Some(MouseButton::Left)
                        && let Some((_, end)) = &mut table.delegate_mut().selection
                        && *end != here
                    {
                        *end = here;
                        cx.notify();
                    }
                }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copies_reversed_rectangle_and_escapes_fields() {
        let mut grid = Grid::new(QueryResult {
            columns: ["a", "b", "c"].map(|n| (n.into(), String::new())).into(),
            rows: vec![
                vec!["omit".into(), "1".into(), "a\tb".into()],
                vec!["also".into(), "NULL".into(), "q\"".into()],
            ],
            ..Default::default()
        });
        grid.selection = Some(((1, 2), (0, 1)));
        assert_eq!(
            grid.copy(false).as_deref(),
            Some("1\t\"a\tb\"\nNULL\t\"q\"\"\"")
        );
        grid.selection = Some(((0, 2), (0, 2)));
        assert_eq!(grid.copy(false).as_deref(), Some("a\tb"));
        assert_eq!(grid.copy(true).as_deref(), Some("omit\t1\t\"a\tb\""));
    }
}

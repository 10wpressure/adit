use super::worksheet::Worksheet;
use adit::db::{QueryResult, TablePage};
use gpui_kit::component::{
    ActiveTheme as _,
    button::{Button, ButtonVariants as _},
    table::{Column, TableDelegate, TableState},
};
use gpui_kit::{
    App, Context, Focusable as _, IntoElement, MouseButton, WeakEntity, Window, div, prelude::*, px,
};

use unicode_width::UnicodeWidthChar as _;

type Cell = (usize, usize);

enum Headers {
    Local,
    Preview(TablePage, WeakEntity<Worksheet>),
}

pub(super) struct Grid {
    data: QueryResult,
    headers: Headers,
    selection: Option<(Cell, Cell)>,
}

impl Grid {
    pub fn new(data: QueryResult) -> Self {
        Self {
            data,
            headers: Headers::Local,
            selection: None,
        }
    }

    pub fn preview(data: QueryResult, page: TablePage, owner: WeakEntity<Worksheet>) -> Self {
        Self {
            headers: Headers::Preview(page, owner),
            ..Self::new(data)
        }
    }

    pub fn page(&self) -> Option<&TablePage> {
        match &self.headers {
            Headers::Local => None,
            Headers::Preview(page, _) => Some(page),
        }
    }

    fn column_width(&self, ix: usize) -> f32 {
        let cells = std::iter::once(&self.data.columns[ix].0)
            .chain(self.data.rows.iter().take(32).filter_map(|row| row.get(ix)));
        let width = cells
            .map(|text| text.chars().take(48).filter_map(char::width).sum::<usize>())
            .max()
            .unwrap_or_default();
        (f32::from(u16::try_from(width).unwrap_or(48)) * 8. + 28.).clamp(96., 410.)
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
        let title = &self.data.columns[ix].0;
        Column::new(ix.to_string(), title.clone()).width(px(self.column_width(ix)))
    }
    fn cell_text(&self, row: usize, col: usize, _: &App) -> String {
        self.data
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .cloned()
            .unwrap_or_default()
    }
    // GPUI's built-in sort changes the arrow before the server accepts
    // the request. Render the committed direction with the grid instead.
    fn render_th(
        &mut self,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let name = self.data.columns[col].0.clone();
        let Headers::Preview(page, owner) = &self.headers else {
            return div().w_full().child(name).into_any_element();
        };
        let (arrow, action) = match page.direction(&name) {
            None => ("↕", "Sort ascending"),
            Some(false) => ("↑", "Sort descending"),
            Some(true) => ("↓", "Clear sort"),
        };
        let owner = owner.clone();
        let id = cx.entity_id();
        let label = format!("{action} · {name}");
        Button::new(("sort-preview", col))
            .ghost()
            .compact()
            .w_full()
            .accessibility_label(label.clone())
            .tooltip(label)
            .child(div().flex_1().truncate().child(name.clone()))
            .child(arrow)
            .on_click(move |_, w, cx| {
                let _ = owner.update(cx, |sheet, cx| sheet.sort_preview(id, &name, w, cx));
            })
            .into_any_element()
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
            .font_family(cx.theme().mono_font_family.clone())
            .text_sm()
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
    fn worksheet_results_have_no_server_page() {
        let grid = Grid::new(QueryResult::default());
        assert!(grid.page().is_none());
        assert!(matches!(grid.headers, Headers::Local));
    }

    #[test]
    fn column_width_fits_wide_characters_and_caps_long_values() {
        let grid = Grid::new(QueryResult {
            columns: ["a", "customer", "description"]
                .map(|n| (n.into(), String::new()))
                .into(),
            rows: vec![vec!["1".into(), "東".repeat(8), "x".repeat(1000)]],
            ..Default::default()
        });
        assert_eq!(
            [0, 1, 2].map(|ix| px(grid.column_width(ix))),
            [px(96.), px(156.), px(410.)]
        );
    }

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

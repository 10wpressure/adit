mod sort;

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

use std::ops::Range;
use unicode_width::UnicodeWidthChar as _;

type Cell = (usize, usize);

enum Headers {
    Local(Option<(usize, bool)>),
    Preview(TablePage, WeakEntity<Worksheet>),
}

// A rectangle may split into separate rows when the order changes.
struct Selection {
    anchor: Cell,
    end: Cell,
    rows: Vec<bool>,
}

impl Selection {
    fn columns(&self) -> std::ops::RangeInclusive<usize> {
        let (a, b) = (self.anchor.1, self.end.1);
        a.min(b)..=a.max(b)
    }
}

pub(super) struct Grid {
    data: QueryResult,
    headers: Headers,
    order: Vec<usize>,
    selection: Option<Selection>,
}

impl Grid {
    pub fn new(data: QueryResult) -> Self {
        Self {
            order: (0..data.rows.len()).collect(),
            data,
            headers: Headers::Local(None),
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
            Headers::Local(_) => None,
            Headers::Preview(page, _) => Some(page),
        }
    }

    pub fn filtered(&self, db: &adit::db::Db) -> anyhow::Result<TablePage> {
        let Some(cell) = self.selection.as_ref().filter(|s| s.anchor == s.end) else {
            anyhow::bail!("Select one cell to filter by its value");
        };
        self.page()
            .ok_or_else(|| anyhow::anyhow!("Select a table preview"))?
            .filtered(db, &self.data, cell.anchor)
    }

    fn sort_local(&mut self, col: usize) {
        let Headers::Local(current) = &mut self.headers else {
            return;
        };
        *current = match *current {
            Some((i, true)) if i == col => None,
            Some((i, false)) if i == col => Some((col, true)),
            _ => Some((col, false)),
        };
        // Stable ties and clearing the sort both use the original result order.
        self.order.clear();
        self.order.extend(0..self.data.rows.len());
        if let Some((_, descending)) = *current {
            sort::order(&self.data, col, descending, &mut self.order);
        }
    }

    fn select(&mut self, (row, col): Cell, extend: bool) {
        let end = (self.order[row], col);
        let anchor = self
            .selection
            .as_ref()
            .filter(|_| extend)
            .map_or(end, |s| s.anchor);
        let start = if anchor == end {
            row
        } else {
            self.order
                .iter()
                .position(|&i| i == anchor.0)
                .unwrap_or(row)
        };
        let mut rows = vec![false; self.order.len()];
        for &source in &self.order[start.min(row)..=start.max(row)] {
            rows[source] = true;
        }
        self.selection = Some(Selection { anchor, end, rows });
    }

    fn warning(&self, source: usize, col: usize) -> Option<&'static str> {
        let cell = (source, col);
        // Adapters append cell marks in source row and column order.
        [
            (&self.data.unreadable, "Unreadable value"),
            (&self.data.not_text, "Invalid UTF-8"),
            (&self.data.truncated_cells, "Truncated value"),
        ]
        .into_iter()
        .find_map(|(cells, label)| cells.binary_search(&cell).is_ok().then_some(label))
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
        let selected = self.selection.as_ref()?;
        let (left, right) = if whole_row {
            (0, self.data.columns.len().checked_sub(1)?)
        } else {
            selected.columns().into_inner()
        };
        if selected.anchor.0 == selected.end.0 && left == right {
            return self.data.rows.get(selected.anchor.0)?.get(left).cloned();
        }
        let mut out = String::new();
        for (i, &row) in self.order.iter().filter(|&&r| selected.rows[r]).enumerate() {
            if i > 0 {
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
    fn visible_rows_changed(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        if self.page().is_none() {
            cx.notify();
        }
    }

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
        self.order
            .get(row)
            .and_then(|&source| self.data.rows.get(source))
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
        let (direction, preview) = match &self.headers {
            Headers::Preview(page, owner) => (page.direction(&name), Some(owner.clone())),
            Headers::Local(sort) => (sort.filter(|(i, _)| *i == col).map(|(_, desc)| desc), None),
        };
        let (arrow, action) = match direction {
            None => ("↕", "Sort ascending"),
            Some(false) => ("↑", "Sort descending"),
            Some(true) => ("↓", "Clear sort"),
        };
        let table = cx.weak_entity();
        let id = cx.entity_id();
        let label = format!("{action} · {name}");
        Button::new(("sort-column", col))
            .ghost()
            .compact()
            .w_full()
            .accessibility_label(label.clone())
            .tooltip(label)
            .child(div().flex_1().truncate().child(name.clone()))
            .child(arrow)
            .on_click(move |_, w, cx| {
                if let Some(owner) = &preview {
                    let _ = owner.update(cx, |sheet, cx| sheet.sort_preview(id, &name, w, cx));
                } else {
                    let _ = table.update(cx, |table, cx| {
                        table.delegate_mut().sort_local(col);
                        table.scroll_to_row(0, cx);
                    });
                }
            })
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let here = (row, col);
        let source = self.order[row];
        let selected = self
            .selection
            .as_ref()
            .is_some_and(|s| s.rows[source] && s.columns().contains(&col));
        let value = self.cell_text(row, col, cx);
        let is_null = self.data.is_null(source, col);
        let warning = self.warning(source, col);
        let label = if is_null { "SQL NULL" } else { &value };
        div()
            .id(("result-cell", col))
            .role(gpui_kit::Role::Cell)
            .aria_label(format!(
                "{}: {}",
                self.data.columns[col].0,
                warning.map_or_else(|| label.to_owned(), |w| format!("{w} · {label}"))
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
            .when_some(warning, |d, reason| {
                d.text_color(cx.theme().warning)
                    .child("⚠ ")
                    .tooltip(move |w, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(reason).build(w, cx)
                    })
            })
            .font_family(cx.theme().mono_font_family.clone())
            .text_sm()
            .child(value)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, e: &gpui_kit::MouseDownEvent, w, cx| {
                    w.focus(&table.focus_handle(cx), cx);
                    table.delegate_mut().select(here, e.modifiers.shift);
                    cx.notify();
                }),
            )
            .on_mouse_move(
                cx.listener(move |table, e: &gpui_kit::MouseMoveEvent, _, cx| {
                    if e.pressed_button == Some(MouseButton::Left)
                        && let Some(selection) = &table.delegate().selection
                        && selection.end != (source, col)
                    {
                        table.delegate_mut().select(here, true);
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
        assert!(matches!(grid.headers, Headers::Local(None)));
    }

    #[test]
    fn sorting_crosses_pages_and_preserves_selection_and_marks() {
        let mut data = QueryResult {
            columns: vec![("id".into(), "INT8".into()), ("id".into(), "TEXT".into())],
            ..Default::default()
        };
        for i in 0..405 {
            let id = 9_007_199_254_740_992_u64 + (202 - i / 2);
            data.push_row(vec![id.to_string(), i.to_string()], vec![]);
        }
        data.unreadable.push((402, 1));
        data.rows[402][1].clear();
        data.truncated_cells.push((403, 1));
        data.not_text.push((404, 1));
        let mut grid = Grid::new(data);
        grid.select((403, 1), false);
        grid.select((404, 1), true);
        grid.sort_local(0);
        assert_eq!(&grid.order[..3], &[404, 402, 403]);
        assert_eq!(grid.warning(grid.order[0], 1), Some("Invalid UTF-8"));
        assert_eq!(grid.warning(grid.order[1], 1), Some("Unreadable value"));
        assert_eq!(grid.warning(grid.order[2], 1), Some("Truncated value"));
        assert_eq!(grid.copy(false).as_deref(), Some("404\n403"));
        grid.select((0, 1), false);
        assert_eq!(grid.copy(true).as_deref(), Some("9007199254740992\t404"));
        grid.sort_local(0);
        assert_eq!(&grid.order[401..], &[401, 402, 403, 404]);
        assert_eq!(grid.copy(false).as_deref(), Some("404"));
        grid.sort_local(0);
        assert!(grid.order.iter().copied().eq(0..405));
        assert!(grid.page().is_none());
    }

    #[test]
    fn text_ids_and_nulls_use_the_source_column_even_with_duplicate_names() {
        let mut data = QueryResult {
            columns: vec![("id".into(), "TEXT".into()), ("id".into(), "TEXT".into())],
            ..Default::default()
        };
        for (i, text) in ["NULL", "2", "10", "NULL"].iter().enumerate() {
            data.push_row(
                vec![i.to_string(), (*text).into()],
                if i == 0 { vec![1] } else { vec![] },
            );
        }
        let mut grid = Grid::new(data);
        grid.sort_local(1);
        assert_eq!(grid.order, [2, 1, 3, 0]);
        assert!(grid.data.is_null(grid.order[3], 1));
        assert!(!grid.data.is_null(grid.order[2], 1));
        grid.select((1, 0), false);
        grid.select((2, 1), true);
        assert_eq!(grid.copy(false).as_deref(), Some("1\t2\n3\tNULL"));
        grid.sort_local(1);
        assert_eq!(grid.order, [0, 3, 1, 2]);
        assert_eq!(grid.copy(false).as_deref(), Some("3\tNULL\n1\t2"));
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
        grid.select((1, 2), false);
        grid.select((0, 1), true);
        assert_eq!(
            grid.copy(false).as_deref(),
            Some("1\t\"a\tb\"\nNULL\t\"q\"\"\"")
        );
        grid.select((0, 2), false);
        assert_eq!(grid.copy(false).as_deref(), Some("a\tb"));
        assert_eq!(grid.copy(true).as_deref(), Some("omit\t1\t\"a\tb\""));
    }
}

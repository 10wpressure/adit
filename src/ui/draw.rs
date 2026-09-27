//! Rendering. Column widths are computed when a result arrives, never per
//! frame: ratatui's layout solver is superlinear, and 40 `Min` constraints
//! never completed a single frame.

use super::App;
use crate::config::Config;
use crate::db::{Access, QueryResult};
use crate::ui::catalog::Node;
use crate::ui::keys::Focus;
use edtui::{EditorMode, EditorView};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Flex, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, List, ListItem, Paragraph, Row, Table},
};
use unicode_width::UnicodeWidthStr;

const MIN_COL: u16 = 4;
const MAX_COL: u16 = 40;

/// Make a cell safe to put on a terminal.
///
/// A control character written straight through moves the terminal's cursor
/// somewhere ratatui does not know about: a literal TAB jumps to the next tab
/// stop, so everything after it on that line lands in the wrong cells. Since
/// the diff only re-sends cells ratatui thinks have changed, the damage then
/// survives every later frame until something forces a full repaint — which
/// is why it looked like leftover glyphs that a resize cleaned up.
///
/// Escapes rather than the Control Pictures block: `␉` is one more glyph a
/// font may not have, and the point here is to stop guessing what the
/// terminal will do with a character. The stored value is untouched, so a
/// copy still yields the exact cell.
pub fn display(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(needs_escaping) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if needs_escaping(c) => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn needs_escaping(c: char) -> bool {
    // C0, DEL and C1. Everything else is the terminal's business.
    c.is_control() || ('\u{80}'..='\u{9f}').contains(&c)
}

pub fn column_widths(r: &QueryResult) -> Vec<u16> {
    r.columns
        .iter()
        .enumerate()
        .map(|(i, (name, ty))| {
            // display width, not char count: emoji and CJK take two cells,
            // and undercounting leaves stale glyphs behind on redraw
            let header = display(name).width() + display(ty).width() + 1;
            let widest = r
                .rows
                .iter()
                .filter_map(|row| row.get(i))
                // the escaped form is what gets drawn, so it is what has to fit
                .map(|c| display(c).width())
                .max()
                .unwrap_or(0);
            // bounded by MAX_COL immediately below, so the cast cannot lose
            // anything that matters
            #[allow(clippy::cast_possible_truncation)]
            let w = header.max(widest).min(MAX_COL as usize) as u16;
            w.clamp(MIN_COL, MAX_COL)
        })
        .collect()
}

/// How many columns fit from `offset`, given the available width.
pub fn visible_cols(widths: &[u16], offset: usize, avail: u16) -> usize {
    let mut used = 0u16;
    let mut n = 0usize;
    for w in widths.iter().skip(offset) {
        let next = used.saturating_add(w + 1);
        if next > avail && n > 0 {
            break;
        }
        used = next;
        n += 1;
    }
    n.max(1)
}

fn border(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(34), Constraint::Min(20)])
        .split(f.area());
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(35),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(cols[1]);

    draw_catalog(f, app, cols[0]);
    draw_editor(f, app, right[0]);
    draw_results(f, app, right[1]);
    draw_status(f, app, right[2]);
    if app.picker.is_some() {
        draw_picker(f, app);
    }
    // drawn last and over everything: while a question is pending it is the
    // only thing the keyboard talks to
    if let Some(c) = &app.confirm {
        draw_confirm(f, &c.question);
    }
}

fn draw_confirm(f: &mut Frame, question: &str) {
    #[allow(clippy::cast_possible_truncation)]
    let area = centred(f.area(), (question.width() + 4).clamp(24, 80) as u16, 3);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Line::from(question).bold())
            .centered()
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Red))
                    .title(" confirm "),
            ),
        area,
    );
}

fn draw_catalog(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Catalog;
    let title = format!(" catalog · {} ", app.active);
    let cat = app.catalog_mut();
    let items: Vec<ListItem> = cat
        .nodes
        .iter()
        .map(|n| match n {
            // a table name is server-supplied text like any other
            Node::Database { name, expanded } => ListItem::new(Line::from(format!(
                "{} {}",
                if *expanded { "▾" } else { "▸" },
                display(name)
            ))),
            Node::Table { name, .. } => {
                ListItem::new(Line::from(format!("   {}", display(name))).dim())
            }
        })
        .collect();
    f.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border(focused))
                    .title(title),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        area,
        &mut cat.state,
    );
}

fn draw_editor(f: &mut Frame, app: &mut App, area: Rect) {
    let mode = match app.editor.mode {
        EditorMode::Normal => "NORMAL",
        EditorMode::Insert => "INSERT",
        EditorMode::Visual => "VISUAL",
        EditorMode::Search => "SEARCH",
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border(app.focus == Focus::Editor))
        .title(format!(" query · {mode} "));
    let inner = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(EditorView::new(&mut app.editor), inner);
}

fn draw_results(f: &mut Frame, app: &mut App, area: Rect) {
    // only lay out the columns that fit; see column_widths
    let avail = area.width.saturating_sub(2);
    let ncols = visible_cols(&app.widths, app.col_offset, avail);
    let lo = app.col_offset.min(app.widths.len());
    let hi = (lo + ncols).min(app.widths.len());

    let widths: Vec<Constraint> = app.widths[lo..hi]
        .iter()
        .map(|w| Constraint::Length(*w))
        .collect();
    let header = Row::new(
        app.result.columns[lo..hi.min(app.result.columns.len())]
            .iter()
            .map(|(n, t)| {
                Cell::from(Line::from(vec![
                    Span::from(display(n).into_owned()).bold(),
                    Span::from(format!(" {}", display(t))).dim(),
                ]))
            })
            .collect::<Vec<_>>(),
    );
    let rows: Vec<Row> = app
        .result
        .rows
        .iter()
        .map(|r| {
            Row::new(
                r.get(lo..hi.min(r.len()))
                    .unwrap_or(&[])
                    .iter()
                    .map(|c| Cell::from(display(c).into_owned()))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();

    let title = if app.widths.is_empty() {
        " results ".to_string()
    } else if app.result_from == app.active {
        format!(" results · cols {}-{}/{} ", lo + 1, hi, app.widths.len())
    } else {
        // never let one connection's grid pass for another's
        format!(" results · from {} ", app.result_from)
    };
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border(app.focus == Focus::Results))
                    .title(title),
            ),
        area,
        &mut app.table,
    );
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let hints = match app.focus {
        Focus::Catalog => {
            "j/k move  ⏎ open  r reload  ^E run  ^P profile  ^R ro/rw  ⇥ pane  q quit"
        }
        Focus::Editor => match app.editor.mode {
            EditorMode::Insert => "esc normal  ^E run  ^P profile  ^R ro/rw  ⇥ pane",
            _ => "i insert  hjkl move  ^E run  ^P profile  ^R ro/rw  ⇥ pane",
        },
        Focus::Results => "j/k row  h/l column  ^E run  ^P profile  ^R ro/rw  ⇥ pane  q quit",
    };
    let left = if app.busy {
        Span::from(" ⟳ ").fg(Color::Yellow)
    } else {
        Span::from(" • ").fg(Color::Green)
    };
    // read-only is the state worth trusting, so it is the one drawn calmly;
    // a connection that can write says so in a colour that stops the eye
    let access = Span::from(format!("{} ", app.access.label())).fg(match app.access {
        Access::ReadOnly => Color::Cyan,
        Access::ReadWrite => Color::Red,
    });
    let mut spans = vec![left, Span::from(format!("{} ", app.active)).bold()];
    if app
        .profiles
        .iter()
        .any(|r| r.name == app.active && r.production)
    {
        spans.push(Span::from("PROD ").bg(Color::Red).fg(Color::White).bold());
    }
    spans.extend([
        access,
        Span::from(app.status.clone()),
        Span::from("   "),
        Span::from(hints).dim(),
    ]);
    f.render_widget(
        Paragraph::new(Line::from(spans)).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn draw_picker(f: &mut Frame, app: &mut App) {
    let Some(picker) = app.picker.as_mut() else {
        return;
    };
    let rows = &picker.rows;
    // with one profile there is nothing to switch to, and the reason is
    // almost always that there is no config file yet — say so here rather
    // than leaving a one-item list to explain itself
    let hint = (rows.len() <= 1).then(|| {
        format!(
            "no other profiles — add them in {}",
            Config::path().display()
        )
    });
    let width = rows
        .iter()
        .map(|r| r.name.width() + 12)
        .chain(hint.iter().map(|h| h.width() + 4))
        .max()
        .unwrap_or(30)
        .clamp(30, 90);
    #[allow(clippy::cast_possible_truncation)]
    let height = rows.len() as u16 + 2 + u16::from(hint.is_some());
    #[allow(clippy::cast_possible_truncation)]
    let area = centred(f.area(), width as u16, height);

    let items: Vec<ListItem> = rows
        .iter()
        .map(|r| {
            let mut spans = vec![
                Span::from(if r.name == app.active { "● " } else { "  " }),
                Span::from(r.name.clone()),
            ];
            if r.production {
                spans.push(Span::from("  PROD").fg(Color::Red).bold());
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    f.render_widget(Clear, area);
    if let Some(hint) = hint {
        let [list, note] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);
        f.render_widget(
            Paragraph::new(Line::from(hint).dim()),
            note.inner(ratatui::layout::Margin::new(1, 0)),
        );
        render_profiles(f, items, list, &mut picker.state);
        return;
    }
    render_profiles(f, items, area, &mut picker.state);
}

fn render_profiles(
    f: &mut Frame,
    items: Vec<ListItem>,
    area: Rect,
    state: &mut ratatui::widgets::ListState,
) {
    f.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(" profiles · ⏎ switch  esc close "),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        area,
        state,
    );
}

fn centred(area: Rect, w: u16, h: u16) -> Rect {
    let [row] = Layout::horizontal([Constraint::Length(w.min(area.width))])
        .flex(Flex::Center)
        .areas(area);
    let [cell] = Layout::vertical([Constraint::Length(h.min(area.height))])
        .flex(Flex::Center)
        .areas(row);
    cell
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_visible_columns_are_laid_out() {
        let w = vec![20u16; 100];
        // 160 wide: a handful fit, never all 100
        let n = visible_cols(&w, 0, 160);
        assert!(n > 0 && n < 12, "expected a small window, got {n}");
        // always at least one, even if it overflows
        assert_eq!(visible_cols(&[200], 0, 10), 1);
    }

    /// `chars().count()` undercounts CJK and emoji, which occupy two terminal
    /// cells each. Undersized columns leave stale glyphs behind.
    #[test]
    fn wide_characters_are_measured_in_cells_not_chars() {
        let r = QueryResult {
            columns: vec![("c".into(), "String".into())],
            rows: vec![vec!["日本語".into()], vec!["🙂🧪🚀".into()]],
            ..Default::default()
        };
        let w = column_widths(&r);
        // three CJK chars = six cells; header "c String" = eight
        assert!(w[0] >= 8, "width {} is narrower than the content", w[0]);
        assert_eq!("日本語".chars().count(), 3);
        assert_eq!(UnicodeWidthStr::width("日本語"), 6);
        assert_eq!(UnicodeWidthStr::width("🙂🧪🚀"), 6);
    }

    #[test]
    fn ascii_width_is_unchanged() {
        let r = QueryResult {
            columns: vec![("name".into(), "String".into())],
            rows: vec![vec!["alpha".into()], vec!["beta".into()]],
            ..Default::default()
        };
        // "name" + " " + "String" = 11
        assert_eq!(column_widths(&r)[0], 11);
    }
}

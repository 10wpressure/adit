//! Rendering. Column widths are computed when a result arrives, never per
//! frame: ratatui's layout solver is superlinear, and 40 `Min` constraints
//! never completed a single frame.

use super::{App, TabAction};
use crate::db::{Access, QueryResult};
use crate::ui::catalog::{self, Node};
use crate::ui::keys::Focus;
use crate::ui::theme::Palette;
use crate::ui::workspace;
use edtui::{EditorMode, EditorView};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Flex, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState,
        Wrap,
    },
};
use unicode_width::UnicodeWidthStr;

/// Everything the results pane's appearance depends on. A tuple because
/// it is only ever compared, never read.
type ResultsKey = (
    u64,
    usize,
    usize,
    usize,
    bool,
    (bool, usize, usize),
    u16,
    u16,
);

/// What each pane's appearance depends on, as of the last frame.
///
/// `always_redraw` exists because ratatui's diff leaves the trailing half of
/// a replaced wide glyph behind. Doing it every frame also re-sent panes
/// nobody had touched — 2.7 kB on an idle frame, and roughly nine tenths of
/// every keystroke in the editor. A pane is now re-sent only when one of
/// these changes; otherwise the ordinary diff handles it, which is right for
/// everything except that one case.
///
/// Missing a field here degrades to the ordinary diff, not to a wrong
/// picture — the safe direction for a cache key to be wrong in.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Drawn {
    results: ResultsKey,
    catalog: (u64, u64, usize, usize, bool, u16, u16),
}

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
/// Split a label so the characters the filter matched stand out. Without
/// this a fuzzy match looks like guesswork rather than a search.
///
/// `matched` indexes the *label* the filter scored, which for a table is
/// `database.name`; `shift` moves those onto the drawn row, which carries a
/// tree prefix and no database. A match inside the database part therefore
/// lands outside the drawn text and is simply not highlighted, which is
/// honest — the row does not show that text.
fn highlight(text: &str, matched: &[u32], shift: usize, theme: Palette) -> Vec<Span<'static>> {
    if matched.is_empty() {
        return vec![Span::from(text.to_owned())];
    }
    let hit: std::collections::BTreeSet<usize> =
        matched.iter().map(|m| *m as usize + shift).collect();
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut lit = false;
    for (i, c) in text.chars().enumerate() {
        let now = hit.contains(&i);
        if now != lit && !run.is_empty() {
            spans.push(styled(std::mem::take(&mut run), lit, theme));
        }
        lit = now;
        run.push(c);
    }
    if !run.is_empty() {
        spans.push(styled(run, lit, theme));
    }
    spans
}

fn styled(text: String, matched: bool, theme: Palette) -> Span<'static> {
    if matched {
        Span::styled(text, theme.match_hit())
    } else {
        Span::from(text)
    }
}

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

pub fn draw(f: &mut Frame, app: &mut App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(34), Constraint::Min(20)])
        .split(f.area());
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            if app.content.is_browse() {
                Constraint::Length(10)
            } else {
                Constraint::Percentage(35)
            },
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(cols[1]);

    app.mouse.catalog = cols[0];
    app.mouse.editor = right[0];
    app.mouse.results = right[1];

    draw_catalog(f, app, cols[0]);
    draw_editor(f, app, right[0]);
    draw_results(f, app, right[1]);
    draw_status(f, app, right[2]);
    draw_menu(f, app, right[0]);
    // the picker is modal, so it goes over everything and after everything
    draw_picker(f, app, f.area());
    draw_form(f, app, f.area());
    draw_leader(f, app, right[2]);
    // both panes draw server-supplied text, which may be wide; re-send
    // each only when it actually changed
    // The workspace's own epoch, not the active catalog's: a reply
    // landing in a *background* connection's subtree changes this pane
    // too, and keying on the active one would leave the wide-glyph
    // residue there with nothing to clear it.
    let catalog_now = (
        app.workspace.epoch,
        app.catalogs.values().map(|c| c.epoch).sum::<u64>(),
        app.workspace.selected(),
        app.workspace.state.offset(),
        app.focus == Focus::Catalog,
        cols[0].width,
        cols[0].height,
    );
    let menu_now = app.menu.as_ref().map_or((false, 0, 0), |m| {
        (true, m.state.selected().unwrap_or(0), m.items.len())
    });
    let results_now = (
        app.result_epoch,
        app.row,
        app.row_offset,
        app.col_offset,
        app.focus == Focus::Results,
        menu_now,
        right[1].width,
        right[1].height,
    );
    if catalog_now != app.drawn.catalog {
        always_redraw(f, cols[0]);
        app.drawn.catalog = catalog_now;
    }
    if results_now != app.drawn.results {
        always_redraw(f, right[1]);
        app.drawn.results = results_now;
    }

    // drawn last and over everything: while a question is pending it is the
    // only thing the keyboard talks to
    if let Some(c) = &app.confirm {
        draw_confirm(f, &c.question, app.theme);
    }
}

fn draw_confirm(f: &mut Frame, question: &str, theme: Palette) {
    // clamped to 24..=80 before the cast, so it always fits
    #[allow(clippy::cast_possible_truncation)]
    let area = centred(f.area(), (question.width() + 4).clamp(24, 80) as u16, 3);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Line::from(question).bold())
            .centered()
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(theme.alert())
                    .title(" confirm "),
            ),
        area,
    );
}

/// A filter over whatever happens to be open looks authoritative and is
/// not. With connections as roots there are two ways to be incomplete —
/// a database not expanded, and a connection not opened at all — and the
/// second is the easier one to forget.
/// What `m` and `-` left on a row: a star for a favourite, and for a
/// hidden row that `H` is showing, the whole row dimmed with a tag — so it
/// is plainly there to be put back, not part of the tree.
fn marked(
    spans: Vec<Span<'static>>,
    row: &workspace::Row,
    cached: bool,
    partial: bool,
    theme: Palette,
) -> Vec<Span<'static>> {
    let mut tags = Vec::new();
    if row.hidden {
        tags.push("hidden".to_string());
    }
    if partial {
        tags.push("partial".to_string());
    }
    if cached {
        tags.push("cached".to_string());
    }
    let mut spans = tagged(spans, &tags, !row.hidden, theme);
    if row.favourite {
        spans.push(Span::styled("  ★", theme.match_hit()));
    }
    spans
}

/// A catalog row with its tags after the name, dim, the way `ro` sits
/// after a connection: what it is, without crowding what it is called.
///
/// A row this role cannot read is dimmed whole, so it reads as there but
/// closed before anyone types a query against it. The filter's match
/// highlight is kept on top, since that is the reason the row is shown.
fn tagged(
    spans: Vec<Span<'static>>,
    tags: &[String],
    readable: bool,
    theme: Palette,
) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = if readable {
        spans
    } else {
        spans
            .into_iter()
            .map(|s| {
                let style = theme.hint().patch(s.style);
                s.style(style)
            })
            .collect()
    };
    for tag in tags {
        spans.push(Span::styled(format!("  {tag}"), theme.hint()));
    }
    spans
}

/// A database also carries the listing tags of a lone, lifted public schema.
fn listing_tags(cat: &catalog::Catalog, node: &Node) -> (bool, bool) {
    if !node.is_expanded() {
        return (false, false);
    }
    let parent = match node {
        Node::Database { name, .. } if cat.lifts(name) => catalog::Parent::schema(name, "public"),
        Node::Database { name, .. } => catalog::Parent::database(name),
        Node::Schema { database, name, .. } => catalog::Parent::schema(database, name),
        Node::Table { .. } => return (false, false),
    };
    let cached = !cat.stale.is_empty()
        && (cat.stale.contains(&node.key()) || cat.stale.contains(&parent.key()));
    let partial = cat.tables.get(&parent).is_some_and(|list| list.incomplete);
    (cached, partial)
}

/// Enough of a failure to recognise it on one row. The whole chain
/// stays in the status line, where it can be copied with `␣y`.
fn failure_spans(f: &catalog::Failure, theme: Palette) -> [Span<'static>; 2] {
    [
        Span::styled("  ✗ ", theme.alert()),
        Span::styled(
            display(&f.shown(catalog::unix_now())).into_owned(),
            theme.alert(),
        ),
    ]
}

/// The failure a node's row answers for: its own, or for a database, that
/// of a `public` drawn in its place.
pub(crate) fn failure_of<'a>(
    cat: &'a catalog::Catalog,
    node: &Node,
) -> Option<&'a catalog::Failure> {
    cat.failures.get(&node.key()).or_else(|| match node {
        Node::Database { name, .. } if cat.lifts(name) => {
            cat.failures.get(&vec![name.clone(), "public".to_owned()])
        }
        _ => None,
    })
}

fn first_line(why: &str) -> String {
    let line = why.lines().next().unwrap_or(why);
    match line.char_indices().nth(40) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_string(),
    }
}

fn catalog_title(app: &App) -> String {
    let Some(f) = app.workspace.filter.as_ref() else {
        return " connections ".to_string();
    };
    let shut = app
        .profiles
        .iter()
        .filter(|p| !app.dbs.contains_key(&p.name))
        .count();
    let (opened, databases) = app.catalogs.values().fold((0, 0), |(o, d), c| {
        let dbs = c
            .nodes
            .iter()
            .filter(|n| matches!(n, Node::Database { .. }))
            .count();
        let open = c
            .nodes
            .iter()
            .filter(|n| matches!(n, Node::Database { expanded: true, .. }))
            .count();
        (o + open, d + dbs)
    });
    let mut caveat = String::new();
    if opened < databases {
        caveat = format!(" · {opened} of {databases} databases opened");
    }
    if shut > 0 {
        use std::fmt::Write;
        let _ = write!(caveat, " · {shut} not connected");
    }
    // the bar is where typing goes, so the title says whether it still
    // does: a cursor while it is taking keys, nothing once it is held
    let cursor = if f.typing { "▏" } else { "" };
    format!(" /{}{cursor}{caveat} ", f.query)
}

/// One connection, with everything about its state on the row.
/// A `[groups]` heading: open or shut, how many connections are in it,
/// and what every one of them is at least — `prod` and `ro` on the group
/// itself, so they show while it is folded shut.
fn group_row(app: &App, name: &str, row: &workspace::Row, theme: Palette) -> ListItem<'static> {
    let members: Vec<&crate::conn::ProfileRow> = app
        .profiles
        .iter()
        .filter(|p| p.group.as_ref().is_some_and(|g| g.name == name))
        .collect();
    let arrow = if app.workspace.is_group_collapsed(name) {
        "▸"
    } else {
        "▾"
    };
    let mut spans = highlight(
        &format!("{arrow} {}", display(name)),
        &row.matched,
        2,
        theme,
    );
    spans.push(Span::styled(format!("  {}", members.len()), theme.hint()));
    let group = members.first().and_then(|p| p.group.as_ref());
    if group.is_some_and(|g| g.read_only) {
        spans.push(Span::styled("  ro", theme.access(Access::ReadOnly)));
    }
    if group.is_some_and(|g| g.production) {
        spans.push(Span::styled("  prod", theme.production_mark()));
    }
    ListItem::new(Line::from(spans))
}

/// `grouped`: drawn under a group heading, so set in by two columns.
fn connection_row(
    app: &App,
    profile: &str,
    theme: Palette,
    active: &str,
    grouped: bool,
) -> ListItem<'static> {
    let open = app.dbs.contains_key(profile);
    let live = app.workspace.live(profile, open);
    let production = app
        .profiles
        .iter()
        .any(|p| p.name == profile && p.production);
    let expanded = app.workspace.is_expanded(profile);
    let mut spans = vec![
        Span::raw(match (open, expanded) {
            (true, true) => "▾ ",
            (true, false) => "▸ ",
            // nothing to expand yet; ⏎ is what opens it
            (false, _) => "· ",
        }),
        Span::styled(
            display(profile).into_owned(),
            if profile == active {
                theme.border(true)
            } else {
                Style::default()
            },
        ),
    ];
    // what this connection may do, on the row, so the pane
    // never has to be trusted on faith
    if open {
        let access = app
            .dbs
            .get(profile)
            .map_or(Access::ReadOnly, |d| d.access());
        spans.push(Span::styled(
            match access {
                Access::ReadOnly => "  ro",
                Access::ReadWrite => "  rw",
            },
            theme.access(access),
        ));
    } else if let Some(why) = app.failed.get(profile) {
        // A connection that will not open stays a row and
        // says why. The status line said it once and the
        // next keystroke erased it, which left a dead row
        // with no explanation attached to it.
        spans.push(Span::styled("  ✗ ", theme.alert()));
        spans.push(Span::styled(
            display(&first_line(why)).into_owned(),
            theme.alert(),
        ));
    } else if live == workspace::Live::Idle {
        // closed by the idle sweep: it reopens on use, which
        // an unopened one has yet to be asked to do
        spans.push(Span::styled("  idle", theme.hint()));
    }
    // its databases came from the disk cache and the server has not
    // answered yet
    if app
        .catalogs
        .get(profile)
        .is_some_and(|c| c.stale.contains(&Vec::new()))
    {
        spans.push(Span::styled("  cached", theme.hint()));
    }
    if production {
        spans.push(Span::styled("  prod", theme.production_mark()));
    }
    if grouped {
        spans.insert(0, Span::raw("  "));
    }
    ListItem::new(Line::from(spans))
}

fn draw_catalog(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Catalog;
    let theme = app.theme;
    let active = app.active.clone();
    app.rebuild_workspace();

    let title = catalog_title(app);

    let mut items: Vec<ListItem> = Vec::new();
    for row in app.workspace.rows() {
        match row.kind {
            workspace::RowKind::Group(ref name) => items.push(group_row(app, name, row, theme)),
            workspace::RowKind::Connection => {
                items.push(connection_row(
                    app,
                    &row.profile,
                    theme,
                    &active,
                    row.group.is_some(),
                ));
            }
            workspace::RowKind::Node(i) => {
                let Some(node) = app.catalogs.get(&row.profile).and_then(|c| c.nodes.get(i)) else {
                    continue;
                };
                let spans = match node {
                    // a table name is server-supplied text like any other
                    Node::Database { name, expanded } => highlight(
                        &format!("  {} {}", if *expanded { "▾" } else { "▸" }, display(name)),
                        &row.matched,
                        4,
                        theme,
                    ),
                    Node::Schema {
                        name,
                        expanded,
                        readable,
                        ..
                    } => {
                        let spans = highlight(
                            &format!(
                                "     {} {}",
                                if *expanded { "▾" } else { "▸" },
                                display(name)
                            ),
                            &row.matched,
                            7,
                            theme,
                        );
                        let tags = if *readable {
                            Vec::new()
                        } else {
                            vec![crate::db::NO_ACCESS.to_string()]
                        };
                        tagged(spans, &tags, *readable, theme)
                    }
                    // indented by its own depth, so a schema's tables do
                    // not line up with a database's — less one level where
                    // the schema row is left out
                    Node::Table {
                        name,
                        kind,
                        readable,
                        ..
                    } => {
                        let indent = 5 + (node.depth() - usize::from(row.lifted)) * 2;
                        let spans = highlight(
                            &format!("{:indent$}{}", "", display(name)),
                            &row.matched,
                            indent,
                            theme,
                        );
                        let tags = crate::db::Relation {
                            name: String::new(),
                            kind: *kind,
                            readable: *readable,
                        }
                        .tags();
                        tagged(spans, &tags, *readable, theme)
                    }
                };
                let (cached, partial) = listing_tags(&app.catalogs[&row.profile], node);
                let mut spans = marked(spans, row, cached, partial, theme);
                // a row that would not open says why, as a connection does
                if let Some(f) = failure_of(&app.catalogs[&row.profile], node) {
                    spans.extend(failure_spans(f, theme));
                }
                if row.group.is_some() {
                    spans.insert(0, Span::raw("  "));
                }
                items.push(ListItem::new(Line::from(spans)));
            }
        }
    }

    f.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(theme.border(focused))
                    .title(title),
            )
            .highlight_style(theme.selection(focused)),
        area,
        &mut app.workspace.state,
    );
}

/// ` query  1 [2] 3 · NORMAL `, or ` query · NORMAL ` with one tab.
///
/// Every tab is drawn, with the current one marked, rather than a bare
/// `2/3`: the count told you where you were and not what else existed, so
/// a query parked in another tab was invisible and `␣w` felt like it had
/// eaten it. Reported that way, and this is half the answer — the other
/// half is that closing a tab with a query in it now asks.
///
/// In the title row, so it costs no height. A tab bar would spend a line
/// of the editor permanently, and the panes are already three deep on a
/// laptop.
fn tab_title(app: &mut App, mode: &str, area: Rect) -> Line<'static> {
    app.mouse.tabs.clear();
    let (at, of) = app.tab_position();
    let mouse = app.mouse.enabled;
    if of <= 1 && !mouse {
        return Line::from(format!(" query · {mode} "));
    }
    let numbers = app.tab_numbers();
    let theme = app.theme;
    let mut spans = vec![Span::raw(" query ")];
    let mut x = area.x.saturating_add(8);
    let mut button = |action, label, style| {
        if area.height > 0 && x.saturating_add(3) <= area.right().saturating_sub(1) {
            app.mouse.tabs.push((Rect::new(x, area.y, 3, 1), action));
            spans.push(Span::styled(label, style));
            x += 3;
        }
    };
    if mouse {
        button(TabAction::New, " + ".into(), theme.hint());
        button(TabAction::Close, " × ".into(), theme.hint());
    }
    for n in numbers {
        let style = if n == at {
            theme.selection(true)
        } else {
            theme.hint()
        };
        button(TabAction::Go(n), format!(" {n} "), style);
    }
    spans.push(Span::raw(format!(" · {mode} ")));
    Line::from(spans)
}

fn draw_editor(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(mode) = app.editor_mode() else {
        let title = tab_title(app, "Browse", area);
        let text = match &app.content {
            super::Content::Browse(page) => page.summary(&app.result, app.row, app.col_offset),
            _ => "Connection changed · press b on a table to browse again, or ␣x to close this tab"
                .into(),
        };
        f.render_widget(
            Paragraph::new(text).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(app.theme.border(app.editing_browse()))
                    .title(title),
            ),
            area,
        );
        return;
    };
    let mode = match mode {
        EditorMode::Normal => "NORMAL",
        EditorMode::Insert => "INSERT",
        EditorMode::Visual => "VISUAL",
        EditorMode::Search => "SEARCH",
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(app.theme.border(app.focus == Focus::Editor))
        .title(tab_title(app, mode, area));
    let inner = block.inner(area);
    f.render_widget(block, area);

    // relexed per frame: a query is a kilobyte at most, and the alternative
    // is a cache that can disagree with the buffer
    let text = app.sql();
    let Some(tab) = app.content.as_sql_mut() else {
        return;
    };
    tab.editor.highlights = crate::ui::sql::highlights(&text, app.theme);
    let view = EditorView::new(&mut tab.editor).theme(app.theme.editor_theme());
    f.render_widget(view, inner);
}

/// The completion menu.
///
/// Anchored under the editor rather than to the cursor. edtui keeps
/// `cursor_screen_position` `pub(crate)`, so the cursor's place on screen
/// is not knowable from out here, and a popup placed from `cursor.row`
/// alone lands in the wrong place the moment the buffer scrolls. Under
/// the pane is always right; a getter upstream would make it prettier.
fn draw_menu(f: &mut Frame, app: &mut App, editor: Rect) {
    let Some(menu) = app.menu.as_mut() else {
        return;
    };
    // Waiting on a column fetch. Without this the menu draws nothing at
    // all until the reply lands, which is indistinguishable from the key
    // not having worked — and, if the fetch fails, from it never working.
    let waiting = menu.items.is_empty() && !menu.pending.is_empty();
    if menu.items.is_empty() && !waiting {
        return;
    }
    let rows = u16::try_from(menu.items.len().max(1))
        .unwrap_or(u16::MAX)
        .min(8);
    let width = menu
        .items
        .iter()
        .take(64)
        .map(|c| c.text.chars().count() + c.detail.chars().count() + 4)
        .max()
        .unwrap_or(21);
    let width = u16::try_from(width)
        .unwrap_or(40)
        .clamp(16, 48)
        .min(editor.width);
    let area = Rect {
        x: editor.x,
        y: editor.y + editor.height,
        width,
        height: (rows + 2).min(f.area().height.saturating_sub(editor.y + editor.height)),
    };
    if area.height < 3 {
        return;
    }

    let items: Vec<ListItem> = if waiting {
        vec![ListItem::new(Span::styled(
            "fetching columns…",
            app.theme.hint(),
        ))]
    } else {
        menu.items
            .iter()
            .map(|c| {
                ListItem::new(Line::from(vec![
                    Span::raw(display(&c.text).into_owned()),
                    Span::styled(format!("  {}", display(&c.detail)), app.theme.hint()),
                ]))
            })
            .collect()
    };

    f.render_widget(Clear, area);
    f.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(app.theme.border(true))
                    .title(" complete "),
            )
            .highlight_style(app.theme.selection(true)),
        area,
        &mut menu.state,
    );
}

/// The picker: prompt, ranked list, and how much of the catalog it has.
///
/// Modal and centred rather than a pane, because it is a thing you are
/// doing rather than a thing you are looking at, and because an overlay
/// gets its own keymap — no argument about who owns `␣` or `q`.
fn draw_picker(f: &mut Frame, app: &App, screen: Rect) {
    use std::fmt::Write;

    let Some(p) = app.picker.as_ref() else {
        return;
    };
    let area = centred(
        screen,
        screen.width.saturating_sub(8).min(100),
        screen.height * 3 / 4,
    );
    f.render_widget(Clear, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(3)])
        .split(area);

    // What it is searching, so "nothing matches" can be told apart from
    // "it has not finished looking" and from "that database is not open".
    // The last is not a detail: on Postgres a connection cannot read
    // another database at all, so those tables are genuinely unsearchable
    // until it is opened, and a picker that did not say so would look like
    // it had searched them.
    let mut scope = format!(" {} tables", p.total());
    if p.pending() > 0 {
        let _ = write!(scope, " · indexing {} more", p.pending());
    }
    let shut = app.unindexed_databases();
    if shut > 0 {
        let _ = write!(scope, " · {shut} databases not open");
    }
    for note in app.index_notes.values() {
        let _ = write!(scope, " · {note}");
    }
    scope.push(' ');
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(format!("> {}", display(p.query()))),
            Span::styled("▏", app.theme.hint()),
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(app.theme.border(true))
                .title(" find ")
                .title_bottom(Span::styled(scope, app.theme.hint())),
        ),
        rows[0],
    );

    // The preview is the half that makes a picker better than a list, and
    // it is also the half that costs a round trip, so it is dropped rather
    // than squeezed when there is no room for both.
    let (list_area, preview_area) = if rows[1].width >= 80 {
        let halves = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(rows[1]);
        (halves[0], Some(halves[1]))
    } else {
        (rows[1], None)
    };

    let window = list_area.height.saturating_sub(2) as usize;
    let first = p.at().saturating_sub(window.saturating_sub(1));
    let items: Vec<ListItem> = p
        .hits()
        .iter()
        .skip(first)
        .take(window.max(1))
        .map(|h| {
            let c = p.candidate(h);
            ListItem::new(Line::from(highlight(&c.label, &h.matched, 0, app.theme)))
        })
        .collect();

    let title = if p.hits().is_empty() && p.pending() > 0 {
        " looking… ".to_string()
    } else {
        format!(" {} of {} ", p.hits().len().min(p.at() + 1), p.hits().len())
    };
    f.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(app.theme.border(true))
                    .title(title),
            )
            .highlight_style(app.theme.selection(true)),
        list_area,
        &mut ListState::default().with_selected(p.at().checked_sub(first)),
    );

    if let Some(area) = preview_area {
        draw_preview(f, app, area);
    }
}

/// The highlighted table's columns.
///
/// Structure, never rows. Telescope previews a file read, which is free;
/// this is a query, so it shows the catalog lookup `s` makes and never
/// touches the data — moving the cursor must not become a scan of
/// somebody's production table.
fn draw_preview(f: &mut Frame, app: &App, area: Rect) {
    let Some(what) = app.selected_preview() else {
        return;
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(app.theme.border(false))
        .title(format!(
            " {}.{} ",
            display(&what.qualifier),
            display(&what.name)
        ));

    let body = match app.previews.get(&what) {
        Some(Ok(r)) => r
            .rows
            .iter()
            .map(|row| {
                let name = row.first().map_or("", String::as_str);
                let kind = row.get(1).map_or("", String::as_str);
                let key = row.get(3).map_or("", String::as_str);
                Line::from(vec![
                    Span::raw(display(name).into_owned()),
                    Span::styled(format!("  {}", display(kind)), app.theme.hint()),
                    Span::styled(
                        if key.is_empty() {
                            String::new()
                        } else {
                            format!("  {}", display(key))
                        },
                        app.theme.access(crate::db::Access::ReadOnly),
                    ),
                ])
            })
            .collect(),
        Some(Err(why)) => vec![Line::from(Span::styled(
            display(why).into_owned(),
            app.theme.hint(),
        ))],
        // nothing has been asked for yet: the selection has not sat still
        // long enough to be worth a round trip
        None => {
            let conn = super::which_connection(app, &what.connection, &what.database);
            let said = if app.preview_fetching.as_ref() == Some(&what) {
                "reading columns…".to_owned()
            } else if app.dbs.contains_key(&conn) {
                "…".to_owned()
            } else {
                // nothing will be read: which connection would answer is
                // not open, and the bound one must not stand in for it
                super::not_open(&what.connection, &conn, &what.database)
            };
            vec![Line::from(Span::styled(said, app.theme.hint()))]
        }
    };
    f.render_widget(Paragraph::new(body).block(block), area);
}

/// The add-or-edit-a-profile form.
///
/// The password row says what it wants — a command, or a variable name —
/// rather than leaving someone to hunt for a password box that does not
/// exist. There is nowhere in `Draft` to put one, and the form saying so
/// plainly is the difference between a design decision and a missing
/// feature.
fn draw_form(f: &mut Frame, app: &App, screen: Rect) {
    let Some(form) = app.form.as_ref() else {
        return;
    };
    let fields = form.fields();
    let height = u16::try_from(fields.len()).unwrap_or(8) + 6;
    let area = centred(screen, screen.width.saturating_sub(10).min(76), height);
    f.render_widget(Clear, area);

    let title = match &form.editing {
        Some(name) => format!(" edit {} ", display(name)),
        None => " new profile ".to_string(),
    };
    let mut lines: Vec<Line> = fields
        .iter()
        .enumerate()
        .map(|(i, &field)| {
            let here = i == form.at();
            let value = form.value(field);
            let shown = if value.is_empty() && field.is_text() {
                Span::styled(
                    match field {
                        crate::ui::form::Field::Url => "postgres://host:5432/db",
                        crate::ui::form::Field::SecretValue => "gopass show -o db/name",
                        _ => "—",
                    },
                    app.theme.hint(),
                )
            } else {
                Span::raw(display(&value).into_owned())
            };
            Line::from(vec![
                Span::styled(
                    format!(" {:<14} ", field.label(&form.draft)),
                    app.theme.hint(),
                ),
                shown,
                // the cursor, on the row that is taking keys
                Span::styled(
                    if here && field.is_text() { "▏" } else { "" },
                    app.theme.hint(),
                ),
            ])
            .style(if here {
                app.theme.selection(true)
            } else {
                Style::default()
            })
        })
        .collect();

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        match &form.error {
            Some(why) => format!(" {}", display(why)),
            None if app.saving => " working…".into(),
            None => " adit stores a reference to the password, never the password".into(),
        },
        app.theme.hint(),
    )));

    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(app.theme.border(true))
                .title(title)
                .title_bottom(Span::styled(
                    " ⇥ next · ␣/←→ change · ⏎ test and save · ^S save · esc ",
                    app.theme.hint(),
                )),
        ),
        area,
    );
}

/// The leader menu, as a popup sitting on the status bar it belongs to.
///
/// Two rows since `␣f`: nine groups do not fit in one, and abbreviating
/// the labels further would defeat the only documentation adit has. A
/// popup rather than a taller status bar, so the panes do not jump every
/// time the leader is pressed.
///
/// `status` is the bar's own area, not the whole screen. Anchored to the
/// screen instead, it sat at column zero and punched a hole through the
/// connections tree, which read as a drawing bug rather than a menu.
fn draw_leader(f: &mut Frame, app: &App, status: Rect) {
    if !app.leader {
        return;
    }
    let [top, bottom] = crate::ui::leader::menu_rows();
    // the menu is a handful of words; `the_menu_fits_a_narrow_terminal`
    // pins it under 76 columns, so this cannot overflow a u16
    let width = u16::try_from(top.chars().count().max(bottom.chars().count())).unwrap_or(u16::MAX);
    let width = width.saturating_add(4).min(status.width);
    let height = 4.min(status.y);
    let area = Rect {
        x: status.x,
        y: status.y.saturating_sub(height),
        width,
        height,
    };
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(vec![Line::from(top), Line::from(bottom)]).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(app.theme.border(true))
                .title(" space "),
        ),
        area,
    );
}

fn draw_results(f: &mut Frame, app: &mut App, area: Rect) {
    // two borders and a header line; the rest is data
    let window = area.height.saturating_sub(3) as usize;
    app.visible_rows = window.max(1);
    if let Some(why) = &app.result_error {
        // where the rows would have been, and until the next run: the
        // status line is overwritten by the next thing that happens
        f.render_widget(
            Paragraph::new(display(why).into_owned())
                .style(app.theme.alert())
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(app.theme.border(app.focus == Focus::Results))
                        .title(" results · query failed · y copies "),
                ),
            area,
        );
        return;
    }
    // clamp, in case the terminal shrank under the cursor
    if app.row >= app.row_offset + app.visible_rows {
        app.row_offset = app.row + 1 - app.visible_rows;
    }
    let first = app.row_offset.min(app.result.rows.len());
    let last = (first + app.visible_rows).min(app.result.rows.len());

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
    // only the window: building every retained row cost 95 ms a frame at
    // ten thousand of them, which is what made typing feel slow
    let rows: Vec<Row> = app.result.rows[first..last]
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
        format!(
            " results · rows {}-{}/{} · cols {}-{}/{} ",
            first + 1,
            last,
            app.result.rows.len(),
            lo + 1,
            hi,
            app.widths.len()
        )
    } else {
        // never let one connection's grid pass for another's
        format!(" results · from {} ", app.result_from)
    };
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .row_highlight_style(app.theme.selection(app.focus == Focus::Results))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(app.theme.border(app.focus == Focus::Results))
                    .title(title),
            ),
        area,
        // a fresh state over the slice: the real cursor lives on App
        &mut TableState::default().with_selected(app.row.checked_sub(first)),
    );
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    // while the leader is pending the bar is the menu, which is the point:
    // press, read the bar, press the letter
    // the menu itself is a popup now, since it needs two rows and this bar
    // is only the right-hand column — it drew a truncated copy of both
    // rows under the popup until 2026-10-05
    if app.leader {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" space ", app.theme.production_badge()),
                Span::styled(" waiting for a key", app.theme.hint()),
            ]))
            .block(Block::default().borders(Borders::ALL)),
            area,
        );
        return;
    }

    let hints = match app.focus {
        _ if app.editing_browse() => "Tab move  ←/→ choose  ⏎ apply  esc cancel",
        Focus::Editor | Focus::Results if matches!(app.content, super::Content::ExpiredBrowse) => {
            "␣h tree  ␣x close tab  ␣t new SQL tab"
        }
        Focus::Editor | Focus::Results if app.content.is_browse() => {
            "f filter/order  [/] page  r refresh  esc cancel  y/Y copy  e/w CSV"
        }
        Focus::Catalog => match app.workspace.filter.as_ref() {
            // while it is taking keys, `j`, `q` and `␣` are all characters
            // in the query, so advertising them would be a lie
            Some(f) if f.typing => "↑/↓ move  ⏎ open  esc clear  type to narrow",
            Some(_) => "j/k move  ⏎/o open  / narrow again  esc clear  ␣ menu  q quit",
            None if app.workspace.show_hidden => {
                "- unhide  H stop showing hidden  j/k move  ⏎/o open  ␣ menu  q quit"
            }
            None => {
                "j/k move  ⏎/o open  b browse  x close  s structure  / filter  m ★  - hide  H hidden  y copy  ␣ menu  q quit"
            }
        },
        Focus::Editor => match app.editor_mode() {
            Some(EditorMode::Insert) => {
                "alt+⏎ run statement  ^E run buffer  ⇥/⏎ complete  esc normal"
            }
            Some(EditorMode::Visual) => "alt+⏎ run selection  ^E run buffer  esc normal",
            _ => "alt+⏎ run statement  ^E run buffer  i insert  hjkl move  ␣ menu",
        },
        Focus::Results => "j/k row  h/l col  y/Y copy  e csv  w write  ␣ menu  q quit",
    };
    let left = Span::styled(
        if app.busy { " ⟳ " } else { " • " },
        app.theme.activity(app.busy),
    );
    // the lock is worth a word: `ro` alone looks like a choice you could
    // change, and `␣r` refusing without explanation reads as a broken key
    let access = Span::styled(
        if app.read_only_lock {
            format!("{} locked ", app.access.label())
        } else {
            format!("{} ", app.access.label())
        },
        app.theme.access(app.access),
    );
    let mut spans = vec![left, Span::from(format!("{} ", app.active)).bold()];
    // the limit `-g` set, for as long as it holds — which is the whole run
    if !app.scope.is_empty() {
        spans.push(Span::styled(
            format!("{} only ", app.scope.join("+")),
            app.theme.production_badge(),
        ));
    }
    if app
        .profiles
        .iter()
        .any(|r| r.name == app.active && r.production)
    {
        spans.push(Span::styled("PROD ", app.theme.production_badge()));
    }
    spans.push(access);
    if let Some(session) = app.db().and_then(|db| db.session_status()) {
        spans.push(Span::styled(format!("{session} · "), app.theme.hint()));
    }
    spans.extend([
        Span::from(display(&app.status).into_owned()),
        Span::from("   "),
        Span::styled(hints, app.theme.hint()),
    ]);
    f.render_widget(
        Paragraph::new(Line::from(spans)).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

/// Mark an area to be re-sent every frame instead of diffed.
///
/// Ratatui writes a wide grapheme into one cell and marks the next as
/// `skip`, with the symbol left as a space. When the next frame puts narrow
/// content there, the diff compares that trailing cell — space, skip — with
/// a plain space and calls them equal, so it never emits anything for it.
/// Terminals that do not clear both halves themselves keep showing the right
/// half of the old glyph, and because the diff believes the cell is already
/// correct it never repairs it: the fragment survives every later frame,
/// even after the query that produced it is gone. Only a resize, which
/// forces a full repaint, clears it.
///
/// Reproduced in eight lines of plain ratatui, no adit involved:
/// `"🙂🧪🚀"` then `"1"` into two 12x1 buffers diffs to x = [0, 2, 4] — the
/// three trailing columns are never mentioned.
///
/// Cells that are themselves a wide glyph's trailing half are left alone:
/// forcing those would write a space over the right half of a live emoji.
fn always_redraw(f: &mut Frame, area: Rect) {
    force_area(f.buffer_mut(), area);
}

fn force_area(buf: &mut ratatui::buffer::Buffer, area: Rect) {
    for y in area.top()..area.bottom() {
        let mut trailing = false;
        for x in area.left()..area.right() {
            let Some(cell) = buf.cell_mut((x, y)) else {
                continue;
            };
            let wide = cell.symbol().width() > 1;
            if !trailing {
                cell.diff_option = ratatui::buffer::CellDiffOption::AlwaysUpdate;
            }
            trailing = wide;
        }
    }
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

#[cfg(test)]
mod redraw_tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::{Paragraph, Widget};

    fn buffer(text: &str, area: Rect) -> Buffer {
        let mut b = Buffer::empty(area);
        Paragraph::new(text).render(area, &mut b);
        b
    }

    /// Plain ratatui, for the record: replacing three emoji with `1` never
    /// mentions the trailing columns, so a terminal that does not clear both
    /// halves itself keeps showing the right half of each glyph for ever.
    #[test]
    fn the_diff_alone_leaves_the_trailing_columns_untouched() {
        let area = Rect::new(0, 0, 12, 1);
        let before = buffer("🙂🧪🚀", area);
        let after = buffer("1", area);
        let emitted: Vec<u16> = before.diff(&after).iter().map(|(x, _, _)| *x).collect();
        assert_eq!(emitted, vec![0, 2, 4], "ratatui's behaviour has changed");
    }

    /// With the area forced, every column is re-sent and nothing can survive.
    #[test]
    fn forcing_the_area_covers_every_column() {
        let area = Rect::new(0, 0, 12, 1);
        let before = buffer("🙂🧪🚀", area);
        let mut after = buffer("1", area);
        force_area(&mut after, area);
        let emitted: Vec<u16> = before.diff(&after).iter().map(|(x, _, _)| *x).collect();
        assert_eq!(emitted, (0..12).collect::<Vec<_>>());
    }

    /// The one cell that must not be forced: the right half of a live wide
    /// glyph. Writing a space there would cut the emoji in two.
    #[test]
    fn a_live_wide_glyph_keeps_its_trailing_cell() {
        let area = Rect::new(0, 0, 6, 1);
        let before = buffer("ab", area);
        let mut after = buffer("🙂b", area);
        force_area(&mut after, area);
        let emitted: Vec<u16> = before.diff(&after).iter().map(|(x, _, _)| *x).collect();
        assert!(!emitted.contains(&1), "wrote over the emoji's second half");
        assert!(emitted.contains(&0) && emitted.contains(&2));
    }
}

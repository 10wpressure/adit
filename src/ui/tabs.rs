//! Several query buffers per connection.
//!
//! ## Why not a tab per table
//!
//! The obvious shape — `⏎` on a table opens that table's workspace — is
//! exactly right for `SELECT * FROM users` and arbitrary the moment a
//! query joins three tables. Which tab owns a query over `users`,
//! `user_currencies` and `user_fees`? Any rule picked sends you looking
//! for a query where it is not.
//!
//! So the key is not derived from the tree. A tab is a numbered buffer
//! belonging to a connection, and the only thing that decides which one
//! you are in is which one you chose.
//!
//! ## Numbered, not named
//!
//! Naming needs somewhere to type a name, and adit's only text input is
//! the catalog filter. Numbers need no new surface, match what tmux and
//! Zellij already train your fingers to, and naming is a pure addition
//! on top rather than a rewrite.
//!
//! ## In memory
//!
//! Nothing here is written to disk, for the reason
//! `ui::history` gives: a query can hold an inlined credential, and the
//! config design exists to keep those out of files. One decision for
//! both, as the task asked.

use edtui::{EditorState, Lines};
use std::collections::BTreeMap;

/// How many a connection may have. Enough that nobody meets it;
/// bounded so a stuck key cannot allocate forever.
pub const MAX: usize = 9;

/// Which tab a query was run from, for its result to find its way back.
///
/// Not the tab's number. Numbers are reused — close tab 2 and the next new
/// tab is 2 again — so a result filed by number went into a tab that had
/// not asked for it. An id is never given out twice on one connection.
pub type TabId = u64;

pub(super) struct Sql {
    pub editor: EditorState,
    /// Generated SQL can be replaced until an edit changes its text.
    pub ours: Option<String>,
}

pub(super) enum Content {
    Sql(Box<Sql>),
    Browse(Box<super::browse::Browse>),
    /// The connection went away. Keep the tab ID, discard the target and filters.
    ExpiredBrowse,
}

impl Content {
    pub fn sql(text: &str) -> Self {
        Self::Sql(Box::new(Sql {
            editor: EditorState::new(Lines::from(text)),
            ours: None,
        }))
    }

    pub fn as_sql(&self) -> Option<&Sql> {
        match self {
            Self::Sql(sql) => Some(sql),
            _ => None,
        }
    }

    pub fn as_sql_mut(&mut self) -> Option<&mut Sql> {
        match self {
            Self::Sql(sql) => Some(sql),
            _ => None,
        }
    }

    pub fn is_browse(&self) -> bool {
        !matches!(self, Self::Sql(_))
    }

    pub fn text(&self) -> String {
        self.as_sql()
            .map_or_else(String::new, |sql| super::text_of(&sql.editor))
    }

    pub fn expire_browse(&mut self) -> bool {
        if !matches!(self, Self::Browse(_)) {
            return false;
        }
        *self = Self::ExpiredBrowse;
        true
    }
}

/// Content and its grid move together on tab and connection switches.
/// Result delivery replaces only the grid.
pub struct Parked {
    pub(super) content: Content,
    pub grid: Grid,
}

/// The result pane's whole state.
///
/// Clearing a grid resets the selection and cell metadata without
/// changing the tab's content or its identity.
///
/// **Memory.** Each grid is bounded by `db::TOTAL_BYTES_CAP`, so one
/// connection's nine tabs hold at most 144 MiB. That is per connection,
/// not in all: tabs are kept for every connection, a second Postgres
/// database being one of its own, so the ceiling is that times the
/// connections visited in a session. Deliberate: the caps exist so a wide
/// table cannot take the process out, and one connection still cannot.
/// Reaching it takes nine separately enormous queries; the tab costing
/// you memory is one `␣x` away, and `x` on the tree frees the parked grids
/// of every connection it closes. `the_worst_case_is_bounded_and_known`
/// pins the arithmetic so the number in this comment cannot drift.
#[derive(Default)]
pub struct Grid {
    pub result: crate::db::QueryResult,
    pub widths: Vec<u16>,
    pub col_offset: usize,
    pub row: usize,
    pub row_offset: usize,
    /// which connection produced it, so one is never passed off as
    /// another's
    pub from: String,
    /// why the last query failed, drawn in place of a grid. In the grid
    /// rather than beside it so it travels with its tab and is replaced by
    /// the next result, like the rows it stands in for.
    pub error: Option<String>,
}

/// One connection's tabs. Its selected tab lives in `App` while active.
pub struct Tabs {
    parked: BTreeMap<usize, Parked>,
    current: usize,
    /// every tab that exists, including the live one
    open: Vec<usize>,
    /// each open tab's id, by its number
    ids: BTreeMap<usize, TabId>,
    /// the id the next new tab gets
    next_id: TabId,
}

/// A tab nobody has visited: no text, no grid.
fn blank() -> Parked {
    Parked {
        content: Content::sql(""),
        grid: Grid::default(),
    }
}

impl Default for Tabs {
    fn default() -> Self {
        Self {
            parked: BTreeMap::new(),
            current: 1,
            open: vec![1],
            ids: BTreeMap::from([(1, 1)]),
            next_id: 2,
        }
    }
}

// `result_large_err`: the `Err` here *is* the buffer being handed back, and
// the `Ok` is the same type and size, so the lint's premise — a cheap happy
// path paying for a fat error — does not hold. Boxing it would add an
// allocation to hide a shape that is deliberate.
#[allow(clippy::result_large_err)]
impl Tabs {
    pub fn current(&self) -> usize {
        self.current
    }

    /// Tab numbers in order: the set `switch_to` accepts.
    pub fn open(&self) -> &[usize] {
        &self.open
    }

    pub fn count(&self) -> usize {
        self.open.len()
    }

    /// The live tab's id, for a query run from it.
    pub fn current_id(&self) -> TabId {
        self.ids.get(&self.current).copied().unwrap_or_default()
    }

    /// The number a tab is shown as, while it is open.
    fn number_of(&self, id: TabId) -> Option<usize> {
        self.ids.iter().find(|(_, i)| **i == id).map(|(n, _)| *n)
    }

    /// Every tab but the live one, which is in `App.content`.
    pub fn parked(&self) -> impl Iterator<Item = &Parked> {
        self.parked.values()
    }

    /// Park the live buffer at the current tab, for a switch *away*
    /// from this connection.
    pub fn park(&mut self, live: Parked) {
        self.parked.insert(self.current, live);
    }

    /// Put a grid into a tab that is not the current one.
    ///
    /// A late result belongs to the tab that started the query.
    /// `Ok` is the number it was filed under, to say so. `Err` hands the
    /// grid back — the tab was closed while its query ran, or it is the
    /// one you are looking at. Same shape as the rest of this module, for
    /// the same reason: a refusal that swallows what it was given is the
    /// caller's to decide, not this one's.
    pub fn put_grid(&mut self, tab: TabId, grid: Grid) -> Result<usize, Grid> {
        match self.number_of(tab) {
            Some(n) if n != self.current => {
                self.parked.entry(n).or_insert_with(blank).grid = grid;
                Ok(n)
            }
            _ => Err(grid),
        }
    }

    /// Put a grid into a tab of a connection that is not on screen, where
    /// every tab is parked — its current one too, which `put_grid` refuses
    /// because on screen that one is live in `App`. `Err` hands it back
    /// when the tab was closed.
    pub fn put_grid_parked(&mut self, tab: TabId, grid: Grid) -> Result<usize, Grid> {
        let Some(n) = self.number_of(tab) else {
            return Err(grid);
        };
        self.parked.entry(n).or_insert_with(blank).grid = grid;
        Ok(n)
    }

    pub(super) fn parked_content_mut(&mut self, tab: TabId) -> Option<&mut Content> {
        let number = self.number_of(tab)?;
        Some(&mut self.parked.get_mut(&number)?.content)
    }

    pub(super) fn expire_browse(&mut self) {
        for tab in self.parked.values_mut() {
            if tab.content.expire_browse() {
                tab.grid = Grid::default();
            }
        }
    }

    /// Drop every parked grid, keeping the text: for a connection whose
    /// rows came from a server it no longer points at.
    pub fn clear_grids(&mut self) {
        for parked in self.parked.values_mut() {
            parked.grid = Grid::default();
        }
    }

    /// Take back this connection's current tab, if it has ever had one.
    ///
    /// `None` for a connection never visited, which the caller answers
    /// by carrying the text over — running the same query against
    /// another server is a thing people do deliberately.
    pub fn take_current(&mut self) -> Option<Parked> {
        self.parked.remove(&self.current)
    }

    /// Park the live buffer and take back the one for `to`.
    ///
    /// `Ok` is what should become live. A tab never visited starts empty
    /// rather than inheriting — unlike a *connection*, where carrying the
    /// text over means running the same query against another server,
    /// which is a thing people do deliberately. Asking for a new tab
    /// means asking for a blank one.
    ///
    /// `Err` hands `live` straight back, untouched. Every refusal here is
    /// something a user can do by accident — `␣5` with two tabs open, `␣w`
    /// on the last one — and the first version of this returned a bare
    /// `None`, which dropped the buffer the caller had moved out. The
    /// `Result` is there so that cannot be written again.
    pub fn switch_to(&mut self, to: usize, live: Parked) -> Result<Parked, Parked> {
        if to == self.current || !self.open.contains(&to) {
            return Err(live);
        }
        self.parked.insert(self.current, live);
        self.current = to;
        Ok(self.parked.remove(&to).unwrap_or_else(blank))
    }

    /// Open the lowest free number and move to it.
    ///
    /// Lowest rather than next, so closing tab 2 of three and opening
    /// another gives you 2 again instead of 4 — the numbers stay the
    /// ones on screen.
    pub fn open_new(&mut self, live: Parked) -> Result<Parked, Parked> {
        let Some(next) = (1..=MAX).find(|n| !self.open.contains(n)) else {
            return Err(live);
        };
        self.open.push(next);
        self.open.sort_unstable();
        // a fresh id even for a reused number: a result still on its way
        // to the tab that had it must not find this one
        self.ids.insert(next, self.next_id);
        self.next_id += 1;
        self.parked.insert(self.current, live);
        self.current = next;
        Ok(blank())
    }

    /// Close the live tab and move to its neighbour.
    ///
    /// `Err` when it is the last one: a connection with no buffer has
    /// nowhere to type, and closing the only tab would be a way to get
    /// there by accident. As with `switch_to`, the refusal hands `live`
    /// back rather than dropping it.
    pub fn close_current(&mut self, live: Parked) -> Result<Parked, Parked> {
        let at = self.open.iter().position(|n| *n == self.current);
        let (Some(at), true) = (at, self.open.len() > 1) else {
            return Err(live);
        };
        self.open.remove(at);
        self.parked.remove(&self.current);
        self.ids.remove(&self.current);
        // the one to its left, or the first if it was leftmost
        let next = self.open[at.saturating_sub(1)];
        self.current = next;
        Ok(self.parked.remove(&next).unwrap_or_else(blank))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(text: &str) -> Parked {
        Parked {
            content: Content::sql(text),
            grid: Grid::default(),
        }
    }

    /// A parked buffer carrying a result, for the tests that check the
    /// grid travels with it.
    fn with_rows(text: &str, rows: usize) -> Parked {
        Parked {
            grid: Grid {
                result: crate::db::QueryResult {
                    columns: vec![("c".into(), "String".into())],
                    rows: vec![vec!["x".into()]; rows],
                    ..Default::default()
                },
                ..Grid::default()
            },
            ..buffer(text)
        }
    }

    /// `Result::expect` wants the other side to be `Debug`, and
    /// `EditorState` is not. `.ok()`/`.err()` first, then `Option::expect`,
    /// which wants nothing.
    fn text(p: &Parked) -> String {
        p.content.text()
    }

    #[test]
    fn a_new_connection_has_one_tab() {
        let t = Tabs::default();
        assert_eq!(t.current(), 1);
        assert_eq!(t.open(), [1]);
    }

    /// The point of the feature: two queries on one server, both kept.
    #[test]
    fn switching_tabs_keeps_both_buffers() {
        let mut t = Tabs::default();
        let fresh = t.open_new(buffer("first")).ok().expect("a second tab");
        assert_eq!(text(&fresh), "", "a new tab starts blank");
        assert_eq!(t.current(), 2);

        let back = t.switch_to(1, buffer("second")).ok().expect("back to 1");
        assert_eq!(text(&back), "first", "tab 1's text was lost");

        let forward = t.switch_to(2, buffer("first again")).ok().expect("to 2");
        assert_eq!(text(&forward), "second", "tab 2's text was lost");
    }

    /// Unlike a connection switch, which carries the text over so the
    /// same query can be run against another server.
    #[test]
    fn a_new_tab_does_not_inherit_what_was_on_screen() {
        let mut t = Tabs::default();
        let fresh = t.open_new(buffer("do not copy me")).ok().expect("a tab");
        assert_eq!(text(&fresh), "");
    }

    #[test]
    fn switching_to_a_tab_that_is_not_open_does_nothing() {
        let mut t = Tabs::default();
        let back = t.switch_to(7, buffer("keep me"));
        assert_eq!(text(&back.err().expect("it should refuse")), "keep me");
        assert_eq!(t.current(), 1, "the current tab moved anyway");
    }

    #[test]
    fn switching_to_the_current_tab_does_nothing() {
        let mut t = Tabs::default();
        assert!(t.switch_to(1, buffer("x")).is_err());
    }

    /// Closing the only tab would leave the connection with nowhere to
    /// type, which is a state to be unreachable rather than recovered
    /// from.
    #[test]
    fn the_last_tab_cannot_be_closed() {
        let mut t = Tabs::default();
        let back = t.close_current(buffer("keep me"));
        assert_eq!(
            text(&back.err().expect("it should refuse")),
            "keep me",
            "the refusal dropped the buffer"
        );
        assert_eq!(t.open(), [1]);
    }

    #[test]
    fn closing_moves_to_the_neighbour_on_the_left() {
        let mut t = Tabs::default();
        let _ = t.open_new(buffer("one"));
        let _ = t.open_new(buffer("two")); // now on 3, with 1 and 2 parked
        assert_eq!(t.open(), [1, 2, 3]);

        let landed = t.close_current(buffer("three")).ok().expect("a neighbour");
        assert_eq!(t.current(), 2);
        assert_eq!(text(&landed), "two", "tab 2's buffer should come back");
        assert_eq!(t.open(), [1, 2]);
    }

    #[test]
    fn closing_the_leftmost_moves_right() {
        let mut t = Tabs::default();
        let _ = t.open_new(buffer("one"));
        let _ = t.switch_to(1, buffer("two"));
        assert_eq!(t.current(), 1);

        t.close_current(buffer("x")).ok().expect("a neighbour");
        assert_eq!(t.current(), 2);
        assert_eq!(t.open(), [2]);
    }

    /// Numbers stay the ones on screen: close 2 of three and the next
    /// new tab is 2 again, not 4.
    #[test]
    fn a_new_tab_takes_the_lowest_free_number() {
        let mut t = Tabs::default();
        let _ = t.open_new(buffer("a"));
        let _ = t.open_new(buffer("b")); // 1, 2, 3 — on 3
        let _ = t.switch_to(2, buffer("c"));
        let _ = t.close_current(buffer("x")); // 2 is gone, on 1
        assert_eq!(t.open(), [1, 3]);

        let _ = t.open_new(buffer("d"));
        assert_eq!(t.current(), 2, "it should reuse the gap");
        assert_eq!(t.open(), [1, 2, 3]);
    }

    /// The grid travels with the buffer, which is the whole point.
    #[test]
    fn a_parked_tab_keeps_its_rows() {
        let mut t = Tabs::default();
        let fresh = t.open_new(with_rows("one", 3)).ok().expect("a second tab");
        assert_eq!(fresh.grid.result.rows.len(), 0, "a new tab starts empty");

        let back = t.switch_to(1, with_rows("two", 9)).ok().expect("back to 1");
        assert_eq!(back.grid.result.rows.len(), 3, "tab 1's rows were lost");

        let forward = t.switch_to(2, with_rows("one", 3)).ok().expect("to 2");
        assert_eq!(forward.grid.result.rows.len(), 9, "tab 2's rows were lost");
    }

    /// A result that outlives the tab switch that started it belongs to
    /// the tab that asked, and is there when you come back.
    #[test]
    fn a_grid_can_be_put_into_a_tab_you_are_not_on() {
        let mut t = Tabs::default();
        let first = t.current_id();
        let _ = t.open_new(buffer("one"));
        // on tab 2; the result is tab 1's
        let grid = with_rows("", 5).grid;
        assert_eq!(t.put_grid(first, grid).ok(), Some(1));

        let back = t.switch_to(1, buffer("two")).ok().expect("back to 1");
        assert_eq!(back.grid.result.rows.len(), 5);
    }

    /// The refusals hand the grid back rather than swallowing rows
    /// somebody waited for.
    #[test]
    fn a_grid_for_a_missing_or_current_tab_comes_back() {
        let mut t = Tabs::default();
        let _ = t.open_new(buffer("one"));

        let returned = t.put_grid(7, with_rows("", 2).grid);
        assert_eq!(
            returned.err().map(|g| g.result.rows.len()),
            Some(2),
            "a grid for a tab that is not open was swallowed"
        );
        let returned = t.put_grid(t.current_id(), with_rows("", 4).grid);
        assert_eq!(
            returned.err().map(|g| g.result.rows.len()),
            Some(4),
            "a grid for the current tab was swallowed"
        );
    }

    /// Close tab 2 and open another: it is shown as 2 again, but it is not
    /// the tab the old query was run from, and that query's result must
    /// not be filed into it.
    #[test]
    fn a_reused_number_is_a_new_tab() {
        let mut t = Tabs::default();
        let _ = t.open_new(buffer("one"));
        let old = t.current_id();
        let _ = t.close_current(buffer("two"));
        let _ = t.open_new(buffer("one"));
        assert_eq!(t.current(), 2, "the number is reused");
        assert_ne!(t.current_id(), old, "and so was the id");

        let _ = t.switch_to(1, buffer("new two"));
        let back = t.put_grid(old, with_rows("", 3).grid);
        assert_eq!(
            back.err().map(|g| g.result.rows.len()),
            Some(3),
            "a closed tab's result went into the tab that took its number"
        );
    }

    /// Nine tabs each holding a capped result is nine times the budget,
    /// per connection. That is deliberate and bounded — the caps exist so
    /// a wide table cannot take the process out, and it still cannot — but
    /// the number is written down in `Grid`'s doc comment, so it is pinned
    /// here.
    #[test]
    fn the_worst_case_is_bounded_and_known() {
        let worst = crate::db::TOTAL_BYTES_CAP * MAX;
        assert_eq!(
            worst,
            144 * 1024 * 1024,
            "the bound moved: say so in `Grid`"
        );
    }

    /// Bounded, so a stuck key cannot allocate for ever.
    #[test]
    fn there_is_a_ceiling() {
        let mut t = Tabs::default();
        for _ in 1..MAX {
            assert!(t.open_new(buffer("x")).is_ok());
        }
        assert_eq!(t.count(), MAX);
        let back = t.open_new(buffer("keep me"));
        assert_eq!(
            text(&back.err().expect("it went past the ceiling")),
            "keep me",
            "the refusal dropped the buffer"
        );
    }
}

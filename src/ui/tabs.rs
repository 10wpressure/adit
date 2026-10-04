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

/// A parked buffer: the text, and whether it is still adit's to replace.
type Parked = (EditorState, bool);

/// One connection's buffers. The current one is live in `App.editor`
/// rather than here, so there is one place a buffer can be being edited.
pub struct Tabs {
    parked: BTreeMap<usize, Parked>,
    current: usize,
    /// every tab that exists, including the live one
    open: Vec<usize>,
}

impl Default for Tabs {
    fn default() -> Self {
        Self {
            parked: BTreeMap::new(),
            current: 1,
            open: vec![1],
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

    /// Park the live buffer at the current tab, for a switch *away*
    /// from this connection.
    pub fn park(&mut self, live: Parked) {
        self.parked.insert(self.current, live);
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
        Ok(self
            .parked
            .remove(&to)
            .unwrap_or_else(|| (EditorState::new(Lines::from("")), true)))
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
        self.parked.insert(self.current, live);
        self.current = next;
        Ok((EditorState::new(Lines::from("")), true))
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
        // the one to its left, or the first if it was leftmost
        let next = self.open[at.saturating_sub(1)];
        self.current = next;
        Ok(self
            .parked
            .remove(&next)
            .unwrap_or_else(|| (EditorState::new(Lines::from("")), true)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(text: &str) -> Parked {
        (EditorState::new(Lines::from(text)), false)
    }

    /// `Result::expect` wants the other side to be `Debug`, and
    /// `EditorState` is not. `.ok()`/`.err()` first, then `Option::expect`,
    /// which wants nothing.
    fn text(p: &Parked) -> String {
        p.0.lines.flatten(&Some('\n')).into_iter().collect()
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

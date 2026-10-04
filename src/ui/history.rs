//! A ring of queries you have had, steppable both ways.
//!
//! ## Not the same thing as undo, and never the same key
//!
//! edtui's `u` and `^r` undo **edits inside one buffer**. This is a
//! level above: stepping between **whole buffers**, the query you had
//! before the last one replaced it.
//!
//! Sharing a key between the two would be the worst available outcome —
//! `u` removing a character sometimes and replacing the whole screen
//! other times, depending on state nobody can see. So history lives
//! under the leader on `␣[` and `␣]`, and `u` is never rebound.
//!
//! ## Stepping back is always reversible
//!
//! The draft you were writing is set aside the moment you step away
//! from it, and stepping forward past the newest entry gives it back.
//! That is the part the stash-and-restore approach got wrong: one slot,
//! silently overwritten, so going back cost you the thing you had.
//!
//! ## Memory only, deliberately
//!
//! Nothing here is written to disk. A query can hold an inlined
//! credential, and a tool whose entire config design exists to keep
//! credentials out of files should not casually start writing the SQL
//! down. Persisting is a separate decision with a security shape to it.

use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub sql: String,
    /// which connection it was written against, so a query recalled
    /// onto another engine can at least say so
    pub connection: String,
}

pub struct History {
    /// oldest first
    entries: VecDeque<Entry>,
    /// how far back the cursor has stepped; `None` means it is on the
    /// live draft rather than in the ring
    at: Option<usize>,
    /// what was on screen when stepping began
    draft: Option<Entry>,
    /// the text the last step installed, so `end_walk` can tell an
    /// untouched entry from one the user has since edited
    shown: Option<String>,
    cap: usize,
}

impl Default for History {
    fn default() -> Self {
        Self::with_limit(100)
    }
}

impl History {
    pub fn with_limit(cap: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            at: None,
            draft: None,
            shown: None,
            cap: cap.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Record a query. Blank text and a repeat of the newest entry are
    /// both ignored — running the same thing twice is one entry, or
    /// stepping back through a session becomes an exercise in pressing
    /// the key until something changes.
    pub fn remember(&mut self, sql: &str, connection: &str) {
        if sql.trim().is_empty() {
            return;
        }
        if self.entries.back().is_some_and(|e| e.sql == sql) {
            return;
        }
        self.entries.push_back(Entry {
            sql: sql.to_owned(),
            connection: connection.to_owned(),
        });
        while self.entries.len() > self.cap {
            self.entries.pop_front();
        }
        // a new query ends whatever walk was in progress: the draft that
        // was set aside has been superseded by this
        self.at = None;
        self.draft = None;
        self.shown = None;
    }

    /// Step one older. `current` is what is on screen, kept so the walk
    /// can be undone.
    pub fn back(&mut self, current: &str, connection: &str) -> Option<&Entry> {
        if self.entries.is_empty() {
            return None;
        }
        let next = match self.at {
            // first step away from the draft
            None => {
                self.draft = Some(Entry {
                    sql: current.to_owned(),
                    connection: connection.to_owned(),
                });
                self.entries.len() - 1
            }
            Some(0) => return None, // already at the oldest
            Some(i) => i - 1,
        };
        self.at = Some(next);
        let entry = self.entries.get(next);
        self.shown = entry.map(|e| e.sql.clone());
        entry
    }

    /// Step one newer, and past the newest back to the draft.
    pub fn forward(&mut self) -> Option<Entry> {
        let i = self.at?;
        if i + 1 < self.entries.len() {
            self.at = Some(i + 1);
            let entry = self.entries.get(i + 1).cloned();
            self.shown = entry.as_ref().map(|e| e.sql.clone());
            return entry;
        }
        // off the end of the ring: the draft is what comes next
        self.at = None;
        self.shown = None;
        self.draft.take()
    }

    /// End any walk in progress, for a buffer about to be parked.
    ///
    /// A walk belongs to the buffer it started in, but there is one ring
    /// and one cursor for the whole app. Left open across a tab or
    /// connection switch, the next `␣]` that steps off the end of the ring
    /// would install *that* buffer's draft into whichever buffer is live by
    /// then — text landing where the user did not write it.
    ///
    /// Returns the text to park instead of what is on screen, when those
    /// differ. The draft is the thing the user wrote and then walked away
    /// from, and nothing else holds it, so parking the entry they walked
    /// *to* over it would lose it. If they have since edited that entry,
    /// the edit is the text they want and the draft is superseded — the
    /// same call `remember` makes when a new query ends a walk.
    pub fn end_walk(&mut self, live: &str) -> Option<String> {
        let untouched = self.shown.as_deref() == Some(live);
        let draft = self.draft.take();
        self.at = None;
        self.shown = None;
        draft.filter(|_| untouched).map(|d| d.sql)
    }

    /// Where the cursor is, for the status line. `None` while on the
    /// draft.
    pub fn position(&self) -> Option<(usize, usize)> {
        self.at
            .map(|i| (self.entries.len() - i, self.entries.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(h: &mut History, queries: &[&str]) {
        for q in queries {
            h.remember(q, "ch-dev");
        }
    }

    #[test]
    fn stepping_back_walks_from_newest_to_oldest() {
        let mut h = History::default();
        ran(&mut h, &["one", "two", "three"]);

        assert_eq!(
            h.back("draft", "ch-dev").map(|e| e.sql.as_str()),
            Some("three")
        );
        assert_eq!(
            h.back("draft", "ch-dev").map(|e| e.sql.as_str()),
            Some("two")
        );
        assert_eq!(
            h.back("draft", "ch-dev").map(|e| e.sql.as_str()),
            Some("one")
        );
        assert_eq!(h.back("draft", "ch-dev"), None, "the oldest is the end");
    }

    /// The property the whole design turns on: a step back can always
    /// be undone, including back to something never run.
    #[test]
    fn stepping_forward_returns_the_unrun_draft() {
        let mut h = History::default();
        ran(&mut h, &["one", "two"]);

        h.back("half-written", "ch-dev");
        h.back("half-written", "ch-dev");
        assert_eq!(h.forward().map(|e| e.sql), Some("two".into()));
        assert_eq!(
            h.forward().map(|e| e.sql),
            Some("half-written".into()),
            "the draft was lost"
        );
        assert_eq!(h.forward(), None, "there is nothing past the draft");
    }

    #[test]
    fn running_something_new_ends_the_walk() {
        let mut h = History::default();
        ran(&mut h, &["one", "two"]);
        h.back("draft", "ch-dev");
        assert!(h.position().is_some());

        h.remember("three", "ch-dev");
        assert_eq!(h.position(), None, "the walk should have ended");
        // and the next step back starts from the new newest
        assert_eq!(h.back("x", "ch-dev").map(|e| e.sql.as_str()), Some("three"));
    }

    /// Running the same query twice is one entry. Otherwise stepping
    /// back through a session is pressing the key until the screen
    /// changes.
    #[test]
    fn a_repeat_of_the_newest_is_not_a_new_entry() {
        let mut h = History::default();
        ran(&mut h, &["same", "same", "same"]);
        assert_eq!(h.len(), 1);

        // but the same query again later, after something else, is
        ran(&mut h, &["other", "same"]);
        assert_eq!(h.len(), 3);
    }

    #[test]
    fn blank_text_is_not_remembered() {
        let mut h = History::default();
        ran(&mut h, &["", "   ", "\n\t "]);
        assert!(h.is_empty());
    }

    #[test]
    fn the_ring_is_bounded_and_drops_the_oldest() {
        let mut h = History::with_limit(3);
        ran(&mut h, &["a", "b", "c", "d"]);
        assert_eq!(h.len(), 3);

        let seen: Vec<String> =
            std::iter::from_fn(|| h.back("x", "ch-dev").map(|e| e.sql.clone())).collect();
        assert_eq!(seen, ["d", "c", "b"], "`a` should have been dropped");
    }

    /// A limit of zero would mean a ring that drops what it is given,
    /// which looks exactly like the feature not working.
    #[test]
    fn a_limit_of_zero_still_keeps_one() {
        let mut h = History::with_limit(0);
        ran(&mut h, &["only"]);
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn an_entry_remembers_which_connection_wrote_it() {
        let mut h = History::default();
        h.remember("SELECT 1", "pg-dev");
        assert_eq!(
            h.back("x", "ch-dev").map(|e| e.connection.as_str()),
            Some("pg-dev")
        );
    }

    #[test]
    fn an_empty_history_steps_nowhere_and_keeps_the_draft() {
        let mut h = History::default();
        assert_eq!(h.back("draft", "ch-dev"), None);
        assert_eq!(h.forward(), None);
        assert_eq!(h.position(), None);
    }

    #[test]
    fn the_position_counts_from_the_newest() {
        let mut h = History::default();
        ran(&mut h, &["one", "two", "three"]);
        h.back("x", "ch-dev");
        assert_eq!(h.position(), Some((1, 3)), "the newest is 1 of 3");
        h.back("x", "ch-dev");
        assert_eq!(h.position(), Some((2, 3)));
    }
}

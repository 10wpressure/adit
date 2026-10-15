//! A modal picker over everything, rather than a filter over what is shown.
//!
//! ## Why this is not `/`
//!
//! `ui::filter` narrows the tree you are standing in. This jumps you to a
//! thing you named, from anywhere, including into databases you have never
//! expanded. Both are worth having and neither replaces the other — the
//! same reason an editor has both a search and a file picker.
//!
//! ## Why it needs an index
//!
//! The tree is fetched a level at a time, so a picker built over it would
//! rank only what you had already found. That is useless exactly when it is
//! most wanted: a server with twenty-five databases none of which you have
//! opened. So the picker asks each open connection for every table it can
//! see, once, and ranks that — see `Db::all_tables`.
//!
//! ## Sources
//!
//! The overlay takes a list of candidates and a label rather than knowing
//! about tables, so query history, columns and profiles are later call
//! sites rather than later widgets. Tables is the only source today, and
//! the seam exists so the second one is not a rewrite.

use crate::ui::filter::{Filter, Hit};

/// What opening a hit does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Table {
        connection: String,
        database: String,
        qualifier: String,
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// what is matched against and drawn
    pub label: String,
    pub target: Target,
}

impl Candidate {
    /// `pg-dev  public.orders`, or `pg-dev  billing.public.orders` when the
    /// database is not the qualifier — which is Postgres, where a hit can
    /// be in a database this connection is not bound to.
    ///
    /// The connection is part of the *matched* text, not just the drawn
    /// text, so `pg ord` narrows to one engine's orders tables. nucleo
    /// reads the space as "and".
    pub fn table(connection: &str, database: &str, qualifier: &str, name: &str) -> Self {
        let label = if database == qualifier {
            format!("{connection}  {qualifier}.{name}")
        } else {
            format!("{connection}  {database}.{qualifier}.{name}")
        };
        Self {
            label,
            target: Target::Table {
                connection: connection.to_owned(),
                database: database.to_owned(),
                qualifier: qualifier.to_owned(),
                name: name.to_owned(),
            },
        }
    }

    /// `prod/pg-orders  public.orders`: the group is matched like the
    /// connection is, so typing `prod` narrows to everything in it.
    #[must_use]
    pub fn in_group(mut self, group: Option<&str>) -> Self {
        if let Some(g) = group {
            self.label = format!("{g}/{}", self.label);
        }
        self
    }

    /// The same tags the tree draws, at the end of the label — so `view`
    /// narrows to views, and a hit says what it is, and whether you can
    /// read it, before you open it.
    #[must_use]
    pub fn with_tags(mut self, r: &crate::db::Relation) -> Self {
        for tag in r.tags() {
            self.label = format!("{}  {tag}", self.label);
        }
        self
    }
}

pub struct Picker {
    filter: Filter,
    candidates: Vec<Candidate>,
    /// indices into `candidates`, best first
    hits: Vec<Hit>,
    at: usize,
    /// connections whose index has not arrived yet, so the overlay can say
    /// "still looking" rather than "nothing found"
    pending: usize,
}

impl Picker {
    pub fn new(candidates: Vec<Candidate>, pending: usize) -> Self {
        let mut p = Self {
            filter: Filter::default(),
            candidates,
            hits: Vec::new(),
            at: 0,
            pending,
        };
        p.rank();
        p
    }

    pub fn query(&self) -> &str {
        &self.filter.query
    }

    pub fn hits(&self) -> &[Hit] {
        &self.hits
    }

    pub fn at(&self) -> usize {
        self.at
    }

    pub fn pending(&self) -> usize {
        self.pending
    }

    pub fn total(&self) -> usize {
        self.candidates.len()
    }

    pub fn candidate(&self, hit: &Hit) -> &Candidate {
        &self.candidates[hit.index]
    }

    pub fn selected(&self) -> Option<&Candidate> {
        self.hits.get(self.at).map(|h| self.candidate(h))
    }

    pub fn push(&mut self, c: char) {
        self.filter.push(c);
        self.rank();
    }

    /// A paste: all of it, ranked once rather than once a character.
    pub fn push_str(&mut self, s: &str) {
        self.filter.push_str(s);
        self.rank();
    }

    pub fn pop(&mut self) {
        self.filter.pop();
        self.rank();
    }

    /// More candidates arrived. The query stays, because the user has been
    /// typing while the indexes were in flight and retyping it would be
    /// the feature punishing them for being quick.
    pub fn extend(&mut self, more: Vec<Candidate>, still_pending: usize) {
        self.candidates.extend(more);
        self.pending = still_pending;
        self.rank();
    }

    pub fn down(&mut self) {
        if !self.hits.is_empty() {
            self.at = (self.at + 1) % self.hits.len();
        }
    }

    pub fn up(&mut self) {
        if !self.hits.is_empty() {
            self.at = (self.at + self.hits.len() - 1) % self.hits.len();
        }
    }

    /// Re-score. An empty query lists everything in its original order
    /// rather than nothing, so opening the picker shows what there is.
    fn rank(&mut self) {
        self.hits = if self.filter.is_empty() {
            (0..self.candidates.len())
                .map(|index| Hit {
                    index,
                    score: 0,
                    matched: Vec::new(),
                })
                .collect()
        } else {
            self.filter
                .apply(self.candidates.iter().map(|c| c.label.as_str()))
        };
        // the selection is an index into a list that just changed under it
        self.at = self.at.min(self.hits.len().saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tree's tag, in the matched label, so `view` narrows to views.
    #[test]
    fn a_view_says_so_and_a_table_does_not() {
        let view = Candidate::table("pg-dev", "adit_dev", "public", "recent_orders").with_tags(
            &crate::db::Relation {
                name: "recent_orders".into(),
                kind: crate::db::Kind::View,
                readable: false,
            },
        );
        assert_eq!(
            view.label,
            "pg-dev  adit_dev.public.recent_orders  view  no access"
        );
        let table = Candidate::table("pg-dev", "adit_dev", "public", "orders")
            .with_tags(&crate::db::Relation::table("orders"));
        assert_eq!(table.label, "pg-dev  adit_dev.public.orders");
    }

    fn tables(names: &[(&str, &str, &str, &str)]) -> Vec<Candidate> {
        names
            .iter()
            .map(|(c, d, q, n)| Candidate::table(c, d, q, n))
            .collect()
    }

    fn sample() -> Picker {
        Picker::new(
            tables(&[
                ("ch-dev", "adit_dev", "adit_dev", "orders"),
                ("ch-dev", "adit_dev", "adit_dev", "order_items"),
                ("pg-dev", "adit_dev", "public", "orders"),
                ("pg-dev", "adit_dev", "web", "users"),
            ]),
            0,
        )
    }

    /// Opening it shows what there is, rather than an empty list waiting to
    /// be told what to show.
    #[test]
    fn an_empty_query_lists_everything() {
        let p = sample();
        assert_eq!(p.hits().len(), 4);
        assert_eq!(
            p.selected().map(|c| c.label.as_str()),
            Some("ch-dev  adit_dev.orders")
        );
    }

    #[test]
    fn typing_ranks_by_score() {
        let mut p = sample();
        for c in "ordit".chars() {
            p.push(c);
        }
        assert_eq!(
            p.selected().map(|c| c.label.as_str()),
            Some("ch-dev  adit_dev.order_items"),
            "fuzzy initials should find order_items"
        );
    }

    /// The connection is matched, not just drawn, so one engine's tables
    /// can be singled out. nucleo reads the space as "and".
    #[test]
    fn the_connection_narrows_the_hits() {
        let mut p = sample();
        for c in "pg ord".chars() {
            p.push(c);
        }
        let got: Vec<&str> = p
            .hits()
            .iter()
            .map(|h| p.candidate(h).label.as_str())
            .collect();
        assert_eq!(got, ["pg-dev  adit_dev.public.orders"]);
    }

    /// A Postgres hit in a database this connection is not bound to has to
    /// show which, or two identically named tables are indistinguishable.
    #[test]
    fn a_database_that_is_not_the_qualifier_is_shown() {
        let c = Candidate::table("pg-dev", "billing", "public", "orders");
        assert_eq!(c.label, "pg-dev  billing.public.orders");
        let same = Candidate::table("ch-dev", "adit_dev", "adit_dev", "orders");
        assert_eq!(same.label, "ch-dev  adit_dev.orders", "no redundant repeat");
    }

    #[test]
    fn moving_wraps_at_both_ends() {
        let mut p = sample();
        p.up();
        assert_eq!(p.at(), 3, "up from the first should wrap to the last");
        p.down();
        assert_eq!(p.at(), 0);
    }

    #[test]
    fn moving_an_empty_list_does_not_panic() {
        let mut p = Picker::new(Vec::new(), 0);
        p.down();
        p.up();
        assert_eq!(p.at(), 0);
        assert!(p.selected().is_none());
    }

    /// The selection is an index into a list that changes as you type.
    #[test]
    fn the_selection_stays_inside_a_shrinking_list() {
        let mut p = sample();
        p.down();
        p.down();
        p.down();
        assert_eq!(p.at(), 3);
        for c in "pg ord".chars() {
            p.push(c);
        }
        assert_eq!(p.at(), 0, "the selection pointed past the end");
        assert!(p.selected().is_some());
    }

    /// Indexes arrive while the user is already typing; making them retype
    /// would be the feature punishing them for being quick.
    #[test]
    fn a_late_index_keeps_the_query_and_narrows_to_it() {
        let mut p = Picker::new(tables(&[("ch-dev", "a", "a", "orders")]), 1);
        for c in "users".chars() {
            p.push(c);
        }
        assert!(p.hits().is_empty());

        p.extend(tables(&[("pg-dev", "b", "public", "users")]), 0);
        assert_eq!(p.query(), "users", "the query was reset");
        assert_eq!(p.pending(), 0);
        assert_eq!(
            p.selected().map(|c| c.label.as_str()),
            Some("pg-dev  b.public.users")
        );
    }

    #[test]
    fn backspace_widens_again() {
        let mut p = sample();
        for c in "users".chars() {
            p.push(c);
        }
        assert_eq!(p.hits().len(), 1);
        for _ in 0..5 {
            p.pop();
        }
        assert_eq!(p.hits().len(), 4);
    }
}

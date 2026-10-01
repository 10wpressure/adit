//! The database tree, held per connection.
//!
//! One `Catalog` per profile rather than one shared cache: the flat
//! `database -> tables` map this replaced had no notion of which connection
//! filled it, so the first switch would have shown one engine's tables under
//! another engine's tree. Keying by profile makes that unrepresentable
//! instead of something to remember.

use super::filter::Filter;
use ratatui::widgets::ListState;
use std::collections::HashMap;

#[derive(Clone)]
pub enum Node {
    Database { name: String, expanded: bool },
    Table { database: String, name: String },
}

#[derive(Default)]
pub struct Catalog {
    pub nodes: Vec<Node>,
    /// tables per database, so collapse/expand does not re-query
    pub tables: HashMap<String, Vec<String>>,
    /// columns per (database, table), filled only when completion asks.
    /// Per connection like everything else here, and cleared by `r` with
    /// the rest of the tree.
    pub columns: HashMap<(String, String), Vec<String>>,
    /// tables whose columns have been asked for, so completion firing on
    /// every keystroke does not fire a query on every keystroke
    pub requested: std::collections::HashSet<(String, String)>,
    pub state: ListState,
    /// whether the database list has been fetched, so switching back to a
    /// connection does not re-query what is already on screen
    pub loaded: bool,
    /// bumped by every change to the shape of the tree. Lives next to the
    /// mutations so a new one cannot forget to announce itself.
    pub epoch: u64,
    /// `/` narrowing, per connection like the tree it narrows
    pub filter: Option<Filter>,
    /// indices into `nodes` that survive the filter, best match first. The
    /// cursor indexes *this*, so everything that acts on a row has to map
    /// back through it — the whole point being that the drawn list and the
    /// tree are no longer the same thing.
    visible: Vec<usize>,
    /// matched character positions per visible row, for the highlight
    highlights: Vec<Vec<u32>>,
}

impl Catalog {
    /// Position in the drawn list, which is not the position in the tree
    /// once a filter is on.
    pub fn selected(&self) -> usize {
        self.state.selected().unwrap_or(0)
    }

    /// The tree index the cursor is on, or `None` when the filter matched
    /// nothing.
    pub fn selected_node(&self) -> Option<usize> {
        self.visible.get(self.selected()).copied()
    }

    /// `(tree index, node, matched characters)` for each drawn row.
    pub fn rows(&self) -> impl Iterator<Item = (usize, &Node, &[u32])> {
        self.visible.iter().enumerate().filter_map(move |(at, &i)| {
            let matched = self.highlights.get(at).map_or(&[][..], Vec::as_slice);
            Some((i, self.nodes.get(i)?, matched))
        })
    }

    #[cfg(test)]
    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }

    /// What the filter matches against. A table carries its database, so
    /// `dev.users` finds it while the database is collapsed — otherwise a
    /// filter can only see what you happened to expand.
    fn label(node: &Node) -> String {
        match node {
            Node::Database { name, .. } => name.clone(),
            Node::Table { database, name } => format!("{database}.{name}"),
        }
    }

    /// Recompute the drawn list. Called by everything that changes either
    /// the tree or the query, so the two cannot drift apart.
    pub fn refilter(&mut self) {
        let labels: Vec<String> = self.nodes.iter().map(Self::label).collect();
        match self.filter.as_mut() {
            Some(f) if !f.is_empty() => {
                let hits = f.apply(labels.iter().map(String::as_str));
                self.visible = hits.iter().map(|h| h.index).collect();
                self.highlights = hits.into_iter().map(|h| h.matched).collect();
            }
            _ => {
                self.visible = (0..self.nodes.len()).collect();
                self.highlights = vec![Vec::new(); self.nodes.len()];
            }
        }
        let last = self.visible.len().saturating_sub(1);
        if self.selected() > last {
            self.state.select(Some(last));
        }
    }

    pub fn set_databases(&mut self, names: Vec<String>) {
        self.epoch += 1;
        self.nodes = names
            .into_iter()
            .map(|name| Node::Database {
                name,
                expanded: false,
            })
            .collect();
        self.loaded = true;
        if self.state.selected().is_none() {
            self.state.select(Some(0));
        }
        self.refilter();
    }

    /// Insert a database's tables after it and mark it expanded.
    pub fn expand_at(&mut self, i: usize, db: &str, tables: &[String]) {
        self.epoch += 1;
        if let Some(Node::Database { expanded, .. }) = self.nodes.get_mut(i) {
            *expanded = true;
        }
        let kids: Vec<Node> = tables
            .iter()
            .map(|name| Node::Table {
                database: db.to_string(),
                name: name.clone(),
            })
            .collect();
        let mut tail = self.nodes.split_off(i + 1);
        self.nodes.extend(kids);
        self.nodes.append(&mut tail);
        self.refilter();
    }

    /// Drop a database's table rows and mark it collapsed.
    pub fn collapse_at(&mut self, i: usize, db: &str) {
        self.epoch += 1;
        if let Some(Node::Database { expanded, .. }) = self.nodes.get_mut(i) {
            *expanded = false;
        }
        let mut end = i + 1;
        while matches!(self.nodes.get(end), Some(Node::Table { database, .. }) if database == db) {
            end += 1;
        }
        self.nodes.drain(i + 1..end);
        self.refilter();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        let mut c = Catalog::default();
        c.set_databases(vec!["a".into(), "b".into()]);
        c
    }

    fn labels(c: &Catalog) -> Vec<String> {
        c.nodes
            .iter()
            .map(|n| match n {
                Node::Database { name, expanded } => {
                    format!("{name}{}", if *expanded { "+" } else { "-" })
                }
                Node::Table { database, name } => format!("{database}.{name}"),
            })
            .collect()
    }

    #[test]
    fn expand_inserts_children_after_the_database() {
        let mut c = catalog();
        c.expand_at(0, "a", &["t1".into(), "t2".into()]);
        assert_eq!(labels(&c), ["a+", "a.t1", "a.t2", "b-"]);
    }

    #[test]
    fn collapse_removes_only_its_own_children() {
        let mut c = catalog();
        c.expand_at(0, "a", &["t1".into()]);
        c.expand_at(2, "b", &["t9".into()]);
        assert_eq!(labels(&c), ["a+", "a.t1", "b+", "b.t9"]);
        c.collapse_at(0, "a");
        assert_eq!(labels(&c), ["a-", "b+", "b.t9"]);
    }

    #[test]
    fn expand_collapse_round_trips() {
        let mut c = catalog();
        let before = labels(&c);
        c.expand_at(0, "a", &["t1".into(), "t2".into()]);
        c.collapse_at(0, "a");
        assert_eq!(labels(&c), before);
    }

    #[test]
    fn collapsing_an_empty_database_is_a_no_op() {
        let mut c = catalog();
        c.collapse_at(0, "a");
        assert_eq!(labels(&c), ["a-", "b-"]);
    }

    #[test]
    fn two_profiles_never_share_a_table_cache() {
        let mut per_profile: HashMap<String, Catalog> = HashMap::new();
        per_profile
            .entry("ch".into())
            .or_default()
            .tables
            .insert("adit_dev".into(), vec!["events".into()]);
        per_profile
            .entry("pg".into())
            .or_default()
            .tables
            .insert("adit_dev".into(), vec!["types_mixed".into()]);
        // same database name on both, different tables: a single shared map
        // would have returned whichever was written last
        assert_eq!(per_profile["ch"].tables["adit_dev"], ["events"]);
        assert_eq!(per_profile["pg"].tables["adit_dev"], ["types_mixed"]);
    }
}

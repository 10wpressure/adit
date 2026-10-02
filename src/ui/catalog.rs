//! The database tree, held per connection.
//!
//! The cursor, the filter and the drawn list are **not** here: they live
//! in `ui::workspace`, which flattens every connection's catalog into one
//! list. What stays is the data — what a connection contains — so a reply
//! can only ever land in its own tree.
//!
//! One `Catalog` per profile rather than one shared cache: the flat
//! `database -> tables` map this replaced had no notion of which connection
//! filled it, so the first switch would have shown one engine's tables under
//! another engine's tree. Keying by profile makes that unrepresentable
//! instead of something to remember.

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
    /// whether the database list has been fetched, so switching back to a
    /// connection does not re-query what is already on screen
    pub loaded: bool,
    /// bumped by every change to the shape of the tree. Lives next to the
    /// mutations so a new one cannot forget to announce itself.
    pub epoch: u64,
}

impl Catalog {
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

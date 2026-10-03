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

#[derive(Clone, Debug)]
pub enum Node {
    Database {
        name: String,
        expanded: bool,
    },
    /// Postgres only: `database → schema → table`. The others have two
    /// levels and never produce one of these.
    Schema {
        database: String,
        name: String,
        expanded: bool,
    },
    Table {
        /// the database it lives in. Not the SQL qualifier on Postgres —
        /// `"adit_dev"."orders"` is a cross-database reference there and
        /// is rejected — so it is kept apart from `qualifier` rather than
        /// doubling as it.
        database: String,
        /// what actually qualifies this table in SQL: the schema where
        /// there is one, the database where there is not. Every `quote`,
        /// `structure` and completion lookup uses this and only this.
        qualifier: String,
        name: String,
    },
}

impl Node {
    /// How deep this row sits, so collapsing can take everything under
    /// it without knowing what kinds of node those are.
    pub fn depth(&self) -> usize {
        match self {
            Node::Database { .. } => 0,
            Node::Schema { .. } => 1,
            // under a schema when there is one, under the database when
            // there is not
            Node::Table {
                database,
                qualifier,
                ..
            } => {
                if database == qualifier {
                    1
                } else {
                    2
                }
            }
        }
    }

    pub fn is_expanded(&self) -> bool {
        match self {
            Node::Database { expanded, .. } | Node::Schema { expanded, .. } => *expanded,
            Node::Table { .. } => false,
        }
    }

    fn set_expanded(&mut self, to: bool) {
        match self {
            Node::Database { expanded, .. } | Node::Schema { expanded, .. } => *expanded = to,
            Node::Table { .. } => {}
        }
    }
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

    /// Where a database or schema of this name sits, if it is on screen.
    pub fn position_of(&self, qualifier: &str) -> Option<usize> {
        self.nodes.iter().position(|n| match n {
            Node::Database { name, .. } | Node::Schema { name, .. } => name == qualifier,
            Node::Table { .. } => false,
        })
    }

    /// Table rows under `qualifier`, carrying the database they belong
    /// to so stage two can tell two `public` schemas apart.
    pub fn table_nodes(&self, qualifier: &str, tables: &[String]) -> Vec<Node> {
        let database = match self.nodes.iter().find(|n| match n {
            Node::Schema { name, .. } => name == qualifier,
            _ => false,
        }) {
            Some(Node::Schema { database, .. }) => database.clone(),
            // two-level engine: the qualifier is the database
            _ => qualifier.to_string(),
        };
        tables
            .iter()
            .map(|name| Node::Table {
                database: database.clone(),
                qualifier: qualifier.to_string(),
                name: name.clone(),
            })
            .collect()
    }

    /// Schema rows under a database.
    pub fn schema_nodes(database: &str, schemas: &[String]) -> Vec<Node> {
        schemas
            .iter()
            .map(|name| Node::Schema {
                database: database.to_string(),
                name: name.clone(),
                expanded: false,
            })
            .collect()
    }

    /// Insert children after `i` and mark that node expanded.
    ///
    /// One function for both levels: a database's schemas, a schema's
    /// tables, or a database's tables where the engine has no schemas.
    pub fn expand_at(&mut self, i: usize, kids: Vec<Node>) {
        self.epoch += 1;
        if let Some(n) = self.nodes.get_mut(i) {
            n.set_expanded(true);
        }
        let mut tail = self.nodes.split_off(i + 1);
        self.nodes.extend(kids);
        self.nodes.append(&mut tail);
    }

    /// Drop everything under `i` and mark it collapsed.
    ///
    /// By depth, not by kind. Draining while the next node is a `Table`
    /// of the right database stopped at the first `Schema` and left a
    /// database's schemas — and their tables — on screen under a row
    /// that claimed to be closed.
    pub fn collapse_at(&mut self, i: usize) {
        self.epoch += 1;
        let Some(depth) = self.nodes.get(i).map(Node::depth) else {
            return;
        };
        if let Some(n) = self.nodes.get_mut(i) {
            n.set_expanded(false);
        }
        let mut end = i + 1;
        while self.nodes.get(end).is_some_and(|n| n.depth() > depth) {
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
                Node::Schema {
                    database,
                    name,
                    expanded,
                } => format!("{database}/{name}{}", if *expanded { "+" } else { "-" }),
                Node::Table {
                    qualifier, name, ..
                } => format!("{qualifier}.{name}"),
            })
            .collect()
    }

    #[test]
    fn expand_inserts_children_after_the_database() {
        let mut c = catalog();
        let kids = c.table_nodes("a", &["t1".into(), "t2".into()]);
        c.expand_at(0, kids);
        assert_eq!(labels(&c), ["a+", "a.t1", "a.t2", "b-"]);
    }

    #[test]
    fn collapse_removes_only_its_own_children() {
        let mut c = catalog();
        let kids = c.table_nodes("a", &["t1".into()]);
        c.expand_at(0, kids);
        let kids = c.table_nodes("b", &["t9".into()]);
        c.expand_at(2, kids);
        assert_eq!(labels(&c), ["a+", "a.t1", "b+", "b.t9"]);
        c.collapse_at(0);
        assert_eq!(labels(&c), ["a-", "b+", "b.t9"]);
    }

    #[test]
    fn expand_collapse_round_trips() {
        let mut c = catalog();
        let before = labels(&c);
        let kids = c.table_nodes("a", &["t1".into(), "t2".into()]);
        c.expand_at(0, kids);
        c.collapse_at(0);
        assert_eq!(labels(&c), before);
    }

    #[test]
    fn collapsing_an_empty_database_is_a_no_op() {
        let mut c = catalog();
        c.collapse_at(0);
        assert_eq!(labels(&c), ["a-", "b-"]);
    }

    /// Collapsing a Postgres database has to take its schemas *and
    /// their tables*. Draining while the next node is a table of the
    /// right database stopped at the first schema and left the whole
    /// subtree on screen under a row that said it was closed.
    #[test]
    fn collapsing_a_database_takes_its_schemas_and_their_tables() {
        let mut c = Catalog::default();
        c.set_databases(vec!["adit_dev".into(), "other".into()]);
        c.expand_at(
            0,
            Catalog::schema_nodes("adit_dev", &["public".into(), "reporting".into()]),
        );
        let kids = c.table_nodes("public", &["orders".into()]);
        c.expand_at(1, kids);
        let kids = c.table_nodes("reporting", &["daily".into()]);
        c.expand_at(3, kids);
        assert_eq!(
            labels(&c),
            [
                "adit_dev+",
                "adit_dev/public+",
                "public.orders",
                "adit_dev/reporting+",
                "reporting.daily",
                "other-"
            ]
        );

        c.collapse_at(0);
        assert_eq!(
            labels(&c),
            ["adit_dev-", "other-"],
            "a schema or one of its tables survived the collapse"
        );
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

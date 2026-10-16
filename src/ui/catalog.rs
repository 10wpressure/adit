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

use std::collections::{HashMap, HashSet};

use crate::db::{Kind, Relation, Schema};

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
        /// whether this role holds `USAGE` on it
        readable: bool,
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
        /// table, view, materialized view…, drawn as a tag beside the name
        kind: Kind,
        /// whether this role may `SELECT` from it; drawn, never enforced
        readable: bool,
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

    /// Where this row sits in its connection's tree, as the parts that
    /// name it: what a favourite or a hidden row is remembered by.
    pub fn key(&self) -> Vec<String> {
        match self {
            Node::Database { name, .. } => vec![name.clone()],
            Node::Schema { database, name, .. } => vec![database.clone(), name.clone()],
            Node::Table {
                database,
                qualifier,
                name,
                ..
            } if database == qualifier => vec![database.clone(), name.clone()],
            Node::Table {
                database,
                qualifier,
                name,
                ..
            } => vec![database.clone(), qualifier.clone(), name.clone()],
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
    /// tables per `(database, qualifier)`. Keyed by both, because every
    /// Postgres database has a `public` schema: keyed by qualifier
    /// alone, the second database's tables landed under the first one's
    /// `public` and piled up there.
    pub tables: HashMap<(String, String), Vec<Relation>>,
    /// columns per (database, table), filled only when completion asks.
    /// Per connection like everything else here, and cleared by `r` with
    /// the rest of the tree.
    pub columns: HashMap<(String, String), Vec<String>>,
    /// tables whose columns have been asked for, so completion firing on
    /// every keystroke does not fire a query on every keystroke
    pub requested: HashSet<(String, String)>,
    /// whether the database list has been fetched, so switching back to a
    /// connection does not re-query what is already on screen
    pub loaded: bool,
    /// bumped by every change to the shape of the tree. Lives next to the
    /// mutations so a new one cannot forget to announce itself.
    pub epoch: u64,
    /// the database list as last fetched, and schemas per database — kept
    /// beside `tables` so the whole catalog can be saved to disk
    pub databases: Vec<String>,
    pub schemas: HashMap<String, Vec<Schema>>,
    /// levels whose contents came from the disk cache and have not been
    /// listed afresh yet, by the key of the row they hang from: `[]` for
    /// the database list, `[db]`, or `[db, schema]`. Drawn as `cached`.
    pub stale: HashSet<Vec<String>>,
    /// rows that would not open, by the same keys: a database whose
    /// connection was refused, a database or schema whose listing failed.
    /// Drawn as `✗` on the row until something under it succeeds.
    pub failures: HashMap<Vec<String>, Failure>,
}

/// Why a row would not open, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// the whole reason, this session: what `y` copies. From disk it is
    /// only `label`, because the server's words name hosts and users
    /// and the cache promises to hold neither.
    pub why: String,
    /// what the row shows this session: the server's own message where
    /// there was one, since the whole chain starts with adit's contexts —
    /// `opening profile …: connecting to …:` — and the row has room for
    /// a few words
    pub short: String,
    /// adit's own words for it, the part that is saved
    pub label: String,
    /// seconds since the epoch
    pub at: u64,
    /// from an earlier session, so drawn with its age
    pub remembered: bool,
}

impl Failure {
    /// A failure seen now. `code` is the server's, where one survived;
    /// `opening` says whether it was the connection or a listing.
    pub fn now(why: String, short: String, code: Option<&str>, opening: bool) -> Self {
        Self {
            label: label(code, opening).to_owned(),
            why,
            short,
            at: unix_now(),
            remembered: false,
        }
    }

    /// What the row says after `✗`: the reason's first line this
    /// session, its age and adit's label for one remembered.
    pub fn shown(&self, now: u64) -> String {
        if self.remembered {
            format!("{} ago: {}", age(now.saturating_sub(self.at)), self.label)
        } else {
            self.short.lines().next().unwrap_or_default().to_owned()
        }
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The reasons adit names itself, from the codes that mean something to
/// someone looking at a tree. Anything else is said generally: the server's
/// own text is on screen for the session it happened in.
fn label(code: Option<&str>, opening: bool) -> &'static str {
    match code {
        Some("28000") => "refused by the server's pg_hba.conf",
        Some("28P01") => "password rejected",
        Some("3D000") => "no such database",
        Some("42501") => "no permission",
        Some("53300") => "too many connections",
        _ if opening => "would not open",
        _ => "could not be listed",
    }
}

/// `40s`, `5m`, `3h`, `2d`: the one unit that matters.
fn age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// The key of the row a `(database, qualifier)` level hangs from: the
/// database itself where it is the qualifier, the schema where it is not.
pub fn level_key(database: &str, qualifier: &str) -> Vec<String> {
    if database == qualifier {
        vec![database.to_owned()]
    } else {
        vec![database.to_owned(), qualifier.to_owned()]
    }
}

impl Catalog {
    /// Draw what the disk cache had, before anything is fetched.
    ///
    /// Only into a catalog that has nothing yet: a cache must never paper
    /// over a live listing. Every level it supplies is marked stale, so the
    /// tree says `cached` on it until the server has answered, and `loaded`
    /// stays false, so the database list is still fetched.
    pub fn seed(&mut self, entry: crate::ui::cache::Entry) -> bool {
        if self.loaded || !self.nodes.is_empty() || entry.databases.is_empty() {
            return false;
        }
        self.epoch += 1;
        self.nodes = entry
            .databases
            .iter()
            .map(|name| Node::Database {
                name: name.clone(),
                expanded: false,
            })
            .collect();
        self.stale.insert(Vec::new());
        for (db, list) in entry.schemas {
            self.stale.insert(vec![db.clone()]);
            self.schemas.insert(db, list);
        }
        for l in entry.tables {
            self.stale.insert(level_key(&l.database, &l.qualifier));
            self.tables.insert((l.database, l.qualifier), l.relations);
        }
        for f in entry.failures {
            self.failures.insert(
                f.key,
                Failure {
                    why: f.label.clone(),
                    short: f.label.clone(),
                    label: f.label,
                    at: f.at,
                    remembered: true,
                },
            );
        }
        self.databases = entry.databases;
        true
    }

    /// What to save: everything listed, stale or fresh — a stale level was
    /// still a real answer, only an older one.
    pub fn entry(&self, fingerprint: &str) -> crate::ui::cache::Entry {
        let mut tables: Vec<crate::ui::cache::Level> = self
            .tables
            .iter()
            .map(
                |((database, qualifier), relations)| crate::ui::cache::Level {
                    database: database.clone(),
                    qualifier: qualifier.clone(),
                    relations: relations.clone(),
                },
            )
            .collect();
        tables.sort_by(|a, b| (&a.database, &a.qualifier).cmp(&(&b.database, &b.qualifier)));
        crate::ui::cache::Entry {
            version: crate::ui::cache::VERSION,
            fingerprint: fingerprint.to_owned(),
            databases: self.databases.clone(),
            schemas: self.schemas.clone().into_iter().collect(),
            tables,
            failures: {
                let mut f: Vec<crate::ui::cache::Remembered> = self
                    .failures
                    .iter()
                    .map(|(key, f)| crate::ui::cache::Remembered {
                        key: key.clone(),
                        label: f.label.clone(),
                        at: f.at,
                    })
                    .collect();
                f.sort_by(|a, b| a.key.cmp(&b.key));
                f
            },
        }
    }

    /// The top level, from a fresh listing.
    ///
    /// Merged rather than rebuilt: a database still on the server keeps
    /// whatever is open under it. The list shown before the reply may have
    /// come from the disk cache, and you may already have opened one of
    /// those — a reply that collapsed it would undo the point of showing
    /// the cached tree at all.
    pub fn set_databases(&mut self, names: Vec<String>) {
        self.epoch += 1;
        self.stale.remove(&Vec::new());
        // a database that is gone takes what was listed under it along, or
        // it would be saved again on every write and come back as cached
        // if the name ever reappeared
        self.tables.retain(|(d, _), _| names.contains(d));
        self.schemas.retain(|d, _| names.contains(d));
        self.stale
            .retain(|k| k.first().is_none_or(|d| names.contains(d)));
        self.failures
            .retain(|k, _| k.first().is_none_or(|d| names.contains(d)));
        self.databases.clone_from(&names);
        let fresh = names
            .into_iter()
            .map(|name| Node::Database {
                name,
                expanded: false,
            })
            .collect();
        let end = self.nodes.len();
        self.splice_level(0, end, fresh);
        self.loaded = true;
    }

    /// Where a database or schema of this name sits, if it is on screen.
    /// Where the node for `(database, qualifier)` sits.
    ///
    /// The database is part of the question, not context: `public`
    /// names a schema in every Postgres database on the server, and
    /// matching the first one puts a reply in the wrong subtree.
    pub fn position_of(&self, database: &str, qualifier: &str) -> Option<usize> {
        self.nodes.iter().position(|n| match n {
            Node::Database { name, .. } => name == qualifier && database == qualifier,
            Node::Schema {
                database: d, name, ..
            } => d == database && name == qualifier,
            Node::Table { .. } => false,
        })
    }

    /// Whether `database`'s only schema is an open `public`, whose row the
    /// tree leaves out and draws the tables of in its place. See
    /// `workspace::arrange`, which makes the same call from the nodes.
    pub fn lifts(&self, database: &str) -> bool {
        let Some(at) = self.position_of(database, database) else {
            return false;
        };
        let mut schemas = self.nodes[at + 1..]
            .iter()
            .take_while(|n| n.depth() > 0)
            .filter(|n| matches!(n, Node::Schema { .. }));
        matches!(
            (schemas.next(), schemas.next()),
            (Some(Node::Schema { name, expanded: true, .. }), None) if name == "public"
        )
    }

    /// Tables by qualifier, as completion wants them.
    ///
    /// `bound` is the database this connection cannot see past — only
    /// `Postgres` has one. `ClickHouse` and `MySQL` can name any database in
    /// a query, so filtering their tables to one would hide names that
    /// are perfectly reachable.
    pub fn tables_visible(&self, bound: Option<&str>) -> HashMap<String, Vec<String>> {
        self.tables
            .iter()
            .filter(|((d, _), _)| bound.is_none_or(|b| d == b))
            // completion wants names; a view completes like a table
            .map(|((_, q), t)| (q.clone(), t.iter().map(|r| r.name.clone()).collect()))
            .collect()
    }

    /// Table rows under `database`.`qualifier`.
    pub fn table_nodes(database: &str, qualifier: &str, tables: &[Relation]) -> Vec<Node> {
        tables
            .iter()
            .map(|r| Node::Table {
                database: database.to_string(),
                qualifier: qualifier.to_string(),
                name: r.name.clone(),
                kind: r.kind,
                readable: r.readable,
            })
            .collect()
    }

    /// Schema rows under a database.
    pub fn schema_nodes(database: &str, schemas: &[Schema]) -> Vec<Node> {
        schemas
            .iter()
            .map(|s| Node::Schema {
                database: database.to_string(),
                name: s.name.clone(),
                expanded: false,
                readable: s.readable,
            })
            .collect()
    }

    /// Open `database`.`qualifier` and put `kids` under it.
    ///
    /// By name rather than by index, because folding the siblings first
    /// moves the index — and every caller that passed one had to know
    /// that. One function for both levels: a database's schemas, a
    /// schema's tables, or a database's tables where the engine has no
    /// schemas.
    ///
    /// `fold` closes the other nodes at the same depth first. Doing it
    /// here rather than in the callers is the difference between the
    /// option working and working only for things not already cached —
    /// which is how it first shipped.
    pub fn expand(&mut self, database: &str, qualifier: &str, kids: Vec<Node>, fold: bool) -> bool {
        let Some(i) = self.position_of(database, qualifier) else {
            return false;
        };
        if fold {
            self.fold_siblings_of(i);
        }
        // the fold moved it, so ask again rather than trusting `i`
        let Some(i) = self.position_of(database, qualifier) else {
            return false;
        };
        if self.nodes[i].is_expanded() {
            // already showing children, from the cache or an earlier reply:
            // these replace them, they do not go beside them
            self.replace_children(i, kids);
        } else {
            self.expand_at(i, kids);
        }
        true
    }

    /// Swap node `i`'s children for `kids`, keeping the open subtree of
    /// any child still there. Names that went away go, new ones appear,
    /// and nothing is listed twice.
    pub fn replace_children(&mut self, i: usize, kids: Vec<Node>) {
        self.epoch += 1;
        let Some(depth) = self.nodes.get(i).map(Node::depth) else {
            return;
        };
        if let Some(n) = self.nodes.get_mut(i) {
            n.set_expanded(true);
        }
        let mut end = i + 1;
        while self.nodes.get(end).is_some_and(|n| n.depth() > depth) {
            end += 1;
        }
        self.splice_level(i + 1, end, kids);
    }

    /// Replace the sibling blocks in `start..end` with `fresh`, carrying
    /// over the subtree of each fresh node whose old self was open.
    fn splice_level(&mut self, start: usize, end: usize, fresh: Vec<Node>) {
        let old: Vec<Node> = self.nodes.drain(start..end).collect();
        let mut kept: HashMap<Vec<String>, Vec<Node>> = HashMap::new();
        let mut i = 0;
        while i < old.len() {
            let head = i;
            i += 1;
            while i < old.len() && old[i].depth() > old[head].depth() {
                i += 1;
            }
            kept.insert(old[head].key(), old[head..i].to_vec());
        }
        let mut level = Vec::with_capacity(fresh.len());
        for mut node in fresh {
            match kept.remove(&node.key()) {
                // the fresh node, for its kind and access, with the old
                // one's open state and subtree
                Some(block) if block[0].is_expanded() => {
                    node.set_expanded(true);
                    level.push(node);
                    level.extend(block.into_iter().skip(1));
                }
                _ => level.push(node),
            }
        }
        let tail = self.nodes.split_off(start);
        self.nodes.extend(level);
        self.nodes.extend(tail);
    }

    /// Insert children after `i` and mark that node expanded.
    pub fn expand_at(&mut self, i: usize, kids: Vec<Node>) {
        self.epoch += 1;
        if let Some(n) = self.nodes.get_mut(i) {
            n.set_expanded(true);
        }
        let mut tail = self.nodes.split_off(i + 1);
        self.nodes.extend(kids);
        self.nodes.append(&mut tail);
    }

    /// Close every other node at the same depth, leaving `keep` open.
    ///
    /// Indices shift as rows are removed, so this works from the end
    /// backwards and re-finds `keep` after; collapsing forwards and
    /// trusting the original index closes the wrong rows.
    pub fn fold_siblings_of(&mut self, keep: usize) {
        let Some(depth) = self.nodes.get(keep).map(Node::depth) else {
            return;
        };
        let targets: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(i, n)| *i != keep && n.depth() == depth && n.is_expanded())
            .map(|(i, _)| i)
            .collect();
        for i in targets.into_iter().rev() {
            self.collapse_at(i);
        }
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
                    ..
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
        let kids = Catalog::table_nodes("a", "a", &["t1".into(), "t2".into()]);
        c.expand_at(0, kids);
        assert_eq!(labels(&c), ["a+", "a.t1", "a.t2", "b-"]);
    }

    #[test]
    fn collapse_removes_only_its_own_children() {
        let mut c = catalog();
        let kids = Catalog::table_nodes("a", "a", &["t1".into()]);
        c.expand_at(0, kids);
        let kids = Catalog::table_nodes("b", "b", &["t9".into()]);
        c.expand_at(2, kids);
        assert_eq!(labels(&c), ["a+", "a.t1", "b+", "b.t9"]);
        c.collapse_at(0);
        assert_eq!(labels(&c), ["a-", "b+", "b.t9"]);
    }

    #[test]
    fn expand_collapse_round_trips() {
        let mut c = catalog();
        let before = labels(&c);
        let kids = Catalog::table_nodes("a", "a", &["t1".into(), "t2".into()]);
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
        let kids = Catalog::table_nodes("adit_dev", "public", &["orders".into()]);
        c.expand_at(1, kids);
        let kids = Catalog::table_nodes("adit_dev", "reporting", &["daily".into()]);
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

    /// Every Postgres database has a `public`. Keyed by qualifier
    /// alone, the second database's tables landed under the first
    /// one's schema, sometimes appearing there several times.
    #[test]
    fn two_databases_with_the_same_schema_name_do_not_collide() {
        let mut c = Catalog::default();
        c.set_databases(vec!["shop".into(), "web".into()]);
        c.expand_at(0, Catalog::schema_nodes("shop", &["public".into()]));
        // shop, shop/public, web
        c.expand_at(2, Catalog::schema_nodes("web", &["public".into()]));

        let shop = c.position_of("shop", "public").expect("shop's public");
        let web = c.position_of("web", "public").expect("web's public");
        assert_ne!(shop, web, "both `public` rows resolved to the same node");

        c.expand_at(
            web,
            Catalog::table_nodes("web", "public", &["sessions".into()]),
        );
        assert_eq!(
            labels(&c),
            [
                "shop+",
                "shop/public-",
                "web+",
                "web/public+",
                "public.sessions"
            ],
            "web's table landed under shop"
        );
    }

    #[test]
    fn two_profiles_never_share_a_table_cache() {
        let mut per_profile: HashMap<String, Catalog> = HashMap::new();
        per_profile.entry("ch".into()).or_default().tables.insert(
            ("adit_dev".into(), "adit_dev".into()),
            vec![Relation::table("events")],
        );
        per_profile.entry("pg".into()).or_default().tables.insert(
            ("adit_dev".into(), "adit_dev".into()),
            vec![Relation::table("types_mixed")],
        );
        // same database name on both, different tables: a single shared map
        // would have returned whichever was written last
        let key = ("adit_dev".to_string(), "adit_dev".to_string());
        assert_eq!(per_profile["ch"].tables[&key], [Relation::table("events")]);
        assert_eq!(
            per_profile["pg"].tables[&key],
            [Relation::table("types_mixed")]
        );
    }
}

#[cfg(test)]
mod fold_tests {
    use super::*;

    /// On a server with twenty-five databases, every one you look at
    /// stays open and the tree becomes a scroll. Opt-in, because
    /// closing something the user opened is the kind of help that is
    /// infuriating when it guesses wrong.
    #[test]
    fn folding_closes_the_siblings_and_only_them() {
        let mut c = Catalog::default();
        c.set_databases(vec!["a".into(), "b".into(), "x".into()]);
        c.expand_at(0, Catalog::schema_nodes("a", &["public".into()]));
        // a, a/public, b, x
        c.expand_at(2, Catalog::schema_nodes("b", &["public".into()]));
        // a, a/public, b, b/public, x
        assert_eq!(c.nodes.len(), 5);

        let b = c.position_of("b", "b").expect("b");
        c.fold_siblings_of(b);

        let names: Vec<String> = c
            .nodes
            .iter()
            .map(|n| match n {
                Node::Database { name, expanded } => {
                    format!("{name}{}", if *expanded { "+" } else { "-" })
                }
                Node::Schema { database, name, .. } => format!("{database}/{name}"),
                Node::Table { name, .. } => name.clone(),
            })
            .collect();
        assert_eq!(
            names,
            ["a-", "b+", "b/public", "x-"],
            "it should close a and leave b alone"
        );
    }

    /// It works backwards through the indices because each collapse
    /// shifts the ones after it. Forwards, it closes the wrong rows.
    #[test]
    fn folding_survives_the_indices_shifting_under_it() {
        let mut c = Catalog::default();
        c.set_databases(vec!["a".into(), "b".into(), "c".into(), "d".into()]);
        for (i, db) in [(0, "a"), (2, "b"), (4, "c")] {
            c.expand_at(i, Catalog::schema_nodes(db, &["public".into()]));
        }
        let d = c.position_of("d", "d").expect("d");
        c.fold_siblings_of(d);
        assert_eq!(
            c.nodes.len(),
            4,
            "every schema row should be gone: {:?}",
            c.nodes
        );
        assert!(c.nodes.iter().all(|n| !n.is_expanded()));
    }

    fn names(c: &Catalog) -> Vec<String> {
        c.nodes
            .iter()
            .map(|n| format!("{}{}", "  ".repeat(n.depth()), n.key().join(".")))
            .collect()
    }

    /// A fresh reply over children that are already showing — from the
    /// disk cache, or an earlier reply — replaces them: one added, one
    /// gone, an open child keeps what is under it, nothing twice.
    #[test]
    fn a_fresh_level_replaces_what_was_there_and_keeps_what_is_open() {
        let mut c = Catalog::default();
        c.set_databases(vec!["pg".into()]);
        c.expand_at(
            0,
            Catalog::schema_nodes("pg", &["public".into(), "old".into()]),
        );
        // public is open, with a table under it
        let at = c.position_of("pg", "public").expect("public");
        c.expand_at(at, Catalog::table_nodes("pg", "public", &["orders".into()]));

        let fresh = Catalog::schema_nodes("pg", &["new".into(), "public".into()]);
        assert!(c.expand("pg", "pg", fresh, false));
        assert_eq!(
            names(&c),
            ["pg", "  pg.new", "  pg.public", "    pg.public.orders"],
            "old should go, new appear, public keep its table, nothing doubled"
        );
    }

    /// The top level the same way: databases from the cache, one opened,
    /// then the live list arrives.
    #[test]
    fn a_fresh_database_list_keeps_an_open_database_open() {
        let mut c = Catalog::default();
        c.set_databases(vec!["a".into(), "b".into(), "gone".into()]);
        c.expand_at(1, Catalog::table_nodes("b", "b", &["t".into()]));
        c.set_databases(vec!["a".into(), "b".into(), "c".into()]);
        assert_eq!(names(&c), ["a", "b", "  b.t", "c"]);
    }
}

//! Every configured connection in one tree.
//!
//! The left pane used to show one connection's databases, with the others
//! reachable only through a picker — so the shape of the workspace was
//! invisible: what exists, what is open, what is read-only. Now each
//! profile is a root, open or not, and connecting is what happens when
//! you press `⏎` on one, exactly as expanding a database is.
//!
//! ## Why this is a view and not a tree
//!
//! The per-profile `Catalog` stays exactly as it was: the nodes, the
//! fetched tables, the columns. Replies still route into their own
//! catalog, which is the isolation `catalog.rs` exists to make
//! unrepresentable rather than remembered.
//!
//! What moves here is the *view* — one cursor, one filter, one flattened
//! list across all of them. A row either is a connection or points at a
//! node in one connection's catalog. Nothing about a connection's
//! contents lives here, so a reply arriving for a background connection
//! cannot touch the foreground one by going through this.
//!
//! ## The cursor is not the active connection
//!
//! Moving the cursor over another connection's subtree must not change
//! which connection the editor runs against. `active` drives the query
//! buffer, the result grid and completion, and `swap_buffer` *moves* the
//! buffer rather than copying it — so if `j` changed `active`, scrolling
//! the tree would carry your half-written query to another database.
//! `active` changes only on a deliberate action.
//!
//! ## The cursor holds a row, not a number
//!
//! The list is rebuilt every frame, and a reply for a background
//! connection can add or take rows above the cursor. Keeping the cursor's
//! number moved it onto whatever slid into that place, so `⏎`, `e` or `x`
//! acted on a connection nobody had pointed at. Each row carries a
//! `RowId` built with it — the catalog has already changed by the time the
//! list is rebuilt, so an old `Node(i)` cannot be looked up again — and
//! the cursor goes back to the row with the same id. See `Workspace::follow`
//! for where it goes when that row is gone.

use super::catalog::{Catalog, Node};
use super::filter::Filter;
use super::marks::{Mark, Marks};
use crate::conn::ProfileRow;
use ratatui::widgets::ListState;
use std::collections::{HashMap, HashSet};

/// What a drawn row is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    /// a `[groups]` heading, above the connections in it
    Group(String),
    /// a configured profile
    Connection,
    /// an index into that profile's `Catalog::nodes`
    Node(usize),
}

/// What a row is, wherever it is drawn: the thing the cursor holds on to
/// while the list changes under it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowId {
    Group(String),
    Connection(String),
    Node {
        profile: String,
        /// `Node::key`
        key: Vec<String>,
        /// a table and a schema can share a key where the engine has no
        /// schemas and a table is named like one
        table: bool,
    },
}

impl RowId {
    fn node(profile: &str, node: &Node) -> Self {
        RowId::Node {
            profile: profile.to_owned(),
            key: node.key(),
            table: matches!(node, Node::Table { .. }),
        }
    }

    /// The row this one is drawn under: a node's database or schema, a
    /// database's connection, a connection's group.
    fn parent(&self, group: Option<&str>) -> Option<RowId> {
        match self {
            RowId::Group(_) => None,
            RowId::Connection(_) => group.map(|g| RowId::Group(g.to_owned())),
            RowId::Node { profile, key, .. } if key.len() > 1 => Some(RowId::Node {
                profile: profile.clone(),
                key: key[..key.len() - 1].to_vec(),
                table: false,
            }),
            RowId::Node { profile, .. } => Some(RowId::Connection(profile.clone())),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub profile: String,
    pub kind: RowKind,
    /// what the cursor holds on to; see the module doc
    pub id: RowId,
    /// characters the filter matched, for the highlight
    pub matched: Vec<u32>,
    /// hidden, and drawn only because `H` is showing hidden rows
    pub hidden: bool,
    pub favourite: bool,
    /// the group this row is drawn under, so it is indented beneath it
    pub group: Option<String>,
    /// drawn one level up, in the place of a schema row that is left out:
    /// a database whose only schema is `public` shows its tables
    /// directly, since that level says nothing
    pub lifted: bool,
}

/// Whether a connection has ever been opened, and whether it still is.
///
/// Three states rather than two, because a connection the idle sweep
/// closed has to look different from one never opened: the first reopens
/// silently on use and the second is a connection attempt that has not
/// happened yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    Unopened,
    Open,
    Idle,
}

#[derive(Default)]
pub struct Workspace {
    pub state: ListState,
    /// `/` narrowing, over every connection at once
    pub filter: Option<Filter>,
    /// `H`: draw hidden rows, dimmed, so one can be found and unhidden
    pub show_hidden: bool,
    /// connections whose subtree is showing
    expanded: HashSet<String>,
    /// groups folded shut. Open is the default, so a new group is never
    /// a place connections go to disappear.
    collapsed_groups: HashSet<String>,
    /// connections that were open and are not any more
    idle: HashSet<String>,
    rows: Vec<Row>,
    /// bumped by anything that changes the drawn list, including a reply
    /// landing in a *background* connection's catalog — which the old
    /// per-active-catalog redraw key could not see.
    pub epoch: u64,
}

impl Workspace {
    pub fn selected(&self) -> usize {
        self.state.selected().unwrap_or(0)
    }

    pub fn row(&self) -> Option<&Row> {
        self.rows.get(self.selected())
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn is_expanded(&self, profile: &str) -> bool {
        self.expanded.contains(profile)
    }

    pub fn is_group_collapsed(&self, group: &str) -> bool {
        self.collapsed_groups.contains(group)
    }

    pub fn toggle_group(&mut self, group: &str) {
        if !self.collapsed_groups.remove(group) {
            self.collapsed_groups.insert(group.to_owned());
        }
        self.epoch += 1;
    }

    pub fn expand(&mut self, profile: &str) {
        self.expanded.insert(profile.to_owned());
        self.epoch += 1;
    }

    pub fn collapse(&mut self, profile: &str) {
        self.expanded.remove(profile);
        self.epoch += 1;
    }

    /// Mark a connection closed by the idle sweep, so it draws differently
    /// from one that was never opened.
    pub fn went_idle(&mut self, profile: &str) {
        self.idle.insert(profile.to_owned());
        self.epoch += 1;
    }

    pub fn opened(&mut self, profile: &str) {
        self.idle.remove(profile);
        self.epoch += 1;
    }

    pub fn live(&self, profile: &str, open: bool) -> Live {
        if open {
            Live::Open
        } else if self.idle.contains(profile) {
            Live::Idle
        } else {
            Live::Unopened
        }
    }

    /// Recompute the drawn list from the profiles and their catalogs.
    ///
    /// Cheap and called every frame rather than invalidated by hand: the
    /// previous design recomputed on every mutation precisely so the list
    /// and the tree could not drift, and spreading that duty over a dozen
    /// call sites is how one of them gets forgotten.
    pub fn rebuild(
        &mut self,
        profiles: &[ProfileRow],
        catalogs: &HashMap<String, Catalog>,
        marks: &Marks,
    ) {
        let mut rows = Vec::new();
        let mut labels = Vec::new();
        let filtering = self.filter.as_ref().is_some_and(|f| !f.is_empty());
        // groups in `group_order` first, then the rest by name; profiles in
        // no group after every group
        let mut ordered: Vec<&ProfileRow> = profiles.iter().collect();
        ordered.sort_by(|a, b| {
            let key = |p: &ProfileRow| {
                p.group
                    .as_ref()
                    .map_or((1, 0, String::new()), |g| (0, g.rank, g.name.clone()))
            };
            key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name))
        });
        let mut heading: Option<&str> = None;
        for p in ordered {
            let group = p.group.as_ref().map(|g| g.name.clone());
            if let Some(g) = &p.group
                && heading != Some(g.name.as_str())
            {
                heading = Some(g.name.as_str());
                rows.push(Row {
                    profile: String::new(),
                    kind: RowKind::Group(g.name.clone()),
                    id: RowId::Group(g.name.clone()),
                    matched: Vec::new(),
                    hidden: false,
                    favourite: false,
                    group: None,
                    lifted: false,
                });
                labels.push(g.name.clone());
            }
            if !filtering
                && group
                    .as_deref()
                    .is_some_and(|g| self.collapsed_groups.contains(g))
            {
                continue;
            }
            rows.push(Row {
                profile: p.name.clone(),
                kind: RowKind::Connection,
                id: RowId::Connection(p.name.clone()),
                matched: Vec::new(),
                hidden: false,
                favourite: false,
                group: group.clone(),
                lifted: false,
            });
            // `prod/` is part of what a connection is matched by, so typing
            // the group's name finds everything in it
            labels.push(match &group {
                Some(g) => format!("{g}/{}", p.name),
                None => p.name.clone(),
            });
            if !self.expanded.contains(&p.name) {
                continue;
            }
            let Some(cat) = catalogs.get(&p.name) else {
                continue;
            };
            let mark = |m: Mark, n: &Node| marks.is(m, &p.name, &n.key());
            for Placed {
                at: i,
                hidden,
                favourite,
                lifted,
            } in arrange(&cat.nodes, &mark, self.show_hidden)
            {
                rows.push(Row {
                    profile: p.name.clone(),
                    kind: RowKind::Node(i),
                    id: RowId::node(&p.name, &cat.nodes[i]),
                    matched: Vec::new(),
                    hidden,
                    favourite,
                    group: group.clone(),
                    lifted,
                });
                labels.push(label(&cat.nodes[i]));
            }
        }

        let before = std::mem::take(&mut self.rows);
        self.narrow(&rows, &labels);
        if filtering {
            // A match inside a folded group must still keep its heading visible.
            self.rows.retain(|row| {
                row.group
                    .as_ref()
                    .is_none_or(|group| !self.collapsed_groups.contains(group))
            });
        }
        self.follow(&before);
    }

    /// Put the cursor back on the row it was on in `before`.
    ///
    /// When that row is gone, somewhere near it, in this order:
    ///
    /// - the first row drawn below it: a lone
    ///   `public` left out puts its tables in its place, and a filter can
    ///   keep a database's tables and not the database;
    /// - the nearest sibling still drawn, the next one first, so `-` down
    ///   a list hides one row after another;
    /// - the nearest ancestor still drawn;
    /// - and failing all of those, the same number, clamped.
    fn follow(&mut self, before: &[Row]) {
        let at = self.state.selected();
        // a cursor past the end (`G`, or `j` on the last row) holds no row
        let held = at.and_then(|at| before.get(at).map(|r| (at, r)));
        let to = held.and_then(|(at, held)| {
            // the common frame: nothing moved
            if self.rows.get(at).is_some_and(|r| r.id == held.id) {
                return Some(at);
            }
            let drawn: HashMap<&RowId, usize> = self
                .rows
                .iter()
                .enumerate()
                .map(|(i, r)| (&r.id, i))
                .collect();
            if let Some(&i) = drawn.get(&held.id) {
                return Some(i);
            }
            let group = held.group.as_deref();
            let below = |r: &Row| {
                let group = r.group.as_deref();
                let mut up = r.id.parent(group);
                while let Some(id) = up {
                    if id == held.id {
                        return true;
                    }
                    up = id.parent(group);
                }
                false
            };
            // in the new list: a lone `public`'s tables arrive with the
            // very reply that leaves it out
            if let Some(i) = self.rows.iter().position(below) {
                return Some(i);
            }
            let parent = held.id.parent(group);
            let siblings = before[at + 1..].iter().chain(before[..at].iter().rev());
            if let Some(i) = siblings
                .filter(|r| r.id.parent(r.group.as_deref()) == parent)
                .find_map(|r| drawn.get(&r.id).copied())
            {
                return Some(i);
            }
            let mut up = parent;
            while let Some(id) = up {
                if let Some(&i) = drawn.get(&id) {
                    return Some(i);
                }
                up = id.parent(group);
            }
            None
        });
        let last = self.rows.len().saturating_sub(1);
        match (to, self.state.selected()) {
            (Some(i), _) => self.state.select(Some(i)),
            (None, Some(s)) if s > last => self.state.select(Some(last)),
            (None, None) if !self.rows.is_empty() => self.state.select(Some(0)),
            _ => {}
        }
    }

    /// Keep the rows the `/` filter matches, plus what they hang from.
    fn narrow(&mut self, rows: &[Row], labels: &[String]) {
        // A filter hides rows, and a connection row is how you reach a
        // connection at all — but hiding it when its own children match
        // would orphan them, so a connection survives if it matches or if
        // any of its rows do.
        if let Some(f) = self.filter.as_mut()
            && !f.is_empty()
        {
            let hits = f.apply(labels.iter().map(String::as_str));
            let mut keep: Vec<(usize, Vec<u32>)> =
                hits.into_iter().map(|h| (h.index, h.matched)).collect();
            let matched_profiles: HashSet<&str> = keep
                .iter()
                .map(|(i, _)| rows[*i].profile.as_str())
                .collect();
            for (i, r) in rows.iter().enumerate() {
                if r.kind == RowKind::Connection
                    && matched_profiles.contains(r.profile.as_str())
                    && !keep.iter().any(|(k, _)| *k == i)
                {
                    keep.push((i, Vec::new()));
                }
            }
            // and a group heading survives if anything under it does
            let matched_groups: HashSet<String> = keep
                .iter()
                .filter_map(|(i, _)| rows[*i].group.clone())
                .collect();
            for (i, r) in rows.iter().enumerate() {
                if let RowKind::Group(g) = &r.kind
                    && matched_groups.contains(g)
                    && !keep.iter().any(|(k, _)| *k == i)
                {
                    keep.push((i, Vec::new()));
                }
            }
            // back into tree order, so the list does not reshuffle as the
            // tree below each connection is read top to bottom
            keep.sort_by_key(|(i, _)| *i);
            self.rows = keep
                .into_iter()
                .map(|(i, matched)| Row {
                    matched,
                    ..rows[i].clone()
                })
                .collect();
        } else {
            self.rows = rows.to_vec();
        }
    }
}

/// A node's place in the drawn tree.
struct Placed {
    /// its index in `Catalog::nodes`
    at: usize,
    hidden: bool,
    favourite: bool,
    /// see `Row::lifted`
    lifted: bool,
}

/// The order a connection's rows are drawn in, and which of them to draw.
///
/// The catalog keeps its nodes in tree order and stays the one place a
/// reply lands. This is only the view of it: within each level favourites
/// come first, each carrying its subtree with it, and the rest keep their
/// order. A hidden row is left out with everything under it, unless
/// `show_hidden`, when it is kept and flagged so it can be drawn dimmed.
/// The indices still point into `nodes`, so everything that acts on a row
/// finds the node it means.
///
/// One more row is left out: an open `public` that is the only schema in
/// its database. Its tables are drawn in its place, one level up. Only
/// the drawing changes — the node is still there, so a table's qualifier
/// is still `public` and every query, completion and picker label that
/// names it is unchanged. While it is closed, its tables still loading,
/// the row stays, and says so; and a second schema brings the level back.
fn arrange(nodes: &[Node], mark: &dyn Fn(Mark, &Node) -> bool, show_hidden: bool) -> Vec<Placed> {
    fn level(
        nodes: &[Node],
        range: std::ops::Range<usize>,
        mark: &dyn Fn(Mark, &Node) -> bool,
        show_hidden: bool,
        lifted: bool,
        out: &mut Vec<Placed>,
    ) {
        // each child with the end of its subtree
        let mut heads = Vec::new();
        let mut i = range.start;
        while i < range.end {
            let head = i;
            i += 1;
            while i < range.end && nodes[i].depth() > nodes[head].depth() {
                i += 1;
            }
            heads.push((head, i));
        }
        if let [(head, end)] = heads[..]
            && lone_public(&nodes[head])
            // a `public` someone hid keeps its row, so `H` can show it
            // and `-` can put it back
            && !mark(Mark::Hidden, &nodes[head])
        {
            level(nodes, head + 1..end, mark, show_hidden, true, out);
            return;
        }
        let mut blocks: Vec<(bool, Vec<Placed>)> = Vec::new();
        for (head, end) in heads {
            let hidden = mark(Mark::Hidden, &nodes[head]);
            if hidden && !show_hidden {
                continue;
            }
            let favourite = mark(Mark::Favourite, &nodes[head]);
            let mut block = vec![Placed {
                at: head,
                hidden,
                favourite,
                lifted,
            }];
            level(nodes, head + 1..end, mark, show_hidden, false, &mut block);
            blocks.push((favourite, block));
        }
        // stable: favourites first, everything else in tree order
        blocks.sort_by_key(|(favourite, _)| !*favourite);
        out.extend(blocks.into_iter().flat_map(|(_, b)| b));
    }
    let mut out = Vec::with_capacity(nodes.len());
    level(nodes, 0..nodes.len(), mark, show_hidden, false, &mut out);
    out
}

/// The schema row worth leaving out: `public`, open. That it is the only
/// one in its database is the caller's half of the question.
fn lone_public(node: &Node) -> bool {
    matches!(node, Node::Schema { name, expanded: true, .. } if name == "public")
}

/// What the filter matches a node against. A table carries its database,
/// so `dev.users` finds it while the database is collapsed — otherwise a
/// filter can only see what you happened to expand.
fn label(node: &Node) -> String {
    match node {
        Node::Database { name, .. } => name.clone(),
        Node::Schema { database, name, .. } => format!("{database}.{name}"),
        Node::Table {
            qualifier, name, ..
        } => format!("{qualifier}.{name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profiles(names: &[&str]) -> Vec<ProfileRow> {
        names
            .iter()
            .map(|n| ProfileRow {
                name: (*n).to_string(),
                production: false,
                target: String::new(),
                group: None,
            })
            .collect()
    }

    fn with_databases(names: &[&str]) -> Catalog {
        let mut c = Catalog::default();
        c.set_databases(names.iter().map(|n| (*n).to_string()).collect());
        c
    }

    fn built(expanded: &[&str]) -> (Workspace, Vec<ProfileRow>, HashMap<String, Catalog>) {
        let ps = profiles(&["ch-dev", "pg-dev"]);
        let mut cats = HashMap::new();
        cats.insert(
            "ch-dev".to_string(),
            with_databases(&["adit_dev", "system"]),
        );
        cats.insert("pg-dev".to_string(), with_databases(&["public"]));
        let mut w = Workspace::default();
        for e in expanded {
            w.expand(e);
        }
        w.rebuild(&ps, &cats, &Marks::in_memory());
        (w, ps, cats)
    }

    fn shape(w: &Workspace) -> Vec<String> {
        w.rows()
            .iter()
            .map(|r| match r.kind {
                RowKind::Group(ref g) => format!("<{g}>"),
                RowKind::Connection => format!("[{}]", r.profile),
                RowKind::Node(i) => format!("{}:{i}", r.profile),
            })
            .collect()
    }

    /// Every configured profile is a root whether or not it is open —
    /// that is the point: the shape of the workspace is visible.
    #[test]
    fn every_profile_is_a_root_even_unopened() {
        let (w, ..) = built(&[]);
        assert_eq!(shape(&w), ["[ch-dev]", "[pg-dev]"]);
    }

    #[test]
    fn expanding_one_connection_shows_only_its_databases() {
        let (w, ..) = built(&["ch-dev"]);
        assert_eq!(
            shape(&w),
            ["[ch-dev]", "ch-dev:0", "ch-dev:1", "[pg-dev]"],
            "pg-dev's databases must stay collapsed"
        );
    }

    #[test]
    fn two_expanded_connections_keep_their_rows_apart() {
        let (w, ..) = built(&["ch-dev", "pg-dev"]);
        assert_eq!(
            shape(&w),
            ["[ch-dev]", "ch-dev:0", "ch-dev:1", "[pg-dev]", "pg-dev:0"]
        );
    }

    /// A node row points into *its own* connection's catalog. Getting
    /// this wrong would show one engine's tables under another's root,
    /// which is the bug the per-profile catalog exists to prevent.
    #[test]
    fn a_node_row_indexes_its_own_catalogue() {
        let (w, _, cats) = built(&["ch-dev", "pg-dev"]);
        for r in w.rows() {
            if let RowKind::Node(i) = r.kind {
                let cat = &cats[&r.profile];
                assert!(i < cat.nodes.len(), "{} has no node {i}", r.profile);
            }
        }
    }

    /// Filtering across the whole workspace, which is the point of one
    /// tree: a connection stays visible when its children match, or the
    /// matches would have no root to hang from.
    #[test]
    fn a_filter_keeps_the_connection_its_matches_belong_to() {
        let (mut w, ps, cats) = built(&["ch-dev", "pg-dev"]);
        w.filter = Some(Filter::default());
        for c in "public".chars() {
            w.filter.as_mut().unwrap().push(c);
        }
        w.rebuild(&ps, &cats, &Marks::in_memory());

        let rows = shape(&w);
        assert!(rows.contains(&"[pg-dev]".to_string()), "got {rows:?}");
        assert!(rows.contains(&"pg-dev:0".to_string()), "got {rows:?}");
        assert!(
            !rows.contains(&"ch-dev:0".to_string()),
            "adit_dev does not match 'public': {rows:?}"
        );
    }

    #[test]
    fn a_filtered_list_stays_in_tree_order() {
        let (mut w, ps, cats) = built(&["ch-dev", "pg-dev"]);
        w.filter = Some(Filter::default());
        // matches both connections' names loosely
        for c in "d".chars() {
            w.filter.as_mut().unwrap().push(c);
        }
        w.rebuild(&ps, &cats, &Marks::in_memory());
        let rows = shape(&w);
        let ch = rows.iter().position(|r| r == "[ch-dev]");
        let pg = rows.iter().position(|r| r == "[pg-dev]");
        if let (Some(ch), Some(pg)) = (ch, pg) {
            assert!(ch < pg, "connections reordered: {rows:?}");
        }
    }

    /// Three states, because a connection the idle sweep closed reopens
    /// silently and one never opened has not been tried.
    #[test]
    fn idle_is_distinct_from_never_opened() {
        let (mut w, ..) = built(&[]);
        assert_eq!(w.live("ch-dev", false), Live::Unopened);
        assert_eq!(w.live("ch-dev", true), Live::Open);

        w.went_idle("ch-dev");
        assert_eq!(w.live("ch-dev", false), Live::Idle);
        assert_eq!(w.live("pg-dev", false), Live::Unopened);

        w.opened("ch-dev");
        assert_eq!(w.live("ch-dev", true), Live::Open);
        assert_eq!(w.live("ch-dev", false), Live::Unopened);
    }

    /// A cursor past the end holds no row — `G` puts it at `usize::MAX`,
    /// and `j` on the last row one further — so the rebuild brings it back
    /// onto the last one rather than leaving it nowhere.
    #[test]
    fn a_cursor_past_the_end_is_clamped_to_the_last_row() {
        let (mut w, ps, cats) = built(&["ch-dev", "pg-dev"]);
        for past in [usize::MAX, w.len()] {
            w.state.select(Some(past));
            w.rebuild(&ps, &cats, &Marks::in_memory());
            assert_eq!(w.selected(), w.len() - 1, "from {past}");
            assert!(w.row().is_some());
        }
    }

    #[test]
    fn an_empty_workspace_has_no_row_and_does_not_panic() {
        let mut w = Workspace::default();
        w.rebuild(&[], &HashMap::new(), &Marks::in_memory());
        assert_eq!(w.len(), 0);
        assert!(w.row().is_none());
    }
}

//! Working out what the cursor is asking for.
//!
//! Level two of the three the task describes: clause-aware by inspection,
//! no grammar. Look at the tokens around the cursor, find the statement's
//! tables and aliases, and decide whether a table, a column or anything at
//! all belongs here. When the guess fails it degrades to offering
//! everything, which is level one, and is never worse than nothing.
//!
//! Three things make the naive version of this wrong, and all three are
//! handled by sharing `ui::sql`'s lexer rather than scanning the text
//! again:
//!
//! - `WHERE name = 'FROM orders'` is a string, not a clause
//! - `-- FROM orders` is a comment
//! - the cursor *inside* either of those wants no completion at all
//!
//! Aliases are read from the whole statement, not backwards from the
//! cursor. `SELECT o.⎸ FROM orders o` is the ordinary way to write SQL —
//! the FROM is already there and you have gone back to fill in the
//! columns — and a backward scan never sees `o`.

use std::collections::HashSet;

use crate::ui::filter::Filter;
pub use crate::ui::sql::is_keyword;
use crate::ui::sql::{self, Kind, Token};

/// A table, with the database or schema it was qualified by if it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qualified {
    pub database: Option<String>,
    pub table: String,
}

/// What belongs at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    /// directly after `FROM`, `JOIN`, `UPDATE` or `INTO`
    Tables,
    /// after `alias.` or `table.` — only these tables' columns
    ColumnsOf(Vec<Qualified>),
    /// anywhere else: the statement's columns, its tables, and keywords
    Anything { tables: Vec<Qualified> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    pub want: Want,
    /// what has been typed of the word being completed
    pub prefix: String,
    /// char offset where `prefix` starts, so accepting replaces it rather
    /// than appending to it
    pub replace_from: usize,
}

/// Keywords that introduce a table name.
const BEFORE_TABLE: [&str; 4] = ["from", "join", "update", "into"];

/// What the cursor at `cursor` (a char offset) is asking for, or `None`
/// where nothing should be offered.
pub fn context(text: &str, cursor: usize) -> Option<Context> {
    let toks = sql::tokens(text);
    let cursor = cursor.min(text.chars().count());

    if inside_string_or_comment(&toks, cursor) {
        return None;
    }

    // the statement the cursor is in, so a `;` cannot leak one query's
    // aliases into the next
    let stmt = statement(&toks, cursor);

    // the word being completed, if the cursor is sitting at the end of one
    let (prefix, replace_from, word_idx) = partial(&toks, cursor);

    // `alias.` immediately before it?
    if let Some(q) = qualifier(&toks, word_idx, replace_from) {
        // In FROM schema.partial, the schema itself looks like a table to aliases().
        let tables = if after_table_keyword(&toks, stmt, word_idx.and_then(|i| i.checked_sub(2))) {
            resolve(&q, &[])
        } else {
            resolve(&q, &aliases(&toks, stmt))
        };
        return Some(Context {
            want: Want::ColumnsOf(tables),
            prefix,
            replace_from,
        });
    }

    let tables: Vec<Qualified> = aliases(&toks, stmt).into_iter().map(|(_, t)| t).collect();
    let want = if after_table_keyword(&toks, stmt, word_idx) {
        Want::Tables
    } else {
        Want::Anything { tables }
    };
    Some(Context {
        want,
        prefix,
        replace_from,
    })
}

/// A cursor inside a string or a comment is writing prose, not SQL.
fn inside_string_or_comment(toks: &[Token], cursor: usize) -> bool {
    toks.iter().any(|t| {
        if !matches!(t.kind, Kind::Quoted | Kind::Comment) {
            return false;
        }
        if t.start < cursor && cursor < t.end {
            return true;
        }
        // A line comment ends just before its newline, even in the middle of a buffer.
        cursor == t.end && !closed(t)
    })
}

fn closed(t: &Token) -> bool {
    match t.kind {
        Kind::Quoted => {
            let mut c = t.text.chars();
            let open = c.next();
            t.text.chars().count() >= 2 && c.last() == open
        }
        // a line comment is never "closed"; a block comment is
        Kind::Comment => t.text.starts_with("/*") && t.text.ends_with("*/"),
        _ => true,
    }
}

/// Token index range of the statement containing the cursor.
fn statement(toks: &[Token], cursor: usize) -> (usize, usize) {
    let is_semi = |t: &Token| t.kind == Kind::Punct && t.text == ";";
    let start = toks
        .iter()
        .enumerate()
        .filter(|(_, t)| is_semi(t) && t.end <= cursor)
        .map(|(i, _)| i + 1)
        .next_back()
        .unwrap_or(0);
    let end = toks
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, t)| is_semi(t) && t.start >= cursor)
        .map_or(toks.len(), |(i, _)| i);
    (start, end)
}

/// The partially typed word at the cursor: its text, where it starts, and
/// the index of the last token strictly before it.
fn partial(toks: &[Token], cursor: usize) -> (String, usize, Option<usize>) {
    for (i, t) in toks.iter().enumerate() {
        // a word the cursor is inside or at the end of. Keywords count:
        // `SEL⎸` is a half-typed word, not a committed keyword.
        if matches!(t.kind, Kind::Word | Kind::Keyword) && t.start < cursor && cursor <= t.end {
            let taken: String = t.text.chars().take(cursor - t.start).collect();
            return (taken, t.start, i.checked_sub(1));
        }
    }
    let before = toks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.end <= cursor)
        .map(|(i, _)| i)
        .next_back();
    (String::new(), cursor, before)
}

/// The name before a `.` immediately preceding the cursor's word.
fn qualifier(toks: &[Token], word_idx: Option<usize>, replace_from: usize) -> Option<String> {
    let dot = word_idx?;
    let dot_tok = toks.get(dot)?;
    if dot_tok.kind != Kind::Punct || dot_tok.text != "." || dot_tok.end != replace_from {
        return None;
    }
    let name = toks.get(dot.checked_sub(1)?)?;
    name.is_name().then(|| name.name().to_string())
}

/// Tables named in the statement, each with the alias it was given.
///
/// Reads `FROM x`, `FROM db.x`, `FROM x AS a`, `FROM x a`, and the same
/// after `JOIN`, in backticks or double quotes as well as bare — because
/// adit's own autofill writes `` FROM `adit_dev`.`types_mixed` `` and
/// completion failing on the query adit wrote would be a poor start.
fn aliases(toks: &[Token], (from, to): (usize, usize)) -> Vec<(Option<String>, Qualified)> {
    let mut out = Vec::new();
    let mut i = from;
    while i < to {
        let t = &toks[i];
        if t.kind != Kind::Keyword || !BEFORE_TABLE.contains(&t.text.to_ascii_lowercase().as_str())
        {
            i += 1;
            continue;
        }
        i += 1;
        // db.table, or just table
        let Some(first) = toks.get(i).filter(|t| t.is_name() && i < to) else {
            continue;
        };
        let mut qualified = Qualified {
            database: None,
            table: first.name().to_string(),
        };
        i += 1;
        if let (Some(dot), Some(second)) = (toks.get(i), toks.get(i + 1))
            && dot.kind == Kind::Punct
            && dot.text == "."
            && second.is_name()
        {
            qualified.database = Some(qualified.table.clone());
            qualified.table = second.name().to_string();
            i += 2;
        }

        // an optional alias: `AS a`, or a bare name that is not a keyword
        let mut alias = None;
        if let Some(as_tok) = toks.get(i)
            && as_tok.kind == Kind::Keyword
            && as_tok.text.eq_ignore_ascii_case("as")
        {
            i += 1;
        }
        if let Some(a) = toks.get(i).filter(|a| i < to && a.is_name()) {
            // `FROM orders LIMIT 200` — LIMIT is a keyword, not an alias
            if !sql::is_keyword(a.name()) {
                alias = Some(a.name().to_string());
                i += 1;
            }
        }
        out.push((alias, qualified));
    }
    out
}

/// Which of the statement's tables a qualifier refers to.
///
/// Try aliases and table names before treating the qualifier as a schema.
fn resolve(q: &str, found: &[(Option<String>, Qualified)]) -> Vec<Qualified> {
    let by_alias: Vec<Qualified> = found
        .iter()
        .filter(|(a, _)| a.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(q)))
        .map(|(_, t)| t.clone())
        .collect();
    if !by_alias.is_empty() {
        return by_alias;
    }
    let by_name: Vec<Qualified> = found
        .iter()
        .filter(|(_, t)| t.table.eq_ignore_ascii_case(q))
        .map(|(_, t)| t.clone())
        .collect();
    if !by_name.is_empty() {
        return by_name;
    }
    // not a name we know: it may be a database, so leave it to the caller
    vec![Qualified {
        database: Some(q.to_string()),
        table: String::new(),
    }]
}

/// Is the cursor's word the one that follows `FROM`, `JOIN`, `UPDATE` or
/// `INTO`?
fn after_table_keyword(
    toks: &[Token],
    (from, to): (usize, usize),
    word_idx: Option<usize>,
) -> bool {
    let prev = match word_idx {
        Some(i) if i >= from && i < to => &toks[i],
        _ => return false,
    };
    prev.kind == Kind::Keyword && BEFORE_TABLE.contains(&prev.text.to_ascii_lowercase().as_str())
}

/// One thing that can be inserted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub text: String,
    /// shown dimmed beside the name: the table a column came from, or
    /// `keyword`
    pub detail: String,
}

/// Rank candidates against what has been typed, best first.
///
/// The same `nucleo-matcher` the catalog filter uses — two fuzzy
/// implementations in one binary would be silly, and they would disagree
/// about what a good match is.
pub fn rank(prefix: &str, items: Vec<Candidate>) -> Vec<Candidate> {
    if prefix.is_empty() {
        return items;
    }
    ranked_indices(prefix, items.iter().map(|c| c.text.as_str()))
        .into_iter()
        .map(|i| items[i].clone())
        .collect()
}

/// Rank display labels without reconstructing object names from them.
pub fn ranked_indices<'a>(prefix: &str, labels: impl Iterator<Item = &'a str>) -> Vec<usize> {
    let mut f = Filter::default();
    for c in prefix.chars() {
        f.push(c);
    }
    f.apply(labels).into_iter().map(|h| h.index).collect()
}

/// Keywords as candidates, offered last because a keyword is short to
/// type and a column name is not.
pub fn keyword_candidates() -> Vec<Candidate> {
    sql::keywords()
        .iter()
        .map(|k| Candidate {
            text: k.to_uppercase(),
            detail: "keyword".into(),
        })
        .collect()
}

/// The open menu.
pub struct Menu {
    pub items: Vec<Candidate>,
    pub state: ratatui::widgets::ListState,
    /// what the items were ranked against, so a column reply that lands
    /// after the prefix moved on can be ignored
    pub prefix: String,
    /// char offset the accepted text replaces from
    pub replace_from: usize,
    /// tables whose columns were asked for and have not arrived
    pub pending: Vec<Qualified>,
}

impl Menu {
    pub fn new(items: Vec<Candidate>, prefix: String, replace_from: usize) -> Self {
        let mut state = ratatui::widgets::ListState::default();
        if !items.is_empty() {
            state.select(Some(0));
        }
        Self {
            items,
            state,
            prefix,
            replace_from,
            pending: Vec::new(),
        }
    }

    pub fn selected(&self) -> Option<&Candidate> {
        self.items.get(self.state.selected()?)
    }

    pub fn next(&mut self) {
        self.state.select_next();
    }

    pub fn previous(&mut self) {
        self.state.select_previous();
    }
}

/// Tables per database, as the catalog holds them.
pub type Tables = std::collections::HashMap<String, Vec<String>>;
/// Column names per `(database, table)`.
pub type Columns = std::collections::HashMap<(String, String), Vec<String>>;
/// A concrete table: the database it is in, and its name.
pub type Located = (String, String);

/// A failed lookup can be retried. An empty result is a cache hit.
pub async fn column_names(db: &crate::db::Db, key: &Located) -> Option<Vec<String>> {
    db.structure(&key.0, &key.1).await.ok().map(|r| {
        r.rows
            .into_iter()
            .filter_map(|c| c.into_iter().next())
            .collect()
    })
}

/// One connection's column lookups, keyed by (qualifier, relation).
/// A catalog reload can overtake a fetch without closing the connection.
#[derive(Default)]
pub struct Lookup {
    pub columns: Columns,
    pub(super) pending: HashSet<Located>,
    failed: HashSet<Located>,
    pub generation: u64,
}

impl Lookup {
    pub fn clear(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }

    pub fn request(&mut self, key: &Located, explicit: bool) -> bool {
        if explicit {
            self.failed.remove(key);
        }
        !self.failed.contains(key) && self.pending.insert(key.clone())
    }

    pub fn finish(&mut self, generation: u64, key: Located, names: Option<Vec<String>>) -> bool {
        if generation != self.generation || !self.pending.remove(&key) {
            return false;
        }
        if let Some(names) = names {
            self.columns.insert(key, names);
        } else {
            self.failed.insert(key);
        }
        true
    }
}

/// Which concrete `(database, table)` pairs a reference names.
///
/// The rule, written down rather than left to emerge: a qualified name is
/// taken as given; an unqualified one is looked up across every database
/// the catalog has loaded, and *all* matches are returned. Offering
/// `orders` from two databases is a keystroke; offering neither is the
/// feature not working.
pub fn locate(q: &Qualified, tables: &Tables) -> Vec<Located> {
    if let Some(db) = &q.database {
        if q.table.is_empty() {
            // a bare qualifier that matched no alias — treat it as a
            // database name and offer everything in it
            return tables
                .get(db)
                .into_iter()
                .flatten()
                .map(|t| (db.clone(), t.clone()))
                .collect();
        }
        return vec![(db.clone(), q.table.clone())];
    }
    tables
        .iter()
        .filter(|(_, ts)| ts.iter().any(|t| t.eq_ignore_ascii_case(&q.table)))
        .map(|(db, _)| (db.clone(), q.table.clone()))
        .collect()
}

/// Everything that could be inserted here, plus the tables whose columns
/// are not cached yet and must be fetched.
pub fn candidates(
    want: &Want,
    tables: &Tables,
    columns: &Columns,
) -> (Vec<Candidate>, Vec<Located>) {
    let mut out = Vec::new();
    let mut missing = Vec::new();

    let push_columns = |q: &Qualified, out: &mut Vec<Candidate>, missing: &mut Vec<_>| {
        for (db, table) in locate(q, tables) {
            match columns.get(&(db.clone(), table.clone())) {
                Some(cols) => out.extend(cols.iter().map(|c| Candidate {
                    text: c.clone(),
                    detail: table.clone(),
                })),
                None => missing.push((db, table)),
            }
        }
    };

    match want {
        Want::Tables => out.extend(table_candidates(tables)),
        Want::ColumnsOf(qs) => {
            for q in qs {
                if q.table.is_empty() {
                    // A bare schema offers table names, without fetching every table's columns.
                    out.extend(
                        locate(q, tables)
                            .into_iter()
                            .map(|(detail, text)| Candidate { text, detail }),
                    );
                } else {
                    push_columns(q, &mut out, &mut missing);
                }
            }
        }
        Want::Anything { tables: qs } => {
            for q in qs {
                push_columns(q, &mut out, &mut missing);
            }
            out.extend(table_candidates(tables));
            out.extend(keyword_candidates());
        }
    }

    // a column offered twice because two databases hold the same table is
    // noise, not information
    out.dedup_by(|a, b| a.text == b.text && a.detail == b.detail);
    (out, missing)
}

fn table_candidates(tables: &std::collections::HashMap<String, Vec<String>>) -> Vec<Candidate> {
    let mut names: Vec<(&String, &String)> = tables
        .iter()
        .flat_map(|(db, ts)| ts.iter().map(move |t| (db, t)))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|(db, t)| Candidate {
            text: t.clone(),
            detail: db.clone(),
        })
        .collect()
}

/// Char offset of a row/column position in `text`.
///
/// edtui addresses the cursor by row and column; everything here works in
/// char offsets, and the two have to be converted somewhere rather than
/// everywhere.
pub fn offset_of(text: &str, row: usize, col: usize) -> usize {
    let mut off = 0;
    for (i, line) in text.split('\n').enumerate() {
        if i == row {
            return off + col.min(line.chars().count());
        }
        off += line.chars().count() + 1;
    }
    text.chars().count()
}

/// The inverse: row and column of a char offset.
pub fn position_of(text: &str, offset: usize) -> (usize, usize) {
    let mut seen = 0;
    for (row, line) in text.split('\n').enumerate() {
        let len = line.chars().count();
        if offset <= seen + len {
            return (row, offset - seen);
        }
        seen += len + 1;
    }
    let row = text.split('\n').count().saturating_sub(1);
    (
        row,
        text.split('\n')
            .next_back()
            .map_or(0, |l| l.chars().count()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `⎸` marks the cursor; it is removed before parsing.
    fn at(text: &str) -> Option<Context> {
        let cursor = text.chars().position(|c| c == '⎸').expect("no cursor mark");
        let clean: String = text.chars().filter(|c| *c != '⎸').collect();
        context(&clean, cursor)
    }

    fn tables_of(c: &Context) -> Vec<String> {
        match &c.want {
            Want::ColumnsOf(t) | Want::Anything { tables: t } => {
                t.iter().map(|q| q.table.clone()).collect()
            }
            Want::Tables => vec![],
        }
    }

    /// The case the whole feature exists for, and the one a backward scan
    /// gets wrong: the FROM is already written and you have gone back.
    #[test]
    fn an_alias_is_resolved_from_later_in_the_statement() {
        let c = at("SELECT o.⎸ FROM orders o").expect("a context");
        assert_eq!(tables_of(&c), ["orders"]);
        assert_eq!(c.prefix, "");
    }

    #[test]
    fn an_alias_works_with_as_and_without() {
        for sql in ["SELECT u.⎸ FROM users AS u", "SELECT u.⎸ FROM users u"] {
            let c = at(sql).expect("a context");
            assert_eq!(tables_of(&c), ["users"], "{sql}");
        }
    }

    /// adit's own autofill writes this. Completion failing on the query
    /// adit wrote for you would be a poor first impression.
    #[test]
    fn a_backtick_qualified_table_is_read() {
        let c = at("SELECT t.⎸ FROM `adit_dev`.`types_mixed` t").expect("a context");
        match &c.want {
            Want::ColumnsOf(q) => {
                assert_eq!(q[0].table, "types_mixed");
                assert_eq!(q[0].database.as_deref(), Some("adit_dev"));
            }
            other => panic!("expected columns, got {other:?}"),
        }
    }

    #[test]
    fn double_quoted_identifiers_work_too() {
        let c = at(r#"SELECT x.⎸ FROM "public"."orders" x"#).expect("a context");
        match &c.want {
            Want::ColumnsOf(q) => assert_eq!(q[0].table, "orders"),
            other => panic!("expected columns, got {other:?}"),
        }
    }

    /// `FROM orders LIMIT 200` has no alias. Taking `LIMIT` as one would
    /// make `LIMIT.` offer columns and lose the real table.
    #[test]
    fn a_keyword_is_never_an_alias() {
        let c = at("SELECT * FROM orders LIMIT 200 ⎸").expect("a context");
        assert_eq!(tables_of(&c), ["orders"]);
        let c = at("SELECT orders.⎸ FROM orders LIMIT 200").expect("a context");
        assert_eq!(tables_of(&c), ["orders"]);
    }

    #[test]
    fn after_from_it_wants_tables() {
        let c = at("SELECT * FROM ⎸").expect("a context");
        assert_eq!(c.want, Want::Tables);
        let c = at("SELECT * FROM ord⎸").expect("a context");
        assert_eq!(c.want, Want::Tables);
        assert_eq!(c.prefix, "ord");
    }

    #[test]
    fn join_introduces_a_table_too() {
        let c = at("SELECT * FROM a x JOIN b y ON y.⎸").expect("a context");
        assert_eq!(tables_of(&c), ["b"]);
    }

    /// A semicolon ends a statement, so the previous one's aliases must
    /// not leak into the next.
    #[test]
    fn a_previous_statement_does_not_leak_its_aliases() {
        let c = at("SELECT * FROM a x; SELECT x.⎸").expect("a context");
        // `x` is unknown here, so it is treated as a database rather than
        // silently resolving to the other statement's table
        match &c.want {
            Want::ColumnsOf(q) => assert_eq!(q[0].table, "", "leaked: {q:?}"),
            other => panic!("expected columns, got {other:?}"),
        }
    }

    #[test]
    fn the_from_may_be_on_another_line() {
        let c = at("SELECT o.⎸\n  , 1\nFROM orders o\nWHERE 1=1").expect("a context");
        assert_eq!(tables_of(&c), ["orders"]);
    }

    /// Strings and comments are prose. A `FROM` inside one is not a
    /// clause, and the cursor inside one wants nothing at all.
    #[test]
    fn strings_and_comments_are_not_sql() {
        assert_eq!(at("SELECT 'abc⎸'"), None, "inside a string");
        assert_eq!(at("-- a comment ⎸"), None, "inside a line comment");
        assert_eq!(at("/* block ⎸ */ SELECT 1"), None, "inside a block comment");

        // and a FROM inside a string introduces no table
        let c = at("SELECT * WHERE name = 'FROM orders' AND ⎸").expect("a context");
        assert_eq!(tables_of(&c), Vec::<String>::new());
    }

    #[test]
    fn a_comment_does_not_introduce_a_table() {
        let c = at("-- FROM secret\nSELECT * FROM real r WHERE ⎸").expect("a context");
        assert_eq!(tables_of(&c), ["real"]);
    }

    /// The cursor is a char column, not a byte offset. A non-ASCII
    /// identifier earlier in the line makes the two disagree.
    #[test]
    fn the_cursor_is_counted_in_characters() {
        let c = at("SELECT 'приветствие', o.⎸ FROM orders o").expect("a context");
        assert_eq!(tables_of(&c), ["orders"]);
        assert_eq!(c.prefix, "");
    }

    #[test]
    fn a_partial_word_is_the_prefix_and_is_replaced() {
        let c = at("SELECT o.am⎸ FROM orders o").expect("a context");
        assert_eq!(c.prefix, "am");
        // replacing from there rather than appending to it
        assert_eq!(c.replace_from, "SELECT o.".chars().count());
    }

    #[test]
    fn several_tables_are_all_offered_when_nothing_is_qualified() {
        let c = at("SELECT ⎸ FROM a x JOIN b y ON 1=1").expect("a context");
        assert_eq!(tables_of(&c), ["a", "b"]);
    }

    #[test]
    fn an_empty_buffer_asks_for_nothing_in_particular() {
        let c = at("⎸").expect("a context");
        assert_eq!(c.prefix, "");
        assert!(matches!(c.want, Want::Anything { .. }));
    }

    /// With nothing typed, everything comes back in the order given —
    /// declaration order for columns, which is what a reader expects.
    #[test]
    fn an_empty_prefix_keeps_the_given_order() {
        let items: Vec<Candidate> = ["id", "name", "amount"]
            .iter()
            .map(|t| Candidate {
                text: (*t).to_string(),
                detail: "orders".into(),
            })
            .collect();
        let got: Vec<String> = rank("", items).into_iter().map(|c| c.text).collect();
        assert_eq!(got, ["id", "name", "amount"]);
    }

    #[test]
    fn ranking_prefers_the_better_match() {
        let items: Vec<Candidate> = ["created_at", "company", "id"]
            .iter()
            .map(|t| Candidate {
                text: (*t).to_string(),
                detail: String::new(),
            })
            .collect();
        let got: Vec<String> = rank("co", items).into_iter().map(|c| c.text).collect();
        assert_eq!(got.first().map(String::as_str), Some("company"));
        assert!(!got.contains(&"id".to_string()), "id does not match 'co'");
    }

    fn map(pairs: &[(&str, &[&str])]) -> std::collections::HashMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(db, ts)| {
                (
                    (*db).to_string(),
                    ts.iter().map(|t| (*t).to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn a_qualified_name_is_taken_as_given() {
        let t = map(&[("adit_dev", &["orders"]), ("other", &["orders"])]);
        let q = Qualified {
            database: Some("adit_dev".into()),
            table: "orders".into(),
        };
        assert_eq!(
            locate(&q, &t),
            [("adit_dev".to_string(), "orders".to_string())]
        );
    }

    /// Two databases holding the same table name: offer both rather than
    /// guessing, which costs a keystroke instead of the feature.
    #[test]
    fn an_unqualified_name_is_looked_up_everywhere() {
        let t = map(&[("a", &["orders"]), ("b", &["orders"]), ("c", &["users"])]);
        let q = Qualified {
            database: None,
            table: "orders".into(),
        };
        let mut got = locate(&q, &t);
        got.sort();
        assert_eq!(
            got,
            [
                ("a".to_string(), "orders".to_string()),
                ("b".to_string(), "orders".to_string())
            ]
        );
    }

    /// Columns that are not cached are reported as needed rather than
    /// fetched here — nothing in this module may touch the network.
    #[test]
    fn missing_columns_are_reported_not_fetched() {
        let t = map(&[("db", &["orders"])]);
        let mut cols = std::collections::HashMap::new();
        let want = Want::ColumnsOf(vec![Qualified {
            database: Some("db".into()),
            table: "orders".into(),
        }]);

        let (items, missing) = candidates(&want, &t, &cols);
        assert!(
            items.is_empty(),
            "nothing is cached, so {items:?} came from where?"
        );
        assert_eq!(missing, [("db".to_string(), "orders".to_string())]);

        cols.insert(
            ("db".to_string(), "orders".to_string()),
            vec!["id".to_string(), "amount".to_string()],
        );
        let (items, missing) = candidates(&want, &t, &cols);
        assert!(
            missing.is_empty(),
            "still asking for {missing:?} after caching them"
        );
        assert_eq!(
            items.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            ["id", "amount"]
        );
    }

    #[test]
    fn a_schema_prefix_suggests_only_its_tables_without_column_requests() {
        let tables = map(&[("sales", &["orders"]), ("support", &["tickets"])]);
        for sql in ["select * from sales.or⎸", "select * from a join sales.⎸"] {
            let ctx = at(sql).expect("context");
            let (items, missing) = candidates(&ctx.want, &tables, &Columns::new());
            assert!(missing.is_empty(), "unexpected column lookups: {missing:?}");
            assert_eq!(
                items,
                [Candidate {
                    text: "orders".into(),
                    detail: "sales".into()
                }]
            );
        }
        assert!(at("-- comment⎸\nselect 1").is_none());
    }

    #[test]
    fn after_from_only_tables_are_offered() {
        let t = map(&[("db", &["orders", "users"])]);
        let (items, _) = candidates(&Want::Tables, &t, &std::collections::HashMap::new());
        let texts: Vec<&str> = items.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["orders", "users"]);
        assert!(!texts.contains(&"SELECT"), "no keywords after FROM");
    }

    #[test]
    fn offsets_and_positions_round_trip() {
        let text = "SELECT o.x\nFROM orders o\nWHERE 1=1";
        for off in 0..=text.chars().count() {
            let (r, c) = position_of(text, off);
            assert_eq!(offset_of(text, r, c), off, "offset {off} -> ({r},{c})");
        }
    }

    /// Non-ASCII earlier in the line must not shift the conversion.
    #[test]
    fn offsets_count_characters_not_bytes() {
        let text = "SELECT 'привет', o.x\nFROM orders o";
        // line 1 starts at F regardless of the Cyrillic on line 0
        let off = offset_of(text, 1, 0);
        assert_eq!(text.chars().nth(off), Some('F'), "landed on the wrong char");
        // and a byte-based conversion would have been 12 chars further on
        assert_eq!(off, text.chars().take_while(|c| *c != '\n').count() + 1);
    }
}

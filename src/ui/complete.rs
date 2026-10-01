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

use crate::ui::filter::Filter;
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
    let end = text.chars().count();
    let cursor = cursor.min(end);

    if inside_string_or_comment(&toks, cursor, end) {
        return None;
    }

    // the statement the cursor is in, so a `;` cannot leak one query's
    // aliases into the next
    let stmt = statement(&toks, cursor);

    // the word being completed, if the cursor is sitting at the end of one
    let (prefix, replace_from, word_idx) = partial(&toks, cursor);

    // `alias.` immediately before it?
    if let Some(q) = qualifier(&toks, word_idx, replace_from) {
        let tables = resolve(&q, &aliases(&toks, stmt));
        return Some(Context {
            want: Want::ColumnsOf(tables),
            prefix,
            replace_from,
        });
    }

    let tables: Vec<Qualified> = aliases(&toks, stmt).into_iter().map(|(_, t)| t).collect();
    let want = if after_table_keyword(&toks, stmt, word_idx, cursor) {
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
fn inside_string_or_comment(toks: &[Token], cursor: usize, end: usize) -> bool {
    toks.iter().any(|t| {
        if !matches!(t.kind, Kind::Quoted | Kind::Comment) {
            return false;
        }
        if t.start < cursor && cursor < t.end {
            return true;
        }
        // an unterminated string or a line comment runs to the end of the
        // buffer, so sitting at its end is still inside it
        cursor == t.end && t.end == end && !closed(t)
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
        Kind::Comment => t.text.ends_with("*/"),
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
/// An alias first, then a table name, then nothing — in which case every
/// table in the statement is offered rather than none, since a wrong
/// suggestion costs a keystroke and a missing one costs the feature.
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
    cursor: usize,
) -> bool {
    let prev = match word_idx {
        Some(i) if i >= from && i < to => &toks[i],
        _ => return false,
    };
    let _ = cursor;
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
    let mut f = Filter::default();
    for c in prefix.chars() {
        f.push(c);
    }
    let hits = f.apply(items.iter().map(|c| c.text.as_str()));
    hits.into_iter().map(|h| items[h.index].clone()).collect()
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
}

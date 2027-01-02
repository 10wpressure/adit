//! `adit query --batch`: several statements, one secret, one connection.
//!
//! Every `adit query` resolves the profile's password and connects afresh,
//! which on a real stack is a GPG decrypt, a TLS handshake and a round trip
//! per statement — paid again for every one an agent runs. A stream over a
//! pipe would fix that for a program that can hold a pipe open, but an
//! agent runs one shell command per call and cannot. Several statements in
//! one call is what it can use: the secret runs once, the connection opens
//! once, and every statement gets its own answer.
//!
//! ## Where a statement ends
//!
//! At a `;` that is not inside a string, a quoted name, a comment or a
//! Postgres dollar-quoted body — and those rules differ by engine, which
//! is why this is not the highlighter's lexer. A split in the wrong place
//! runs half a statement, so the rules are each engine's own:
//!
//! - `'…'` everywhere, `''` doubling a quote; a backslash escapes on MySQL
//!   and `ClickHouse`, and on Postgres only in an `E'…'` string
//! - `"…"` and `` `…` `` quoted names (and strings, on MySQL), and `[…]`
//!   names on SQLite, which end at the first `]`
//! - `-- …` comments everywhere, though on MySQL only before whitespace:
//!   there `2--1` is two minus minus one
//! - `# …` comments on MySQL, and on `ClickHouse` before a space or `!`
//! - `/* … */` comments everywhere, nesting on Postgres and `ClickHouse`;
//!   on MySQL a `/*! … */` or `/*!NNNNN … */` one is code, which the server
//!   runs, and is lexed as code, so a `;` inside it splits as the `mysql`
//!   client splits it. MariaDB's `/*M! … */` stays a comment, as MySQL
//!   reads it: on a MariaDB server, a statement in one is not sent
//! - `$tag$ … $tag$` bodies on Postgres
//!
//!
//! ## Bodies
//!
//! A body whose `;` are bare is no lexer's to see, and splitting one runs
//! its insides as statements of their own: a `DELETE` meant for a trigger
//! runs once, now. So on top of the lexer, keywords, as each engine's own
//! client counts them:
//!
//! - SQLite, as `sqlite3_complete` (which the `sqlite3` shell uses): after
//!   `[EXPLAIN …] CREATE [TEMP|TEMPORARY] TRIGGER`, a `;` ends the
//!   statement only straight after `END`, and that `END` only straight
//!   after a `;` — so a `CASE … END` inside the body ends nothing.
//! - Postgres, as psql: a `;` inside parentheses ends nothing, and in a
//!   `CREATE [OR REPLACE] FUNCTION|PROCEDURE`, `BEGIN` opens a level that
//!   `END` closes (`CASE` too, once inside one), and a `;` ends the
//!   statement only outside all of them. A plain `BEGIN; …; END;`
//!   transaction is three statements still.
//! - MySQL, which no client counts: the `mysql` client needs `DELIMITER`
//!   for a stored program. In a `CREATE PROCEDURE`, `FUNCTION`, `TRIGGER`
//!   or `EVENT`, an `ALTER EVENT`, or a MariaDB top-level compound statement,
//!   each compound statement — `BEGIN`,
//!   `CASE`, `IF`, `LOOP`, `WHILE`, `REPEAT` — opens what its own `END`
//!   closes, and a `;` ends the statement only outside all of them. The
//!   text does not always say which a word is, so:
//!   - an `END` followed by `IF`, `CASE` & co. closes that; a bare one
//!     closes a block when it starts a statement, a `CASE` expression when
//!     one is open, and is otherwise a name (`SELECT 1 AS end` runs in a
//!     body); `BEGIN` after `AS`, a comma and the like is a name too
//!   - `IF(` is the function unless it starts a statement, `IF EXISTS`
//!     after `TABLE` & co. is no `IF`, and `REPEAT(` is the function
//!   - a `THEN` or `ELSE` belongs to an open `IF` or `CASE`, `ELSEIF` to
//!     an `IF`, `UNTIL` to a `REPEAT`
//!
//!   MariaDB may start with `IF`, `CASE`, `LOOP`, `WHILE`, `REPEAT`, or
//!   `BEGIN NOT ATOMIC`; a plain `BEGIN` is still a transaction.
//!
//!   A count that goes wrong — something closed that was not open, a
//!   `THEN` that belongs to nothing — may have split inside the body, so
//!   a program miscounted and followed by more is refused whole; see
//!   `unsplittable`. Measured against the server by `--query-check`.

use crate::config::Backend;
use std::ops::Range;

/// The statements in `sql`, trimmed, without empty ones — so a trailing
/// `;` or a comment on its own does not count as one.
pub fn split(sql: &str, backend: Backend) -> Vec<String> {
    segments(sql, backend)
        .0
        .into_iter()
        .map(|p| sql[p.span].trim().to_owned())
        .collect()
}

/// Why `sql` cannot be split safely, before any of it runs: a MySQL stored
/// program whose body adit miscounted, followed by more. That more may be
/// its own body, cut off at an inner `;`, and sent alone it runs now.
///
/// Fail-closed on purpose: the count goes wrong where the text cannot say
/// what a word is, as in `IF (a) THEN` at the very start of a body, which
/// reads as the function `IF(…)` — and refused, nothing runs. A count that
/// goes wrong the other way, a level opened that never closes, splits
/// nowhere: the rest of the text is one statement, which the server
/// refuses whole.
pub fn unsplittable(sql: &str, backend: Backend) -> Option<String> {
    let (pieces, _) = segments(sql, backend);
    let (_, before_last) = pieces.split_last()?;
    before_last.iter().find(|p| p.miscounted).map(|p| {
        let head: String = sql[p.span.clone()].trim().chars().take(60).collect();
        format!(
            "`{head}…` is a compound statement whose body adit cannot match up (an END or \
             THEN where none belongs, as adit reads it), so it cannot tell where the body \
             ends, and none of this was run. Wrapped in BEGIN … END, its end can be found"
        )
    })
}

struct Piece {
    /// Byte positions in the original SQL, excluding the terminating semicolon.
    span: Range<usize>,
    code_start: usize,
    /// see `unsplittable`
    miscounted: bool,
}

/// One statement from a complete buffer. A selected range must contain the
/// whole statement, so SQL inside a stored program cannot run on its own.
/// Positions are UTF-8 byte offsets.
pub fn at_cursor(
    sql: &str,
    backend: Backend,
    cursor: usize,
    selection: Option<Range<usize>>,
) -> Result<Option<&str>, &'static str> {
    if !sql.is_char_boundary(cursor)
        || selection
            .as_ref()
            .is_some_and(|range| sql.get(range.clone()).is_none())
    {
        return Err("invalid SQL editor position");
    }
    let (pieces, split_in_comment) = segments(sql, backend);
    if split_in_comment
        || pieces.iter().any(|p| {
            p.miscounted
                || backend == Backend::MySql
                    && sql[p.code_start..p.span.end]
                        .split_ascii_whitespace()
                        .next()
                        .is_some_and(|word| word.eq_ignore_ascii_case("delimiter"))
        })
    {
        return Err("cannot identify statement boundaries in this buffer");
    }

    let Some(selection) = selection else {
        let piece = pieces
            .iter()
            .find(|p| cursor <= p.span.end)
            .or(pieces.last());
        return Ok(piece.map(|p| sql[p.span.clone()].trim()));
    };

    let selected = &sql[selection.clone()];
    let start = selection.end - selected.trim_start().len();
    let end = selection.start + selected.trim_end().len();
    if start >= end {
        return Ok(None);
    }
    let mut matching = pieces
        .iter()
        .filter(|p| p.code_start < end && start < p.span.end);
    let Some(piece) = matching.next() else {
        return Ok(None);
    };
    let statement = &sql[piece.span.clone()];
    let statement_start = piece.span.end - statement.trim_start().len();
    let statement_end = piece.span.start + statement.trim_end().len();
    let includes_semicolon =
        sql.as_bytes().get(piece.span.end) == Some(&b';') && end == piece.span.end + 1;
    if matching.next().is_some()
        || (start != statement_start && start != piece.code_start)
        || (end != statement_end && !includes_semicolon)
    {
        return Err("select one complete SQL statement");
    }
    Ok(Some(&sql[start..statement_end]))
}

fn segments(sql: &str, backend: Backend) -> (Vec<Piece>, bool) {
    let mysql = backend == Backend::MySql;
    let dollar = backend == Backend::Postgres;
    let nesting = matches!(backend, Backend::Postgres | Backend::ClickHouse);
    let (offsets, c): (Vec<usize>, Vec<char>) = sql.char_indices().unzip();
    let byte = |i| offsets.get(i).copied().unwrap_or(sql.len());
    let mut keys = Keywords::new(backend);
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    // whether this segment has anything but whitespace and comments, so a
    // trailing `;` or a comment on its own is not sent as a statement
    let mut code_start = None;
    // inside a MySQL `/*! … */`, whose `*/` closes it and is not an operator
    let mut versioned = false;
    // The batch splitter keeps its mysql-client semantics. The cursor action
    // refuses buffers where splitting can expose part of an executable comment.
    let mut ambiguous_comment = false;
    let piece = |from, to, code_start, keys: &mut Keywords| Piece {
        span: byte(from)..byte(to),
        code_start: byte(code_start),
        miscounted: keys.take_miscounted(),
    };
    while i < c.len() {
        let token_start = i;
        match c[i] {
            '-' if c.get(i + 1) == Some(&'-')
                && (!mysql
                    || c.get(i + 2)
                        .is_none_or(|n| n.is_whitespace() || n.is_control())) =>
            {
                i = line_end(&c, i);
            }
            '#' if mysql => i = line_end(&c, i),
            '#' if backend == Backend::ClickHouse && matches!(c.get(i + 1), Some(' ' | '!')) => {
                i = line_end(&c, i);
            }
            '/' if mysql && c.get(i + 1) == Some(&'*') && c.get(i + 2) == Some(&'!') => {
                // the version, if any, is digits straight after the `!`
                i += 3;
                while c.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
                versioned = true;
                code_start.get_or_insert(token_start);
            }
            '*' if versioned && c.get(i + 1) == Some(&'/') => {
                i += 2;
                versioned = false;
            }
            '/' if c.get(i + 1) == Some(&'*') => {
                ambiguous_comment |= mysql && c[i..].starts_with(&['/', '*', 'M', '!']);
                i = comment_end(&c, i, nesting);
            }
            '[' if backend == Backend::Sqlite => {
                i = c[i..]
                    .iter()
                    .position(|&n| n == ']')
                    .map_or(c.len(), |j| i + j + 1);
                keys.other('[');
                code_start.get_or_insert(token_start);
            }
            q @ ('\'' | '"' | '`') => {
                i = quoted_end(&c, i, q, backend);
                keys.other(q);
                code_start.get_or_insert(token_start);
            }
            '$' if dollar => {
                i = dollar_end(&c, i);
                keys.other('$');
                code_start.get_or_insert(token_start);
            }
            ';' => {
                let ends = keys.semicolon();
                i += 1;
                if ends {
                    ambiguous_comment |= versioned;
                    if let Some(first) = code_start.take() {
                        out.push(piece(start, i - 1, first, &mut keys));
                    }
                    start = i;
                }
            }
            ch if ch.is_alphabetic() || ch == '_' => {
                let from = i;
                while i < c.len() && is_word(c[i]) {
                    i += 1;
                }
                // `E'…'`, `X'…'`, `B'…'`: a literal's prefix, not a word
                if i - from == 1 && c.get(i) == Some(&'\'') {
                    keys.other(ch);
                } else {
                    keys.word(&c[from..i].iter().collect::<String>());
                }
                code_start.get_or_insert(token_start);
            }
            ch => {
                if !ch.is_whitespace() {
                    keys.other(ch);
                    code_start.get_or_insert(token_start);
                }
                i += 1;
            }
        }
    }
    if let Some(first) = code_start {
        out.push(piece(start, c.len(), first, &mut keys));
    }
    (out, ambiguous_comment || versioned)
}

/// What may follow the first letter of a word. `$` is in it on Postgres
/// and SQLite alike, so `a$b$` is a name and not a dollar quote opening.
fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

/// The keyword half of the split; see the module doc. It sees each word,
/// each other token (quoted ones as their opening quote), and each `;`,
/// and says whether that `;` ends the statement.
enum Keywords {
    Sqlite(Lite),
    Postgres(Pg),
    MySql(My),
    None,
}

impl Keywords {
    fn new(backend: Backend) -> Self {
        match backend {
            Backend::Sqlite => Keywords::Sqlite(Lite::Start),
            Backend::Postgres => Keywords::Postgres(Pg::default()),
            Backend::MySql => Keywords::MySql(My::default()),
            Backend::ClickHouse | Backend::Redis => Keywords::None,
        }
    }

    fn word(&mut self, w: &str) {
        let w = w.to_ascii_lowercase();
        match self {
            Keywords::Sqlite(s) => {
                *s = s.step(match w.as_str() {
                    "explain" => Tok::Explain,
                    "create" => Tok::Create,
                    "temp" | "temporary" => Tok::Temp,
                    "trigger" => Tok::Trigger,
                    "end" => Tok::End,
                    _ => Tok::Other,
                });
            }
            Keywords::Postgres(p) => p.word(&w),
            Keywords::MySql(m) => m.word(&w),
            Keywords::None => {}
        }
    }

    fn other(&mut self, ch: char) {
        match self {
            Keywords::Sqlite(s) => *s = s.step(Tok::Other),
            Keywords::Postgres(p) if ch == '(' => p.parens += 1,
            Keywords::Postgres(p) if ch == ')' => p.parens = p.parens.saturating_sub(1),
            Keywords::MySql(m) => m.other(ch),
            Keywords::Postgres(_) | Keywords::None => {}
        }
    }

    /// Whether this `;` ends the statement; if it does, the next one
    /// starts from nothing.
    fn semicolon(&mut self) -> bool {
        match self {
            Keywords::Sqlite(s) => {
                *s = s.step(Tok::Semi);
                *s == Lite::Start
            }
            Keywords::Postgres(p) => {
                let ends = p.parens == 0 && p.begins == 0;
                if ends {
                    *p = Pg::default();
                }
                ends
            }
            // the piece that ends here takes the state, and with it any
            // miscount, through `take_miscounted`
            Keywords::MySql(m) => m.semicolon(),
            Keywords::None => true,
        }
    }

    /// Whether the statement just ended was a MySQL stored program whose
    /// body adit miscounted, starting the next one afresh.
    fn take_miscounted(&mut self) -> bool {
        match self {
            Keywords::MySql(m) => matches!(std::mem::take(m), My::Program(b) if b.miscounted),
            _ => false,
        }
    }
}
/// `sqlite3_complete`'s states, after `tokenize.c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lite {
    /// nothing yet, or just past a statement's end
    Start,
    /// in a statement that is no trigger
    Normal,
    /// after `EXPLAIN`, which a `CREATE TRIGGER` may follow
    Explain,
    /// after `CREATE`, and any `TEMP`
    Create,
    /// in a trigger's body
    Trigger,
    /// in a trigger's body, just past a `;`
    Semi,
    /// in a trigger's body, past `; END`
    End,
}

/// What `sqlite3_complete` tells apart. Whitespace and comments are none
/// of them; they change nothing.
#[derive(Debug, Clone, Copy)]
enum Tok {
    Semi,
    Other,
    Explain,
    Create,
    Temp,
    Trigger,
    End,
}

impl Lite {
    /// `trans[][]` in `sqlite3_complete`, row by row.
    fn step(self, t: Tok) -> Lite {
        use Lite::{Create, End, Explain, Normal, Semi, Start, Trigger};
        match (self, t) {
            (Trigger | Semi, Tok::Semi) => Semi,
            (End, Tok::Semi) => Start,
            (Semi, Tok::End) => End,
            (Trigger | Semi | End, _) | (Create, Tok::Trigger) => Trigger,
            (_, Tok::Semi) => Start,
            (Start | Explain, Tok::Create) | (Create, Tok::Temp) => Create,
            (Start, Tok::Explain) | (Explain, Tok::Other) => Explain,
            _ => Normal,
        }
    }
}

/// psql's count, after `psqlscan.l`: the first words of the statement,
/// and how deep in parentheses and `BEGIN`s a `;` is.
#[derive(Debug, Default)]
struct Pg {
    /// the first letter of each of the first four words, where that word
    /// is `create`, `function`, `procedure`, `or` or `replace`
    first: [u8; 4],
    words: usize,
    begins: usize,
    parens: usize,
}

impl Pg {
    fn word(&mut self, w: &str) {
        if self.words < self.first.len()
            && matches!(w, "create" | "function" | "procedure" | "or" | "replace")
        {
            self.first[self.words] = w.as_bytes()[0];
        }
        self.words += 1;
        let f = self.first;
        let routine = f[0] == b'c'
            && (matches!(f[1], b'f' | b'p') || (f[1..3] == *b"or" && matches!(f[3], b'f' | b'p')));
        if !routine || self.parens > 0 {
            return;
        }
        match w {
            "begin" => self.begins += 1,
            // `CASE` ends with `END` too, which matters only inside a body
            "case" if self.begins > 0 => self.begins += 1,
            "end" if self.begins > 0 => self.begins -= 1,
            _ => {}
        }
    }
}

/// A MySQL statement, far enough to know whether it has a compound body,
/// and inside one, how deep a `;` is. See the module doc.
#[derive(Debug, Default)]
enum My {
    /// no word yet
    #[default]
    Start,
    /// A transaction, unless `NOT ATOMIC` follows.
    Begin,
    BeginNot,
    /// after `CREATE`, before the word saying what it creates; `DEFINER`
    /// and its user come in here
    Create,
    /// after `ALTER`, likewise: only `ALTER EVENT` carries a body
    Alter,
    /// anything else
    Other,
    Program(Body),
}

/// What a compound statement in a stored program was opened with, which
/// is what may close it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened {
    Begin,
    /// `CASE` starting a statement, closed by `END CASE`
    CaseStatement,
    /// `CASE` inside an expression, closed by a bare `END`
    CaseExpression,
    If,
    Loop,
    While,
    Repeat,
}

/// The word after `END` that says what it closes, when it says.
fn closes(w: &str) -> Option<Opened> {
    Some(match w {
        "if" => Opened::If,
        "loop" => Opened::Loop,
        "while" => Opened::While,
        "repeat" => Opened::Repeat,
        "case" => Opened::CaseStatement,
        _ => return None,
    })
}

/// A word that, before `IF`, makes it `IF [NOT] EXISTS`: `DROP TABLE IF
/// EXISTS` is a statement a body may hold, and opens nothing.
fn names_an_object(w: &str) -> bool {
    matches!(
        w,
        "table"
            | "view"
            | "procedure"
            | "function"
            | "trigger"
            | "event"
            | "database"
            | "schema"
            | "index"
            | "user"
            | "role"
            | "server"
            | "tablespace"
            | "column"
            | "partition"
            | "sequence"
    )
}

/// A word whose meaning waits on the token after it.
#[derive(Debug, Clone, Copy)]
enum Pending {
    /// `END`, and whether it started a statement
    End { at_start: bool },
    /// `IF`: a statement, `IF(…)` the function, or `IF [NOT] EXISTS`
    If { at_start: bool, exists: bool },
    /// `REPEAT`: a loop, or `REPEAT(…)` the function
    Repeat,
}

/// Inside a stored program: what is open, and whether the count has gone
/// wrong. A miscount is never guessed past: see `unsplittable`.
#[derive(Debug, Default)]
struct Body {
    open: Vec<Opened>,
    /// the count went wrong: something closed what was not open, or a
    /// `THEN` belonged to nothing. The `;` it then split at may be inside
    /// the body.
    miscounted: bool,
    /// the next token begins a statement, which tells a `CASE` statement
    /// from a `CASE` expression, and a closing `END` from a name
    start: bool,
    /// the word before, if the token before was one
    prev: Option<String>,
    /// the token before, if it was neither a word nor a `;`
    prev_char: Option<char>,
    pending: Option<Pending>,
}

impl Body {
    fn top(&self) -> Option<Opened> {
        self.open.last().copied()
    }

    /// Close `what`, which must be what is open last. A `CASE` read as an
    /// expression, at the start of a body, is a statement after all if
    /// `END CASE` closes it.
    fn close(&mut self, what: Opened) {
        match (self.open.pop(), what) {
            (Some(open), _) if open == what => {}
            (Some(Opened::CaseExpression), Opened::CaseStatement) => {}
            _ => self.miscounted = true,
        }
    }

    /// Settle a word that waited on this token. `true` if the token was
    /// spent doing it: `IF` in `END IF`.
    fn settle(&mut self, word: Option<&str>, ch: Option<char>) -> bool {
        match self.pending.take() {
            None => false,
            Some(Pending::End { at_start }) => {
                if let Some(what) = word.and_then(closes) {
                    self.close(what);
                    self.start = false;
                    self.prev = None;
                    self.prev_char = None;
                    return true;
                }
                // `END` alone, or `END label`. Starting a statement it
                // closes a block; inside one it closes a CASE expression,
                // or it is a name: `SELECT 1 AS end` runs in a body
                if at_start {
                    self.close(Opened::Begin);
                } else if self.top() == Some(Opened::CaseExpression) {
                    self.open.pop();
                }
                false
            }
            Some(Pending::If { at_start, exists }) => {
                if !exists && (at_start || ch != Some('(')) {
                    self.open.push(Opened::If);
                }
                false
            }
            Some(Pending::Repeat) => {
                if ch != Some('(') {
                    self.open.push(Opened::Repeat);
                }
                false
            }
        }
    }

    /// Whether the token before is one a name follows, and a block does
    /// not. Not every such place: one missed opens a level that never
    /// closes, and the rest of the text goes to the server as one
    /// statement, which it refuses.
    fn names_go_here(&self) -> bool {
        matches!(self.prev_char, Some(',' | '.' | '(' | '='))
            || self.prev.as_deref().is_some_and(|w| {
                matches!(
                    w,
                    "as" | "select" | "from" | "by" | "where" | "and" | "or" | "set"
                )
            })
    }

    fn word(&mut self, w: &str) {
        if self.settle(Some(w), None) {
            return;
        }
        let at_start = std::mem::take(&mut self.start);
        match w {
            "end" => self.pending = Some(Pending::End { at_start }),
            "if" => {
                let exists = self.prev.as_deref().is_some_and(names_an_object);
                self.pending = Some(Pending::If { at_start, exists });
            }
            "repeat" => {
                self.pending = Some(Pending::Repeat);
                self.start = true;
            }
            // a name where a name goes: `SELECT 2 AS begin` runs in a body
            "begin" if !at_start && self.names_go_here() => {}
            "begin" => {
                self.open.push(Opened::Begin);
                self.start = true;
            }
            "case" => self.open.push(if at_start {
                Opened::CaseStatement
            } else {
                Opened::CaseExpression
            }),
            "loop" => {
                self.open.push(Opened::Loop);
                self.start = true;
            }
            "while" => self.open.push(Opened::While),
            "do" => self.start = true,
            // what follows a statement's THEN or ELSE is a statement; an
            // expression's, an expression, where `IF(…)` is the function
            "then" | "else" => match self.top() {
                Some(Opened::If | Opened::CaseStatement) => self.start = true,
                Some(Opened::CaseExpression) => {}
                _ => self.miscounted = true,
            },
            "elseif" if self.top() != Some(Opened::If) => self.miscounted = true,
            "until" if self.top() != Some(Opened::Repeat) => self.miscounted = true,
            _ => {}
        }
        self.prev = Some(w.to_owned());
        self.prev_char = None;
    }

    fn other(&mut self, ch: char) {
        self.settle(None, Some(ch));
        self.prev = None;
        self.prev_char = Some(ch);
        // a label, `l: LOOP`, starts what follows; `:=` does not
        self.start = ch == ':';
    }

    fn semicolon(&mut self) -> bool {
        self.settle(None, Some(';'));
        self.prev = None;
        self.prev_char = None;
        self.start = true;
        self.open.is_empty()
    }
}

impl My {
    fn word(&mut self, w: &str) {
        if let My::Program(b) = self {
            b.word(w);
            return;
        }
        *self = match std::mem::take(self) {
            My::Start if w == "create" => My::Create,
            My::Start if w == "alter" => My::Alter,
            My::Start if w == "begin" => My::Begin,
            My::Start if matches!(w, "if" | "case" | "loop" | "while" | "repeat") => {
                let mut body = Body {
                    start: true,
                    ..Body::default()
                };
                body.word(w);
                My::Program(body)
            }
            My::Begin if w == "not" => My::BeginNot,
            My::BeginNot if w == "atomic" => {
                let mut body = Body::default();
                body.word("begin");
                My::Program(body)
            }
            My::Create if matches!(w, "procedure" | "function" | "trigger" | "event") => {
                My::Program(Body::default())
            }
            My::Alter if w == "event" => My::Program(Body::default()),
            My::Create | My::Alter
                if matches!(
                    w,
                    "table"
                        | "view"
                        | "index"
                        | "database"
                        | "schema"
                        | "tablespace"
                        | "server"
                        | "logfile"
                        | "spatial"
                        | "unique"
                        | "fulltext"
                        | "temporary"
                        | "resource"
                        | "procedure"
                        | "function"
                        | "user"
                        | "instance"
                        | "undo"
                ) =>
            {
                My::Other
            }
            s @ (My::Create | My::Alter) => s,
            My::Start | My::Begin | My::BeginNot | My::Other | My::Program(_) => My::Other,
        };
        // the kind's own word: `IF NOT EXISTS` straight after it is no IF
        if let My::Program(b) = self {
            b.prev = Some(w.to_owned());
        }
    }

    fn other(&mut self, ch: char) {
        match self {
            My::Program(b) => b.other(ch),
            My::Begin | My::BeginNot => *self = My::Other,
            _ => {}
        }
    }

    fn semicolon(&mut self) -> bool {
        match self {
            My::Program(b) => b.semicolon(),
            _ => true,
        }
    }
}

fn line_end(c: &[char], mut i: usize) -> usize {
    while i < c.len() && c[i] != '\n' {
        i += 1;
    }
    i
}

/// Past the end of the `/* … */` comment opening at `i`, counting any
/// opened inside it when the engine nests them; an unclosed one runs to
/// the end.
fn comment_end(c: &[char], i: usize, nesting: bool) -> usize {
    let (mut depth, mut j) = (1, i + 2);
    while j < c.len() {
        if c[j] == '*' && c.get(j + 1) == Some(&'/') {
            depth -= 1;
            j += 2;
            if depth == 0 {
                return j;
            }
        } else if nesting && c[j] == '/' && c.get(j + 1) == Some(&'*') {
            depth += 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    c.len()
}

/// Past the closing quote of the string or name opening at `i`.
fn quoted_end(c: &[char], i: usize, q: char, backend: Backend) -> usize {
    // E'…' is Postgres's escape-string syntax; the E is a word of its own.
    let e_string = backend == Backend::Postgres
        && q == '\''
        && i > 0
        && matches!(c[i - 1], 'E' | 'e')
        && (i < 2 || !is_word(c[i - 2]));
    let backslash = matches!(backend, Backend::MySql | Backend::ClickHouse) || e_string;
    let mut j = i + 1;
    while j < c.len() {
        if backslash && c[j] == '\\' {
            j += 2;
            continue;
        }
        if c[j] == q {
            if c.get(j + 1) == Some(&q) {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    c.len()
}

/// Past a `$tag$ … $tag$` body opening at `i`, or just past the `$` when it
/// is not one — `$1` is a parameter, not a quote.
fn dollar_end(c: &[char], i: usize) -> usize {
    let mut j = i + 1;
    while j < c.len() && (c[j].is_alphanumeric() || c[j] == '_') {
        j += 1;
    }
    if c.get(j) != Some(&'$') || c.get(i + 1).is_some_and(char::is_ascii_digit) {
        return i + 1;
    }
    let tag: Vec<char> = c[i..=j].to_vec();
    let mut k = j + 1;
    while k + tag.len() <= c.len() {
        if c[k..k + tag.len()] == tag[..] {
            return k + tag.len();
        }
        k += 1;
    }
    c.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "dev")]
    #[test]
    #[ignore = "opt-in SQL splitter fuzz test"]
    fn fuzz_sql_statement_boundaries() {
        let corpus: &[&[u8]] = &[
            b"",
            "SELECT 'é;🦀'; /* α */ SELECT 2".as_bytes(),
            "SELECT $body$泰;é$body$".as_bytes(),
            b"CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; SELECT 2; END;",
            b"CREATE PROCEDURE p() BEGIN IF (1) THEN SELECT 1; END IF; END;",
            b"BEGIN NOT ATOMIC SELECT 1; SELECT 2; END;",
        ];
        let tokens: &[&[u8]] = &[b";", b"'", b"\"", b"--\n", b"/*", b"*/", b"$$", b"END"];
        crate::fuzz_tests::cases(|seed, rng| {
            let bytes = crate::fuzz_tests::mutate(rng, corpus, tokens);
            let sql = String::from_utf8_lossy(&bytes);
            for backend in [
                Backend::Postgres,
                Backend::Sqlite,
                Backend::MySql,
                Backend::ClickHouse,
            ] {
                let context = || format!("seed={seed}, backend={backend:?}, SQL={sql:?}");
                let (pieces, _) = segments(&sql, backend);
                let mut last_end = 0;
                let mut spans = Vec::new();
                for piece in pieces {
                    let span = piece.span;
                    assert!(
                        last_end <= span.start && span.start <= piece.code_start,
                        "{}",
                        context()
                    );
                    assert!(
                        piece.code_start < span.end && sql.is_char_boundary(piece.code_start),
                        "{}",
                        context()
                    );
                    last_end = span.end;
                    let text = sql
                        .get(span)
                        .unwrap_or_else(|| panic!("{}", context()))
                        .trim();
                    assert_ne!(text, "", "{}", context());
                    spans.push(text);
                }
                assert_eq!(split(&sql, backend), spans, "{}", context());
            }
            check_generated_batch(rng);
        });
    }

    #[cfg(feature = "dev")]
    fn check_generated_batch(rng: &mut rand::rngs::StdRng) {
        use rand::{RngExt as _, seq::IndexedRandom as _};

        let &(backend, fixtures) = DIALECTS.choose(rng).unwrap();
        let tokens = ["é", "泰", "🦀", "'", ";", "--", "/*", "END", "\n"];
        let mut text = String::from("';");
        for _ in 0..rng.random_range(1..=12) {
            text.push_str(tokens.choose(rng).unwrap());
        }
        let escaped = match backend {
            Backend::MySql | Backend::ClickHouse if rng.random() => text.replace('\'', "\\'"),
            _ => text.replace('\'', "''"),
        };
        let comment = match backend {
            Backend::Postgres | Backend::ClickHouse if rng.random() => "/* outer /* ; */ ; */",
            _ if rng.random() => "-- ;\n",
            _ => "/* ; */",
        };
        let select = format!("SELECT {comment} '{escaped}'");
        let body = match backend {
            Backend::Postgres => {
                format!("DO $tag$ BEGIN PERFORM '{escaped}'; PERFORM 2; END $tag$")
            }
            Backend::Sqlite => {
                format!("CREATE TRIGGER t AFTER INSERT ON a BEGIN {select}; SELECT 2; END")
            }
            Backend::MySql => format!("BEGIN NOT ATOMIC BEGIN {select}; SELECT 2; END; END"),
            Backend::Redis => unreachable!("only SQL dialects are generated"),
            Backend::ClickHouse => format!("SELECT length(('{escaped}'))"),
        };
        let statements = [select.as_str(), fixtures.choose(rng).unwrap(), &body];
        let mut sql = String::new();
        let mut ranges = Vec::new();
        for statement in statements {
            if !sql.is_empty() {
                sql.push_str(GAPS.choose(rng).unwrap());
            }
            let start = sql.len();
            sql.push_str(statement);
            ranges.push(start..sql.len());
        }
        if rng.random() {
            sql.push_str("; -- ;\n");
        }
        assert_eq!(split(&sql, backend), statements, "{backend:?}: {sql:?}");
        assert!(
            unsplittable(&sql, backend).is_none(),
            "{backend:?}: {sql:?}"
        );
        for (range, statement) in ranges.into_iter().zip(statements) {
            let inside = range.start + statement.rfind(';').unwrap();
            for selection in [None, Some(range.clone())] {
                assert_eq!(
                    at_cursor(&sql, backend, inside, selection),
                    Ok(Some(statement)),
                    "{backend:?}: {sql:?}"
                );
            }
            assert!(
                at_cursor(&sql, backend, inside, Some(range.start..inside)).is_err(),
                "{backend:?}: {sql:?}"
            );
        }
    }

    const GAPS: [&str; 3] = [";\n", "; /* boundary ; */ ; \t", "; -- boundary ;\n;"];

    const DIALECTS: [(Backend, [&str; 3]); 4] = [
        (
            Backend::Postgres,
            [
                "SELECT $$é;泰$$",
                "SELECT $body$α;🦀$body$",
                "SELECT \"semi;colon\"",
            ],
        ),
        (
            Backend::Sqlite,
            [
                "CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 'é;🦀'; SELECT 2; END",
                "SELECT [semi;colon]",
                "SELECT 'é'';泰'",
            ],
        ),
        (
            Backend::MySql,
            [
                "CREATE PROCEDURE p() BEGIN SELECT 'é;🦀'; SELECT 2; END",
                "BEGIN NOT ATOMIC SELECT '泰;α'; SELECT 2; END",
                "SELECT `semi;colon`",
            ],
        ),
        (
            Backend::ClickHouse,
            [
                "SELECT 'é;泰'",
                "SELECT 1 /* α;🦀 */ + 2",
                "SELECT `semi;colon`",
            ],
        ),
    ];
    #[test]
    fn generated_batches_keep_known_statement_boundaries() {
        for (backend, statements) in DIALECTS {
            for first in statements {
                for second in statements {
                    for gap in GAPS {
                        for tail in ["", "; /* trailing comment ; */\n"] {
                            let sql = format!("  {first}{gap}{second}{tail}");
                            let second_start = 2 + first.len() + gap.len();
                            assert_eq!(
                                split(&sql, backend),
                                [first, second],
                                "{backend:?}: {sql:?}"
                            );
                            assert!(
                                unsplittable(&sql, backend).is_none(),
                                "{backend:?}: {sql:?}"
                            );
                            for (start, statement) in [(2, first), (second_start, second)] {
                                for (offset, _) in statement.char_indices() {
                                    assert_eq!(
                                        at_cursor(&sql, backend, start + offset, None),
                                        Ok(Some(statement)),
                                        "{backend:?}: {sql:?} at {offset}",
                                    );
                                }
                            }
                        }
                    }
                }
            }
            for sql in ["", " \t; -- comment ;\n", "/* comment ; */;;"] {
                assert!(split(sql, backend).is_empty(), "{backend:?}: {sql:?}");
                assert_eq!(at_cursor(sql, backend, 0, None), Ok(None));
            }
        }
    }

    #[test]
    fn cursor_statement_boundaries_and_whole_selections() {
        let sql = "SELECT 'é;';\n\n-- next\nSELECT '東京';\n";
        let backend = Backend::Postgres;
        let first = "SELECT 'é;'";
        let next = "-- next\nSELECT '東京'";
        assert!(at_cursor(sql, backend, sql.len() + 1, None).is_err());
        assert!(at_cursor(sql, backend, 0, Some(0..9)).is_err());
        for (cursor, expected) in [
            (0, first),
            (first.len(), first),
            (first.len() + 1, next),
            (sql.len(), next),
        ] {
            assert_eq!(at_cursor(sql, backend, cursor, None), Ok(Some(expected)));
        }
        let start = sql.find("SELECT '東京'").unwrap();
        assert_eq!(
            at_cursor(sql, backend, 0, Some(start..sql.len())),
            Ok(Some("SELECT '東京'"))
        );
        assert!(at_cursor(sql, backend, 0, Some(0..sql.len())).is_err());
        assert_eq!(
            at_cursor(sql, backend, 0, Some(sql.find("--").unwrap()..start)),
            Ok(None)
        );
        assert_eq!(at_cursor("-- comment;\n ;", backend, 0, None), Ok(None));
    }

    #[test]
    fn cursor_runs_a_compound_as_one_statement_and_refuses_a_selected_fragment() {
        for (backend, body) in [
            (
                Backend::Postgres,
                "DO $$ BEGIN PERFORM 1; PERFORM 2; END $$",
            ),
            (
                Backend::Sqlite,
                "CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; SELECT 2; END",
            ),
            (Backend::MySql, "BEGIN NOT ATOMIC SELECT 1; SELECT 2; END"),
        ] {
            let sql = format!("{body}; SELECT 3;");
            let inside = sql.find("; ").unwrap() + 2;
            assert_eq!(at_cursor(&sql, backend, inside, None), Ok(Some(body)));
            assert!(at_cursor(&sql, backend, 0, Some(inside..inside + 8)).is_err());
            assert_eq!(
                at_cursor(&sql, backend, sql.len(), None),
                Ok(Some("SELECT 3"))
            );
        }
        for sql in [
            "BEGIN NOT ATOMIC END IF; DELETE FROM t",
            "/*! SELECT 1; DELETE FROM t */",
            "/*M! DELETE FROM t */; SELECT 1",
            "DELIMITER //\nSELECT 1; SELECT 2//",
        ] {
            assert!(
                at_cursor(sql, Backend::MySql, sql.len(), None).is_err(),
                "{sql}"
            );
        }
    }

    fn pg(s: &str) -> Vec<String> {
        split(s, Backend::Postgres)
    }

    #[test]
    fn statements_split_at_top_level_semicolons() {
        assert_eq!(pg("SELECT 1; SELECT 2;\n"), ["SELECT 1", "SELECT 2"]);
        assert_eq!(
            pg("SELECT 1"),
            ["SELECT 1"],
            "no semicolon is one statement"
        );
        assert_eq!(
            pg(";; SELECT 1 ;\n-- done\n"),
            ["SELECT 1"],
            "empties and comments are not statements"
        );
        assert_eq!(
            pg("SELECT 1; /* just a note */"),
            ["SELECT 1"],
            "a block comment alone is not one"
        );
    }

    #[test]
    fn a_semicolon_in_a_string_name_or_comment_is_not_an_end() {
        assert_eq!(
            pg("SELECT 'a;b', \"c;d\" -- e;f\n; /* g;h */ SELECT 'it''s; fine'"),
            [
                "SELECT 'a;b', \"c;d\" -- e;f",
                "/* g;h */ SELECT 'it''s; fine'"
            ]
        );
    }

    /// The rules that differ by engine, each tried where it applies and
    /// where it does not.
    #[test]
    fn backslashes_escape_where_the_engine_says_so() {
        let mysql = split(r"SELECT 'a\';b'; SELECT 2", Backend::MySql);
        assert_eq!(mysql, [r"SELECT 'a\';b'", "SELECT 2"]);
        // on Postgres a backslash is a character, so the string ends at \'
        assert_eq!(pg(r"SELECT 'C:\'; SELECT 2"), [r"SELECT 'C:\'", "SELECT 2"]);
        // …except in E'' strings
        assert_eq!(
            pg(r"SELECT E'a\';b'; SELECT 2"),
            [r"SELECT E'a\';b'", "SELECT 2"]
        );
        assert_eq!(
            split(r"SELECT 'a\';b'; SELECT 2", Backend::ClickHouse).len(),
            2
        );
    }

    /// SQLite takes `[…]` as a quoted name, as SQL Server does; elsewhere a
    /// bracket is an array or a syntax error, never a quote.
    #[test]
    fn sqlite_brackets_quote_a_name() {
        let lite = |s| split(s, Backend::Sqlite);
        assert_eq!(lite("SELECT 1 AS [a;b]"), ["SELECT 1 AS [a;b]"]);
        assert_eq!(
            lite("SELECT 1 AS [a;b]; SELECT 2 AS normal"),
            ["SELECT 1 AS [a;b]", "SELECT 2 AS normal"]
        );
        // `]` ends it outright: there is no doubling or escape inside
        assert_eq!(lite("SELECT [x'] ; SELECT 2"), ["SELECT [x']", "SELECT 2"]);
        assert_eq!(pg("SELECT ARRAY[1;2]").len(), 2, "not a quote on Postgres");
    }

    /// Postgres and `ClickHouse` nest block comments, as the standard says;
    /// MySQL and SQLite end one at the first `*/`.
    #[test]
    fn block_comments_nest_where_the_engine_nests_them() {
        let sql = "SELECT /* outer /* inner */ ; outer */ 1; SELECT 2";
        let nested = ["SELECT /* outer /* inner */ ; outer */ 1", "SELECT 2"];
        assert_eq!(pg(sql), nested);
        assert_eq!(split(sql, Backend::ClickHouse), nested);
        let flat = "SELECT /* a /* b */ 1; SELECT 2";
        assert_eq!(
            split(flat, Backend::MySql),
            ["SELECT /* a /* b */ 1", "SELECT 2"]
        );
        assert_eq!(split(flat, Backend::Sqlite).len(), 2);
        assert_eq!(
            pg("/* a /* b */ ; */"),
            Vec::<String>::new(),
            "comment only"
        );
    }

    /// MySQL wants whitespace after `--` for it to be a comment, so
    /// `2--1` is two minus minus one. Everyone else comments it out.
    #[test]
    fn a_double_dash_is_a_comment_where_the_engine_says_so() {
        assert_eq!(
            split("SELECT 2--1; SELECT 3", Backend::MySql),
            ["SELECT 2--1", "SELECT 3"]
        );
        assert_eq!(
            split("SELECT 2 -- x;y\n; SELECT 3", Backend::MySql),
            ["SELECT 2 -- x;y", "SELECT 3"]
        );
        assert_eq!(
            split("SELECT 2 --\tx;y\n; SELECT 3", Backend::MySql).len(),
            2,
            "a tab is whitespace too"
        );
        assert_eq!(pg("SELECT 2--1; SELECT 3"), ["SELECT 2--1; SELECT 3"]);
        assert_eq!(
            split("--\n-- a;b", Backend::MySql),
            Vec::<String>::new(),
            "comment only"
        );
        assert_eq!(split("SELECT 1 --", Backend::MySql), ["SELECT 1 --"]);
    }

    /// `ClickHouse` takes `#` as a comment only before a space or `!`.
    #[test]
    fn clickhouse_hash_comments() {
        let ch = |s| split(s, Backend::ClickHouse);
        assert_eq!(
            ch("SELECT 1 # x;y\n; SELECT 2"),
            ["SELECT 1 # x;y", "SELECT 2"]
        );
        assert_eq!(ch("SELECT 1 #! x;y\n; SELECT 2").len(), 2);
    }

    #[test]
    fn mysql_hash_comments_and_postgres_dollar_bodies() {
        assert_eq!(
            split("SELECT 1 # x;y\n; SELECT 2", Backend::MySql),
            ["SELECT 1 # x;y", "SELECT 2"]
        );
        assert_eq!(
            pg("DO $body$ BEGIN PERFORM 1; END $body$; SELECT $1, 2"),
            ["DO $body$ BEGIN PERFORM 1; END $body$", "SELECT $1, 2"]
        );
        assert_eq!(
            pg("SELECT $$a;b$$; SELECT 2"),
            ["SELECT $$a;b$$", "SELECT 2"]
        );
    }

    fn my(s: &str) -> Vec<String> {
        split(s, Backend::MySql)
    }

    /// MySQL runs what is in a `/*! … */` or `/*!NNNNN … */` comment, and
    /// mysqldump writes them on every other line. A piece that was only one
    /// used to count as a comment and was dropped, with `failed: 0`.
    #[test]
    fn a_mysql_versioned_comment_is_code() {
        assert_eq!(
            my("/*!40101 SELECT 1 */; SELECT 2"),
            ["/*!40101 SELECT 1 */", "SELECT 2"]
        );
        assert_eq!(my("/*! SELECT 1 */"), ["/*! SELECT 1 */"]);
        // an ordinary one is still nothing to send
        assert_eq!(my("/* a note */; SELECT 2"), ["SELECT 2"]);
        // and elsewhere `/*!` is just a comment
        assert_eq!(pg("/*! not code */; SELECT 2"), ["SELECT 2"]);
    }

    /// What is inside one is lexed as code, so a `;` there splits, as the
    /// `mysql` client splits it, and a `*/` inside a string does not end it.
    #[test]
    fn inside_a_versioned_comment_is_lexed_as_code() {
        assert_eq!(
            my("/*!40101 SELECT 'a'; SELECT 'b' */; SELECT 'c'"),
            ["/*!40101 SELECT 'a'", "SELECT 'b' */", "SELECT 'c'"]
        );
        assert_eq!(
            my("/*!40101 SELECT '*/;' */; SELECT 2"),
            ["/*!40101 SELECT '*/;' */", "SELECT 2"]
        );
        // what follows the comment on the same piece is code as before
        assert_eq!(
            my("SELECT 1 /*!, 2 */; SELECT 3"),
            ["SELECT 1 /*!, 2 */", "SELECT 3"]
        );
    }

    /// MariaDB's `/*M! … */` is a comment to MySQL, and `mariadb-dump`
    /// opens with one that MySQL must not be sent as a statement.
    #[test]
    fn a_mariadb_comment_stays_a_comment() {
        assert_eq!(
            my("/*M!999999\\- enable the sandbox mode */\nSELECT 1"),
            ["/*M!999999\\- enable the sandbox mode */\nSELECT 1"]
        );
        assert_eq!(my("/*M!100100 SELECT 1 */; SELECT 2"), ["SELECT 2"]);
    }

    /// mysqldump writes a trigger in versioned comments. Hidden in them, it
    /// was dropped whole; seen, it is a stored program like any other, and
    /// split after its body, not inside it.
    #[test]
    fn a_dumped_trigger_is_a_stored_program() {
        let dumped = "/*!50003 CREATE*/ /*!50017 DEFINER=`adit`@`%`*/ /*!50003 TRIGGER t \
                      BEFORE INSERT ON x FOR EACH ROW BEGIN SET NEW.a = 1; END */; SELECT 2";
        assert_eq!(my(dumped).len(), 2, "{:?}", my(dumped));
        assert_eq!(unsplittable(dumped, Backend::MySql), None);
    }

    fn lite(s: &str) -> Vec<String> {
        split(s, Backend::Sqlite)
    }

    /// As `sqlite3_complete`: a trigger's body ends at `; END ;`, and only
    /// there. Split, `SELECT 2` ran on its own.
    #[test]
    fn a_sqlite_trigger_is_one_statement() {
        let trigger = "CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; SELECT 2; END";
        assert_eq!(lite(&format!("{trigger}; SELECT 3")), [trigger, "SELECT 3"]);
        for head in [
            "CREATE TEMP TRIGGER",
            "create temporary trigger",
            "EXPLAIN CREATE TRIGGER",
            "EXPLAIN QUERY PLAN CREATE TRIGGER",
        ] {
            let sql = format!("{head} t AFTER INSERT ON a BEGIN SELECT 1; END; SELECT 3");
            assert_eq!(lite(&sql).len(), 2, "{sql}");
        }
        // an END that does not follow a `;` closes a CASE, not the body
        let case = "CREATE TRIGGER t AFTER INSERT ON a BEGIN \
                    SELECT CASE WHEN 1 THEN 2 END; SELECT 2; END";
        assert_eq!(lite(&format!("{case}; SELECT 3")), [case, "SELECT 3"]);
        // nor one quoted, or in a comment
        let quoted = "CREATE TRIGGER t AFTER INSERT ON a BEGIN \
                      SELECT 'x;' AS [END;]; SELECT 2 /* ; END; */; END";
        assert_eq!(lite(&format!("{quoted}; SELECT 3")), [quoted, "SELECT 3"]);
        assert_eq!(
            lite("CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; END\n; SELECT 6").len(),
            2,
            "whitespace between END and ; is still `; END ;`"
        );
    }

    /// `END` is `COMMIT` on SQLite and Postgres both, so a transaction
    /// written out is three statements, not a body.
    #[test]
    fn a_transaction_is_not_a_body() {
        let sql = "BEGIN; SELECT 1; END; SELECT 2";
        let each = ["BEGIN", "SELECT 1", "END", "SELECT 2"];
        assert_eq!(lite(sql), each);
        assert_eq!(pg(sql), each);
        assert_eq!(split(sql, Backend::MySql), each);
        // and a trigger before one does not carry over into it
        assert_eq!(
            lite("CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; END; BEGIN; END;").len(),
            3
        );
    }

    /// As psql: in `CREATE [OR REPLACE] FUNCTION|PROCEDURE`, `BEGIN` and
    /// `CASE` open what `END` closes. Split, `SELECT 2` ran, and `END`
    /// committed.
    #[test]
    fn a_postgres_begin_atomic_body_is_one_statement() {
        let f = "CREATE FUNCTION f() RETURNS int LANGUAGE sql \
                 BEGIN ATOMIC SELECT 1; SELECT 2; END";
        assert_eq!(pg(&format!("{f}; SELECT 3")), [f, "SELECT 3"]);
        let case = "create or replace procedure p() language sql begin atomic \
                    select case when true then 1 end; select 2; end";
        assert_eq!(pg(&format!("{case}; SELECT 3")), [case, "SELECT 3"]);
        // the count starts again after it: this BEGIN is a transaction
        assert_eq!(
            pg(&format!("{f}; BEGIN; SELECT 3; END")),
            [f, "BEGIN", "SELECT 3", "END"]
        );
        // a quoted body was always one, and still is
        assert_eq!(
            pg("CREATE FUNCTION h() RETURNS int LANGUAGE plpgsql \
                AS $$ BEGIN RETURN 1; END $$; SELECT 2")
            .len(),
            2
        );
        // nor does a function's BEGIN count anywhere but in a function
        assert_eq!(pg("CREATE TABLE begin_log (id int); SELECT 2").len(), 2);
    }

    /// psql splits nowhere inside parentheses, and counts no keyword there:
    /// a parameter named `begin` opens nothing.
    #[test]
    fn postgres_parentheses_hold_a_statement_together() {
        assert_eq!(
            pg("CREATE FUNCTION g(begin int) RETURNS int LANGUAGE sql \
                AS $$ SELECT 1 $$; SELECT 2")
            .len(),
            2
        );
        assert_eq!(pg("SELECT (1; SELECT 2"), ["SELECT (1; SELECT 2"]);
        assert_eq!(pg("SELECT (1); SELECT 2").len(), 2);
        assert_eq!(pg("SELECT 1); SELECT 2").len(), 2, "a stray ) is no depth");
        // only on Postgres
        assert_eq!(lite("SELECT (1; SELECT 2").len(), 2);
    }

    /// A word is read whole: `a$b$` is a name, and `date'…'` is a typed
    /// string, not an `E'…'` one whose backslash escapes the quote.
    #[test]
    fn postgres_words_are_read_whole() {
        assert_eq!(
            pg("SELECT 1 AS a$b$; SELECT 2"),
            ["SELECT 1 AS a$b$", "SELECT 2"]
        );
        assert_eq!(
            pg(r"SELECT date'C:\'; SELECT 2"),
            [r"SELECT date'C:\'", "SELECT 2"]
        );
        assert_eq!(pg(r"SELECT e'a\';b'; SELECT 2").len(), 2);
    }

    /// `program; SELECT 'after'` on MySQL: the program whole and then the
    /// rest, or refused. Never a third piece, which would be a statement
    /// of the body run on its own.
    fn whole(program: &str) -> bool {
        let sql = format!("{program}; SELECT 'after'");
        let split = my(&sql);
        assert!(
            split.len() == 2 || unsplittable(&sql, Backend::MySql).is_some(),
            "split inside the body and not refused: {split:?}"
        );
        split == [program, "SELECT 'after'"]
    }

    fn refused(program: &str) -> bool {
        unsplittable(&format!("{program}; SELECT 'after'"), Backend::MySql).is_some()
    }

    /// A stored program's body is one statement, however many `;` it holds,
    /// so the server gets the whole of it. Split at its first `;`, the rest
    /// of a trigger's body ran on its own, now.
    #[test]
    fn a_mysql_stored_program_is_one_statement() {
        for program in [
            "CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END",
            "CREATE DEFINER=`root`@`%` PROCEDURE p() BEGIN SELECT 1; END",
            "create trigger t before insert on a for each row begin set new.x = 1; end",
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN DELETE FROM t; END",
            "ALTER EVENT e DO BEGIN DELETE FROM t; DELETE FROM u; END",
            "ALTER DEFINER=`root`@`%` EVENT e DO BEGIN SELECT 1; SELECT 2; END",
            "CREATE PROCEDURE p() BEGIN END",
            // nested, labelled, and every compound statement there is
            "CREATE PROCEDURE p() outer_: BEGIN \
               DECLARE i INT DEFAULT 0; \
               DECLARE CONTINUE HANDLER FOR SQLEXCEPTION BEGIN SET i = -1; END; \
               inner_: BEGIN SELECT 1; END inner_; \
               IF i = 0 THEN SELECT 1; ELSEIF i = 1 THEN SELECT 2; ELSE SELECT 3; END IF; \
               IF (i > 0) THEN SELECT 4; END IF; \
               CASE i WHEN 0 THEN SELECT 5; ELSE BEGIN END; END CASE; \
               CASE WHEN i THEN IF (i) THEN SELECT 6; END IF; END CASE; \
               SET i = CASE WHEN i = 0 THEN 1 ELSE 2 END; \
               l: LOOP SET i = i + 1; IF i > 3 THEN LEAVE l; END IF; END LOOP l; \
               WHILE i < 5 DO SET i = i + 1; END WHILE; \
               REPEAT SET i = i + 1; UNTIL i > 7 END REPEAT; \
               SELECT REPEAT('x', 2), IF(i > 1, 'a', 'b'); \
               DROP TABLE IF EXISTS tmp; CREATE TABLE IF NOT EXISTS tmp (a int); \
               SET @x := 1; \
             END outer_",
            // `end` and `begin` are names MySQL lets a body use
            "CREATE PROCEDURE p() BEGIN SELECT 1 AS end, 2 AS begin; SELECT 3; END",
            "CREATE PROCEDURE p() BEGIN SELECT start, end FROM shifts; DELETE FROM t; END",
            // a body that is one compound statement and no BEGIN
            "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW \
             IF NEW.x > 1 THEN SET NEW.x = 1; ELSE SET NEW.x = 0; END IF",
            "CREATE PROCEDURE p() l: LOOP SELECT 1; LEAVE l; END LOOP",
            "CREATE PROCEDURE p() WHILE 0 DO SELECT 1; END WHILE",
            "CREATE PROCEDURE p() CASE 1 WHEN 1 THEN SELECT 1; ELSE DELETE FROM t; END CASE",
            // no compound statement in them at all
            "CREATE FUNCTION f() RETURNS int RETURN CASE WHEN 1 THEN 2 END",
            "CREATE FUNCTION f() RETURNS int RETURN IF(1, 2, 3)",
            "CREATE FUNCTION f() RETURNS text RETURN REPEAT('x', 3)",
            "CREATE TRIGGER IF NOT EXISTS t BEFORE INSERT ON a FOR EACH ROW SET NEW.x = 1",
            "CREATE PROCEDURE p() SELECT 'begin'",
            "CREATE PROCEDURE p() SELECT 1 /* begin */",
        ] {
            assert!(whole(program), "{program}");
            assert!(!refused(program), "{program}");
        }
    }

    #[test]
    fn a_mariadb_anonymous_block_is_one_statement() {
        for block in [
            "BEGIN NOT ATOMIC DELETE FROM t; SELECT 1; END",
            "begin /* block */ not\natomic SELECT 1; END",
            "BEGIN NOT ATOMIC END",
            "BEGIN NOT ATOMIC BEGIN SELECT 1; END; SELECT 2; END",
            "BEGIN NOT ATOMIC IF (1) THEN SELECT 1; ELSE SELECT 2; END IF; END",
            "BEGIN NOT ATOMIC DECLARE i INT DEFAULT 0; \
             WHILE i < 2 DO SET i = i + 1; END WHILE; \
             SELECT CASE WHEN i = 2 THEN 'a;b' ELSE 'c' END; END",
            "IF (0) THEN SELECT 1; DELETE FROM t; END IF",
            "CASE WHEN 1 THEN SELECT 1; ELSE DELETE FROM t; END CASE",
            "WHILE 0 DO SELECT 1; DELETE FROM t; END WHILE",
            "LOOP SELECT 1; DELETE FROM t; END LOOP",
            "REPEAT SELECT 1; DELETE FROM t; UNTIL 1 END REPEAT",
            "REPEAT IF (0) THEN SELECT 1; DELETE FROM t; END IF; UNTIL 1 END REPEAT",
        ] {
            assert_eq!(
                my(&format!("{block}; SELECT 2")),
                [block, "SELECT 2"],
                "{block}"
            );
            assert_eq!(unsplittable(block, Backend::MySql), None, "{block}");
        }
        assert_eq!(
            my("BEGIN; SELECT 1; COMMIT"),
            ["BEGIN", "SELECT 1", "COMMIT"]
        );
        assert_eq!(
            my("BEGIN WORK; SELECT 1; COMMIT"),
            ["BEGIN WORK", "SELECT 1", "COMMIT"]
        );
        assert!(unsplittable("BEGIN NOT ATOMIC END IF; DELETE FROM t", Backend::MySql).is_some());
    }

    #[tokio::test]
    #[ignore = "requires the optional MariaDB fixture; mise run mariadb-check"]
    async fn mariadb_blocks_against_server() {
        use sqlx::{AssertSqlSafe, Connection};
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            // Direct driver: this proves splitting, independent of adapter compatibility.
            let mut conn = sqlx::MySqlConnection::connect(
                "mysql://adit:adit@127.0.0.1:13307/adit_dev?ssl-mode=DISABLED",
            ).await.unwrap();
            sqlx::raw_sql("CREATE TEMPORARY TABLE adit_split_probe (a INT); INSERT INTO adit_split_probe VALUES (1)")
                .execute(&mut conn).await.unwrap();
            let statements = my("BEGIN NOT ATOMIC IF (0) THEN SELECT 1; \
                DELETE FROM adit_split_probe; END IF; \
                BEGIN SELECT 2; END; END; SELECT 3");
            let mut errors = Vec::new();
            for sql in &statements {
                if let Err(e) = sqlx::raw_sql(AssertSqlSafe(sql.clone())).execute(&mut conn).await {
                    errors.push(e.to_string());
                }
            }
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM adit_split_probe")
                .fetch_one(&mut conn).await.unwrap();
            assert_eq!(count, 1, "a DELETE inside IF(0) ran on its own: {errors:?}");
            assert_eq!(errors, Vec::<String>::new());
            assert_eq!(statements.len(), 2);
            for sql in my("BEGIN; INSERT INTO adit_split_probe VALUES (2); ROLLBACK") {
                sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut conn).await.unwrap();
            }
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM adit_split_probe")
                .fetch_one(&mut conn).await.unwrap();
            assert_eq!(count, 1, "a normal transaction no longer rolls back");
            conn.close().await.unwrap();
        }).await.expect("MariaDB probe exceeded its deadline");
    }

    /// Where the text cannot say what a word is, the count goes wrong, and
    /// a program that went wrong is refused rather than split: nothing runs.
    /// Each of these, counted as adit reads it, would split inside the body.
    #[test]
    fn a_mysql_body_adit_cannot_match_is_refused() {
        for program in [
            // `IF (` at the very start of a body reads as the function
            "CREATE PROCEDURE p() IF (1) THEN SELECT 1; DELETE FROM t; END IF",
            "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW \
             IF (NEW.x > 1) THEN SET NEW.x = 1; DELETE FROM t; END IF",
        ] {
            assert!(refused(program), "{program}");
            assert!(!whole(program), "{program}");
        }
        // last too: miscounted, it splits inside itself
        let last = "SELECT 1; CREATE PROCEDURE p() IF (1) THEN SELECT 1; END IF";
        assert!(unsplittable(last, Backend::MySql).is_some());
        // wrapped, it is one
        assert!(whole(
            "CREATE PROCEDURE p() BEGIN IF (1) THEN SELECT 1; END IF; END"
        ));
    }

    /// Outside compound bodies a `BEGIN` is a transaction, an `END`
    /// a name, and a `;` the end.
    #[test]
    fn mysql_outside_a_program_splits_at_every_semicolon() {
        for sql in [
            "SELECT 1; SELECT 2",
            "BEGIN; INSERT INTO t VALUES (1); COMMIT",
            "CREATE TABLE event (begin int, end int); SELECT 1",
            "ALTER TABLE event ADD COLUMN begin int; SELECT 1",
            "SELECT CASE WHEN 1 THEN 2 END; SELECT IF(1, 2, 3)",
        ] {
            assert_eq!(
                my(sql).len(),
                2 + usize::from(sql.starts_with("BEGIN")),
                "{sql}"
            );
            assert_eq!(unsplittable(sql, Backend::MySql), None, "{sql}");
        }
        // and a program before them does not carry over
        assert_eq!(
            my("CREATE PROCEDURE p() BEGIN SELECT 1; END; BEGIN; COMMIT").len(),
            3
        );
        let routine = "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END";
        assert_eq!(unsplittable(routine, Backend::Postgres), None);
        assert_eq!(unsplittable(routine, Backend::Sqlite), None);
    }
}

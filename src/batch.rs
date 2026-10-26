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
//! - MySQL's stored programs are not split at all: the `mysql` client
//!   needs `DELIMITER` for one, because nothing in the text says which
//!   `END` is the last. Rather than guess, a `CREATE PROCEDURE`,
//!   `FUNCTION`, `TRIGGER` or `EVENT` with a compound statement in it and
//!   more after it is refused whole; see `unsplittable`.

use adit::config::Backend;

/// The statements in `sql`, trimmed, without empty ones — so a trailing
/// `;` or a comment on its own does not count as one.
pub fn split(sql: &str, backend: Backend) -> Vec<String> {
    pieces(sql, backend).into_iter().map(|p| p.sql).collect()
}

/// Why `sql` cannot be split safely, before any of it runs: a MySQL stored
/// program with a compound statement in it, followed by more. That more
/// may be its own body, cut off at an inner `;`.
///
/// Fail-closed on purpose. A `CREATE FUNCTION … RETURN CASE … END`
/// followed by another statement is refused too, though it would have
/// split cleanly; the price of telling them apart is guessing `END`s.
pub fn unsplittable(sql: &str, backend: Backend) -> Option<String> {
    let pieces = pieces(sql, backend);
    let (_, before_last) = pieces.split_last()?;
    before_last.iter().find(|p| p.stored_program).map(|p| {
        let head: String = p.sql.chars().take(60).collect();
        format!(
            "`{head}…` is a MySQL stored program with a compound statement in it, and adit \
             cannot tell where its body ends (mysql itself needs DELIMITER for one), so none \
             of this was run"
        )
    })
}

struct Piece {
    sql: String,
    /// see `unsplittable`
    stored_program: bool,
}

fn pieces(sql: &str, backend: Backend) -> Vec<Piece> {
    let backslash = matches!(backend, Backend::MySql | Backend::ClickHouse);
    let mysql = backend == Backend::MySql;
    let dollar = backend == Backend::Postgres;
    let nesting = matches!(backend, Backend::Postgres | Backend::ClickHouse);
    let brackets = backend == Backend::Sqlite;
    let c: Vec<char> = sql.chars().collect();
    let mut keys = Keywords::new(backend);
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    // whether this segment has anything but whitespace and comments, so a
    // trailing `;` or a comment on its own is not sent as a statement
    let mut code = false;
    // inside a MySQL `/*! … */`, whose `*/` closes it and is not an operator
    let mut versioned = false;
    let piece = |from: usize, to: usize, keys: &mut Keywords| Piece {
        sql: c[from..to].iter().collect::<String>().trim().to_string(),
        stored_program: keys.take_stored_program(),
    };
    while i < c.len() {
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
                code = true;
            }
            '*' if versioned && c.get(i + 1) == Some(&'/') => {
                i += 2;
                versioned = false;
            }
            '/' if c.get(i + 1) == Some(&'*') => i = comment_end(&c, i, nesting),
            '[' if brackets => {
                i = c[i..]
                    .iter()
                    .position(|&n| n == ']')
                    .map_or(c.len(), |j| i + j + 1);
                keys.other('[');
                code = true;
            }
            q @ ('\'' | '"' | '`') => {
                // E'…' is Postgres's escape-string syntax; the E is a word
                // of its own, not the end of one
                let e_string = dollar
                    && q == '\''
                    && i > 0
                    && matches!(c[i - 1], 'E' | 'e')
                    && (i < 2 || !is_word(c[i - 2]));
                i = quoted_end(&c, i, q, backslash || e_string);
                keys.other(q);
                code = true;
            }
            '$' if dollar => {
                i = dollar_end(&c, i);
                keys.other('$');
                code = true;
            }
            ';' => {
                let ends = keys.semicolon();
                i += 1;
                if ends {
                    if code {
                        out.push(piece(start, i - 1, &mut keys));
                    }
                    start = i;
                    code = false;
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
                code = true;
            }
            ch => {
                if !ch.is_whitespace() {
                    keys.other(ch);
                    code = true;
                }
                i += 1;
            }
        }
    }
    if code {
        out.push(piece(start, c.len(), &mut keys));
    }
    out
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
            Backend::ClickHouse => Keywords::None,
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
            Keywords::MySql(m) => m.other(),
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
            Keywords::MySql(_) | Keywords::None => true,
        }
    }

    /// Whether the statement just ended was a MySQL stored program with a
    /// compound statement in it, starting the next one afresh.
    fn take_stored_program(&mut self) -> bool {
        match self {
            Keywords::MySql(m) => matches!(std::mem::take(m), My::Program { compound: true, .. }),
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

/// Enough of a MySQL statement to know it is a stored program with a
/// compound statement in it. Counting where that ends is the guess this
/// declines to make.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum My {
    /// no word yet
    #[default]
    Start,
    /// after `CREATE`, before the word saying what it creates; `DEFINER`
    /// and its user come in here
    Create,
    /// anything else
    Other,
    Program {
        /// the word just before was `PROCEDURE` & co., so an `IF` here is
        /// `IF NOT EXISTS`
        just_kind: bool,
        compound: bool,
    },
}

impl My {
    fn word(&mut self, w: &str) {
        *self = match *self {
            My::Start if w == "create" => My::Create,
            My::Create if matches!(w, "procedure" | "function" | "trigger" | "event") => {
                My::Program {
                    just_kind: true,
                    compound: false,
                }
            }
            My::Create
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
                ) =>
            {
                My::Other
            }
            My::Create => My::Create,
            My::Program {
                just_kind,
                compound,
            } => My::Program {
                just_kind: false,
                compound: compound
                    || (!(just_kind && w == "if")
                        && matches!(w, "begin" | "if" | "case" | "loop" | "while" | "repeat")),
            },
            My::Start | My::Other => My::Other,
        };
    }

    fn other(&mut self) {
        if let My::Program { just_kind, .. } = self {
            *just_kind = false;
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
fn quoted_end(c: &[char], i: usize, q: char, backslash: bool) -> usize {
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
    /// refused when more follows rather than split inside its body.
    #[test]
    fn a_dumped_trigger_is_a_stored_program() {
        let dumped = "/*!50003 CREATE*/ /*!50017 DEFINER=`adit`@`%`*/ /*!50003 TRIGGER t \
                      BEFORE INSERT ON x FOR EACH ROW BEGIN SET NEW.a = 1; END */; SELECT 2";
        assert!(unsplittable(dumped, Backend::MySql).is_some());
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

    /// MySQL is not split inside a stored program, and nothing is run when
    /// the text cannot say where one ends.
    #[test]
    fn a_mysql_stored_program_followed_by_more_is_refused() {
        let my = |s| unsplittable(s, Backend::MySql);
        for sql in [
            "CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END",
            "CREATE DEFINER=`root`@`%` PROCEDURE p() BEGIN SELECT 1; END",
            "create trigger t before insert on a for each row begin set new.x = 1; end",
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN DELETE FROM t; END",
            "CREATE PROCEDURE p() l: LOOP SELECT 1; END LOOP",
            "CREATE FUNCTION f() RETURNS int RETURN CASE WHEN 1 THEN 2 END; SELECT 1",
        ] {
            assert!(my(sql).is_some(), "{sql}");
        }
        for sql in [
            "SELECT 1; SELECT 2",
            "CREATE TRIGGER IF NOT EXISTS t BEFORE INSERT ON a \
             FOR EACH ROW SET NEW.x = 1; SELECT 1",
            "CREATE TABLE event (begin int); SELECT 1",
            "CREATE PROCEDURE p() SELECT 'begin'; SELECT 2",
            "CREATE PROCEDURE p() SELECT 1 /* begin */; SELECT 2",
            // last, so nothing after it can be its body
            "SELECT 1; CREATE FUNCTION f() RETURNS int RETURN IF(1, 2, 3)",
        ] {
            assert_eq!(my(sql), None, "{sql}");
        }
        let routine = "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END";
        assert_eq!(unsplittable(routine, Backend::Postgres), None);
        assert_eq!(unsplittable(routine, Backend::Sqlite), None);
    }
}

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
//! - `/* … */` comments everywhere, nesting on Postgres and `ClickHouse`
//! - `$tag$ … $tag$` bodies on Postgres
//!
//! A body with `;` inside it that is not quoted — a SQLite trigger's
//! `BEGIN … END`, a Postgres `BEGIN ATOMIC` function — is split, wrongly;
//! recognising those needs keywords, not a lexer.

use adit::config::Backend;

/// The statements in `sql`, trimmed, without empty ones — so a trailing
/// `;` or a comment on its own does not count as one.
pub fn split(sql: &str, backend: Backend) -> Vec<String> {
    let backslash = matches!(backend, Backend::MySql | Backend::ClickHouse);
    let mysql = backend == Backend::MySql;
    let dollar = backend == Backend::Postgres;
    let nesting = matches!(backend, Backend::Postgres | Backend::ClickHouse);
    let brackets = backend == Backend::Sqlite;
    let c: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    // whether this segment has anything but whitespace and comments, so a
    // trailing `;` or a comment on its own is not sent as a statement
    let mut code = false;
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
            '/' if c.get(i + 1) == Some(&'*') => i = comment_end(&c, i, nesting),
            '[' if brackets => {
                i = c[i..]
                    .iter()
                    .position(|&n| n == ']')
                    .map_or(c.len(), |j| i + j + 1);
                code = true;
            }
            q @ ('\'' | '"' | '`') => {
                // E'…' is Postgres's escape-string syntax
                let e_string = dollar && q == '\'' && i > 0 && matches!(c[i - 1], 'E' | 'e');
                i = quoted_end(&c, i, q, backslash || e_string);
                code = true;
            }
            '$' if dollar => {
                i = dollar_end(&c, i);
                code = true;
            }
            ';' => {
                if code {
                    out.push(c[start..i].iter().collect::<String>().trim().to_string());
                }
                i += 1;
                start = i;
                code = false;
            }
            ch => {
                code |= !ch.is_whitespace();
                i += 1;
            }
        }
    }
    if code {
        out.push(c[start..].iter().collect::<String>().trim().to_string());
    }
    out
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
}

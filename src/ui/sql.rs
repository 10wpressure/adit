//! Colouring the query.
//!
//! Not syntect, although edtui ships it and it is already in the binary:
//! its highlighter emits `Color::Rgb`, so a syntect theme paints fixed
//! colours over whatever scheme the terminal is using. Everything else in
//! adit defaults to ANSI so a light terminal looks right untold, and the
//! editor should not be the one pane that ignores that.
//!
//! edtui takes arbitrary `Highlight` ranges carrying ratatui styles, so a
//! small lexer of our own feeds `ui::theme::Palette` directly — the
//! keyword, string, number and comment roles that have been sitting in it
//! unused since the palette was written.
//!
//! Lexing, not parsing. It needs to be right about where a string ends,
//! not about what the query means.

use super::theme::Palette;
use edtui::{Highlight, Index2};

/// Keywords common to `ClickHouse`, `PostgreSQL` and MySQL. Deliberately not
/// exhaustive per dialect: a missed keyword is uncoloured text, while a
/// wrong one is a lie about what the server will accept.
const KEYWORDS: &[&str] = &[
    "select",
    "from",
    "where",
    "group",
    "by",
    "order",
    "having",
    "limit",
    "offset",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "outer",
    "cross",
    "on",
    "using",
    "as",
    "and",
    "or",
    "not",
    "in",
    "is",
    "null",
    "like",
    "ilike",
    "between",
    "case",
    "when",
    "then",
    "else",
    "end",
    "union",
    "all",
    "distinct",
    "with",
    "insert",
    "into",
    "values",
    "update",
    "set",
    "delete",
    "create",
    "alter",
    "drop",
    "truncate",
    "table",
    "view",
    "index",
    "database",
    "schema",
    "if",
    "exists",
    "asc",
    "desc",
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "cast",
    "over",
    "partition",
    "window",
    "array",
    "any",
    "true",
    "false",
    "primary",
    "key",
    "foreign",
    "references",
    "default",
    "engine",
    "settings",
    "format",
    "final",
    "prewhere",
    "sample",
];

/// What a token is, as far as anything downstream needs to care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Keyword,
    /// an identifier, or any word that is not a keyword
    Word,
    /// a quoted string or quoted identifier, quotes included in `text`
    Quoted,
    Number,
    Comment,
    /// a single character that is none of the above and not whitespace
    Punct,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: Kind,
    /// exactly as written, quotes and all
    pub text: String,
    /// char offsets, half-open. Chars rather than bytes because the
    /// editor's cursor is a column, and a Cyrillic identifier makes the
    /// two disagree.
    pub start: usize,
    pub end: usize,
    at: Index2,
    to: Index2,
}

impl Token {
    /// The identifier without its quotes, for comparing against a catalog.
    pub fn name(&self) -> &str {
        match self.kind {
            Kind::Quoted => {
                let mut c = self.text.chars();
                let open = c.next();
                let rest = c.as_str();
                match open {
                    Some(q) => rest.strip_suffix(q).unwrap_or(rest),
                    None => &self.text,
                }
            }
            _ => &self.text,
        }
    }

    /// Does this token look like a name rather than punctuation or prose?
    pub fn is_name(&self) -> bool {
        matches!(self.kind, Kind::Word | Kind::Quoted)
    }
}

/// The whole buffer, once.
///
/// One scanner for highlighting and completion both. Two would disagree
/// about where a string ends, and completion's whole job is knowing it is
/// not inside one.
pub fn tokens(text: &str) -> Vec<Token> {
    let mut lex = Lexer {
        chars: text.chars().collect(),
        i: 0,
        row: 0,
        col: 0,
        out: Vec::new(),
    };
    lex.run();
    lex.out
}

/// Ranges to colour, in the order they appear.
///
/// Recomputed from the whole text rather than per line, because a `/* */`
/// comment and a string both run across line ends and a line-at-a-time
/// lexer gets them wrong in opposite directions.
pub fn highlights(text: &str, theme: Palette) -> Vec<Highlight> {
    tokens(text)
        .into_iter()
        .filter_map(|t| {
            let style = match t.kind {
                Kind::Keyword => theme.keyword_style(),
                Kind::Quoted => theme.string_style(),
                Kind::Number => theme.number_style(),
                Kind::Comment => theme.comment_style(),
                Kind::Word | Kind::Punct => return None,
            };
            Some(Highlight::new(t.at, t.to, style))
        })
        .collect()
}

struct Lexer {
    chars: Vec<char>,
    i: usize,
    /// position of `i`, tracked alongside it because a `Highlight` is
    /// addressed by row and column rather than by offset
    row: usize,
    col: usize,
    out: Vec<Token>,
}

impl Lexer {
    fn at(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.i + ahead).copied()
    }

    fn step(&mut self) {
        if self.chars.get(self.i) == Some(&'\n') {
            self.row += 1;
            self.col = 0;
        } else {
            self.col += 1;
        }
        self.i += 1;
    }

    fn run(&mut self) {
        while let Some(c) = self.at(0) {
            let start = Index2::new(self.row, self.col);
            let from = self.i;
            match c {
                '-' if self.at(1) == Some('-') => self.line_comment(start, from),
                '/' if self.at(1) == Some('*') => self.block_comment(start, from),
                '\'' | '"' | '`' => self.quoted(start, from, c),
                c if c.is_ascii_digit() => self.number(start, from),
                c if c.is_alphabetic() || c == '_' => self.word(start, from),
                c if c.is_whitespace() => self.step(),
                _ => {
                    self.step();
                    self.emit(start, from, Kind::Punct);
                }
            }
        }
    }

    fn line_comment(&mut self, start: Index2, from: usize) {
        while self.at(0).is_some_and(|c| c != '\n') {
            self.step();
        }
        self.emit(start, from, Kind::Comment);
    }

    fn block_comment(&mut self, start: Index2, from: usize) {
        self.step();
        self.step();
        while self.at(0).is_some() && !(self.at(0) == Some('*') && self.at(1) == Some('/')) {
            self.step();
        }
        for _ in 0..2 {
            if self.at(0).is_some() {
                self.step();
            }
        }
        self.emit(start, from, Kind::Comment);
    }

    fn quoted(&mut self, start: Index2, from: usize, quote: char) {
        self.step();
        while let Some(c) = self.at(0) {
            if c == quote {
                // a doubled quote is an escape, not the end
                if self.at(1) == Some(quote) {
                    self.step();
                    self.step();
                    continue;
                }
                self.step();
                break;
            }
            self.step();
        }
        self.emit(start, from, Kind::Quoted);
    }

    fn number(&mut self, start: Index2, from: usize) {
        while self
            .at(0)
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '.')
        {
            self.step();
        }
        self.emit(start, from, Kind::Number);
    }

    fn word(&mut self, start: Index2, from: usize) {
        while self.at(0).is_some_and(|c| c.is_alphanumeric() || c == '_') {
            self.step();
        }
        let word: String = self.chars[from..self.i].iter().collect();
        let kind = if KEYWORDS.contains(&word.to_ascii_lowercase().as_str()) {
            Kind::Keyword
        } else {
            Kind::Word
        };
        self.emit(start, from, kind);
    }

    /// `Highlight`'s end is inclusive, and the cursor has already stepped
    /// past the token's last character.
    fn emit(&mut self, start: Index2, from: usize, kind: Kind) {
        let end = if self.col == 0 {
            Index2::new(self.row.saturating_sub(1), usize::MAX)
        } else {
            Index2::new(self.row, self.col - 1)
        };
        self.out.push(Token {
            kind,
            text: self.chars[from..self.i].iter().collect(),
            start: from,
            end: self.i,
            at: start,
            to: end,
        });
    }
}

/// Is this word a SQL keyword? Shared with completion, so an alias cannot
/// be `LIMIT` and the two cannot disagree about what a keyword is.
pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word.to_ascii_lowercase().as_str())
}

/// Every keyword, for completing them.
pub fn keywords() -> &'static [&'static str] {
    KEYWORDS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(usize, usize, usize)> {
        highlights(text, Palette::default())
            .iter()
            .map(|h| (h.start.row, h.start.col, h.end.col))
            .collect()
    }

    fn count(text: &str) -> usize {
        highlights(text, Palette::default()).len()
    }

    #[test]
    fn keywords_are_found_whatever_their_case() {
        // SELECT, FROM — and `users` is not a keyword
        assert_eq!(count("SELECT * FROM users"), 2);
        assert_eq!(count("select * from users"), 2);
    }

    /// A keyword inside an identifier is not a keyword.
    #[test]
    fn a_word_containing_a_keyword_is_left_alone() {
        assert_eq!(
            count("SELECT selected_at FROM t"),
            2,
            "only SELECT and FROM"
        );
    }

    #[test]
    fn a_line_comment_runs_to_the_end_of_its_line() {
        let h = kinds("-- select all\nSELECT 1");
        assert_eq!(h[0].0, 0, "the comment starts on the first row");
        // the keyword on the next line is still found
        assert!(h.iter().any(|(row, ..)| *row == 1));
    }

    /// The case a line-at-a-time lexer gets wrong.
    #[test]
    fn a_block_comment_spans_lines() {
        let h = highlights("/* one\ntwo */ SELECT 1", Palette::default());
        assert_eq!(h[0].start.row, 0);
        assert_eq!(h[0].end.row, 1, "the comment did not reach the second line");
    }

    /// `it''s` is one string, not two with a stray word between.
    #[test]
    fn a_doubled_quote_does_not_end_a_string() {
        let h = highlights("SELECT 'it''s fine' FROM t", Palette::default());
        let strings: Vec<_> = h
            .iter()
            .filter(|x| x.style == Palette::default().string_style())
            .collect();
        assert_eq!(strings.len(), 1, "the escape split the string");
    }

    /// Otherwise a keyword inside a string or a quoted name gets coloured
    /// as SQL, which is exactly the lie highlighting is meant to prevent.
    #[test]
    fn keywords_inside_quotes_are_not_keywords() {
        let p = Palette::default();
        for text in ["SELECT 'from'", "SELECT `from`", "SELECT \"from\""] {
            let keywords = highlights(text, p)
                .iter()
                .filter(|h| h.style == p.keyword_style())
                .count();
            assert_eq!(keywords, 1, "{text}: only the leading SELECT");
        }
    }

    #[test]
    fn numbers_are_found_including_decimals() {
        let p = Palette::default();
        let n = highlights("SELECT 1, 2.5, 1e3", p)
            .iter()
            .filter(|h| h.style == p.number_style())
            .count();
        assert_eq!(n, 3);
    }

    #[test]
    fn an_unterminated_string_does_not_hang_or_panic() {
        assert_eq!(count("SELECT 'never closed"), 2);
        assert_eq!(count("/* never closed"), 1);
    }

    #[test]
    fn an_empty_buffer_has_nothing_to_colour() {
        let spans = highlights("", Palette::default());
        assert!(
            spans.is_empty(),
            "an empty buffer produced {} spans",
            spans.len()
        );
    }
}

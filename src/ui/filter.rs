//! Narrowing the catalog with `/`.
//!
//! In process, not `rg` or `fzf`: the tree is already in memory, so there is
//! nothing on disk to search, and shelling out to a full-screen picker would
//! mean leaving the alternate screen and handing over the tty to filter a
//! list we are holding.
//!
//! `nucleo-matcher` is Helix's, which scores word boundaries and camelCase
//! so `utb` finds `user_table_backup`. The same crate will serve completion,
//! so there is one matcher in the binary rather than two.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

pub struct Filter {
    pub query: String,
    /// whether printable keys still go into the query.
    ///
    /// Narrowing and typing are two different states, and conflating them
    /// was the original bug: once you had opened the table you were looking
    /// for, `␣` was still a character in the query, so the leader was
    /// unreachable and `Esc` — the only way out — threw the narrowing away
    /// with it. Opening a row holds the filter instead: the tree stays
    /// narrowed, the keys go back to the application, and `/` resumes
    /// typing where you left off.
    pub typing: bool,
    matcher: Matcher,
    buf: Vec<char>,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            query: String::new(),
            typing: true,
            // the tree is paths, so score `/` and `_` as word boundaries
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            buf: Vec::new(),
        }
    }
}

/// One row that survived the filter: where it was, and which characters
/// matched. Without the indices a fuzzy match looks like guesswork.
pub struct Hit {
    pub index: usize,
    pub score: u32,
    pub matched: Vec<u32>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        self.query.is_empty()
    }

    /// Keep the narrowing, stop eating keys.
    pub fn hold(&mut self) {
        self.typing = false;
    }

    /// Carry on typing into the query already there.
    pub fn resume(&mut self) {
        self.typing = true;
    }

    pub fn push(&mut self, c: char) {
        self.query.push(c);
    }

    pub fn push_str(&mut self, s: &str) {
        self.query.push_str(s);
    }

    pub fn pop(&mut self) {
        self.query.pop();
    }

    /// Score `items` against the query, best first.
    ///
    /// Case-insensitive until the query has a capital in it, which is
    /// smartcase and what every editor here already does.
    pub fn apply<'a>(&mut self, items: impl Iterator<Item = &'a str>) -> Vec<Hit> {
        let pattern = Pattern::parse(&self.query, CaseMatching::Smart, Normalization::Smart);
        let mut hits: Vec<Hit> = items
            .enumerate()
            .filter_map(|(index, text)| {
                let haystack = Utf32Str::new(text, &mut self.buf);
                let mut matched = Vec::new();
                let score = pattern.indices(haystack, &mut self.matcher, &mut matched)?;
                matched.sort_unstable();
                matched.dedup();
                Some(Hit {
                    index,
                    score,
                    matched,
                })
            })
            .collect();
        // score first, then original order, so the list does not shuffle
        // between two equally good matches as you type
        hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.index.cmp(&b.index)));
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hits(query: &str, items: &[&str]) -> Vec<String> {
        let mut f = Filter::default();
        for c in query.chars() {
            f.push(c);
        }
        f.apply(items.iter().copied())
            .into_iter()
            .map(|h| items[h.index].to_string())
            .collect()
    }

    #[test]
    fn initials_find_a_snake_case_name() {
        let names = ["user_table_backup", "orders", "user_currencies"];
        assert_eq!(hits("utb", &names), ["user_table_backup"]);
    }

    #[test]
    fn a_qualified_name_can_be_searched_whole() {
        let names = ["adit_dev.users", "adit_dev.orders", "system.tables"];
        assert_eq!(hits("dev.us", &names), ["adit_dev.users"]);
    }

    /// Lowercase matches anything; a capital means you meant it.
    #[test]
    fn case_is_smart() {
        let names = ["Orders", "orders_archive"];
        assert_eq!(hits("ord", &names).len(), 2);
        assert_eq!(hits("Ord", &names), ["Orders"]);
    }

    #[test]
    fn a_query_matching_nothing_returns_nothing() {
        let none = hits("zzzz", &["users", "orders"]);
        assert!(none.is_empty(), "zzzz matched {none:?}");
    }

    /// The highlight is most of what makes fuzzy matching feel accurate
    /// rather than magic, so the indices have to be real.
    #[test]
    fn the_matched_characters_are_reported() {
        let mut f = Filter::default();
        for c in "usr".chars() {
            f.push(c);
        }
        let hits = f.apply(["users"].into_iter());
        let matched = &hits[0].matched;
        assert_eq!(matched, &[0, 1, 3], "u-s-r in users");
    }

    /// Equal scores must not reshuffle as the query grows.
    #[test]
    fn ties_keep_their_original_order() {
        let names = ["a_x", "b_x", "c_x"];
        assert_eq!(hits("x", &names), ["a_x", "b_x", "c_x"]);
    }
}

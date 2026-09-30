//! Reading a keystroke as the key you pressed, not the letter it produced.
//!
//! With a Cyrillic layout active, the `h` key sends `р`. Every command in
//! adit is a Latin letter, so the whole keymap goes quiet at once — space
//! then `р` does nothing, `j` and `k` stop moving, `q` stops quitting. It
//! reads as a dead application rather than a layout problem, because a key
//! that is not bound produces no complaint.
//!
//! The clean fix belongs to the terminal. Kitty's keyboard protocol can
//! report a *base layout key* — the same key's identity on a PC-101
//! keyboard — alongside the character, which is exactly this problem
//! solved at the source. crossterm asks for `REPORT_ALTERNATE_KEYS` but
//! keeps only the shifted key and drops the third field, so the
//! information never reaches us (crossterm#968). Until that lands, this is
//! the approach vim has shipped as `langmap` since 2001, and the one Helix
//! still does not have.
//!
//! The table is generated from Neovim's own `keymap/` files —
//! `russian-jcukenmac`, `russian-jcukenwin` and `ukrainian-jcuken` —
//! inverted, since those map Latin to Cyrillic and we need the reverse.
//! All three agree on every letter, so one table serves the three layouts.
//!
//! Letters only, deliberately. The layouts disagree about punctuation, and
//! more importantly some of them put an *ASCII* character on a remapped
//! key: the Windows Cyrillic layout sends `.` from the `/` key. Translating
//! ASCII would mean a US-layout user pressing `.` opened the filter, so
//! nothing ASCII is ever a source. Every adit binding is a letter, `/`, or
//! a digit, and digits are unmoved on all three layouts.
//!
//! ## Layouts adit does not ship
//!
//! Greek, Hebrew, Arabic, Thai, Armenian, Georgian and Serbian are 1:1
//! layouts of the same shape, and each is a table somebody has to check
//! against a real keyboard. A wrong table is worse than no table, because
//! it silently rebinds keys, so they come from `[keys.layouts]` in the
//! config rather than from guesswork here.
//!
//! Chinese, Japanese and Korean are not this problem. They are input
//! methods over a Latin layout: with the IME in alphanumeric mode, which
//! is how anyone uses a modal editor, `h` is already `h`, and while the
//! IME is composing the key never arrives as a keypress for either
//! mechanism to see.
//!
//! ## Measured, 2026-09-30
//!
//! Ghostty does send the base layout key for a bare unmodified keypress —
//! `ESC [1088::104u` is `р` carrying `104`, which is `h` — so the kitty
//! route is real, and blocked only on crossterm. Zellij strips it: the
//! same keypress arrives as raw `\xd1\x80` with no escape sequence at all.
//! That is why this table is permanent rather than transitional. tmux
//! without `extended-keys on` and Terminal.app are in the same position.

use crate::config::Keys;
use anyhow::{Result, bail, ensure};
use std::collections::BTreeMap;

/// Sources, and the key each one sits on. Kept as parallel strings because
/// the pairing is the whole content of this module and a reader should be
/// able to check it by eye against a keyboard.
const LOWER_FROM: &str = "фисвуапршолдьтщзйкыіегмцчня";
const LOWER_TO: &str = "abcdefghijklmnopqrsstuvwxyz";
const UPPER_FROM: &str = "ФИСВУАПРШОЛДЬТЩЗЙКЫІЕГМЦЧНЯ";
const UPPER_TO: &str = "ABCDEFGHIJKLMNOPQRSSTUVWXYZ";

/// The built-in Cyrillic table.
fn builtin(c: char) -> Option<char> {
    let mut pairs = LOWER_FROM
        .chars()
        .zip(LOWER_TO.chars())
        .chain(UPPER_FROM.chars().zip(UPPER_TO.chars()));
    pairs.find(|(from, _)| *from == c).map(|(_, to)| to)
}

/// The built-in table plus whatever the config added.
///
/// Default is the built-in alone, which is what every test and every
/// user without a `[keys]` section gets.
#[derive(Debug, Clone, Default)]
pub struct LangMap {
    extra: BTreeMap<char, char>,
}

impl LangMap {
    /// Validate the config's layouts and fold them together.
    ///
    /// Errors rather than skipping a bad entry. A keymap that was quietly
    /// ignored is indistinguishable from the bug this whole module exists
    /// to fix, and the user would have no way to tell which they had.
    pub fn from_config(keys: &Keys) -> Result<Self> {
        let mut extra: BTreeMap<char, char> = BTreeMap::new();
        let mut owner: BTreeMap<char, &str> = BTreeMap::new();
        for (name, layout) in &keys.layouts {
            let from: Vec<char> = layout.from.chars().collect();
            let to: Vec<char> = layout.to.chars().collect();
            ensure!(
                from.len() == to.len(),
                "keys.layouts.{name}: `from` has {} characters and `to` has {}; \
                 they are paired in order, so they must match",
                from.len(),
                to.len()
            );
            for (&f, &t) in from.iter().zip(to.iter()) {
                // the rule that keeps a US keyboard safe; see the module doc
                ensure!(
                    !f.is_ascii(),
                    "keys.layouts.{name}: `{f}` in `from` is ASCII. Translating \
                     an ASCII key would rebind it for everyone, whatever layout \
                     they are on"
                );
                ensure!(
                    t.is_ascii_graphic(),
                    "keys.layouts.{name}: `{t}` in `to` is not a key on a US \
                     keyboard"
                );
                if let Some(&previous) = extra.get(&f)
                    && previous != t
                {
                    let first = owner.get(&f).copied().unwrap_or("?");
                    bail!(
                        "`{f}` is mapped to `{previous}` by keys.layouts.{first} \
                         and to `{t}` by keys.layouts.{name}; adit cannot tell \
                         which layout is active, so only one of them can be set"
                    );
                }
                extra.insert(f, t);
                owner.insert(f, name);
            }
        }
        Ok(Self { extra })
    }

    /// The Latin key `c` was produced by, if we know the layout it came
    /// from.
    ///
    /// `None` for anything ASCII — an ASCII key is already itself — and for
    /// characters from a layout with no table, which the caller reports
    /// rather than swallowing.
    pub fn latin(&self, c: char) -> Option<char> {
        if c.is_ascii() {
            return None;
        }
        // config first: a layout that disagrees with the built-in corrects
        // it by naming the keys it wants back
        self.extra.get(&c).copied().or_else(|| builtin(c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> LangMap {
        LangMap::default()
    }

    #[test]
    fn the_table_is_paired() {
        assert_eq!(LOWER_FROM.chars().count(), LOWER_TO.chars().count());
        assert_eq!(UPPER_FROM.chars().count(), UPPER_TO.chars().count());
    }

    /// Every adit binding must be reachable, or the layout is still half
    /// broken in a way that is tedious to discover one key at a time.
    #[test]
    fn every_latin_letter_has_a_key() {
        for c in 'a'..='z' {
            assert!(
                LOWER_TO.contains(c),
                "no Cyrillic key maps to {c}; a binding on it is unreachable"
            );
            let upper = c.to_ascii_uppercase();
            assert!(UPPER_TO.contains(upper), "no Cyrillic key maps to {upper}");
        }
    }

    /// The rule that keeps a US-layout user safe: if an ASCII character
    /// could be a source, `.` would open the filter for everyone.
    #[test]
    fn nothing_ascii_is_ever_a_source() {
        for c in LOWER_FROM.chars().chain(UPPER_FROM.chars()) {
            assert!(!c.is_ascii(), "{c} is ASCII and must not be translated");
        }
        for c in ' '..='~' {
            assert_eq!(map().latin(c), None, "{c} was translated");
        }
    }

    #[test]
    fn the_keys_adit_binds() {
        // the leader map, the one that prompted this
        assert_eq!(map().latin('р'), Some('h'));
        assert_eq!(map().latin('о'), Some('j'));
        assert_eq!(map().latin('л'), Some('k'));
        assert_eq!(map().latin('д'), Some('l'));
        assert_eq!(map().latin('й'), Some('q'));
        assert_eq!(map().latin('з'), Some('p'));
        assert_eq!(map().latin('к'), Some('r'));
        assert_eq!(map().latin('и'), Some('b'));
        assert_eq!(map().latin('с'), Some('c'));
        // and the shifted pair the results pane uses
        assert_eq!(map().latin('Н'), Some('Y'));
        assert_eq!(map().latin('П'), Some('G'));
    }

    /// Ukrainian `і` and Russian `ы` share a key, which is why the table
    /// can cover three layouts at once.
    #[test]
    fn ukrainian_shares_the_russian_keys() {
        assert_eq!(map().latin('і'), Some('s'));
        assert_eq!(map().latin('ы'), Some('s'));
    }

    fn from_toml(toml: &str) -> Result<LangMap> {
        let cfg: crate::config::Config = toml::from_str(toml).expect("valid toml");
        LangMap::from_config(&cfg.keys)
    }

    /// The point of the whole task: a layout adit does not ship works
    /// without recompiling it.
    #[test]
    fn a_layout_from_config_works() {
        let m = from_toml(
            r#"
            [keys.layouts.greek]
            from = "ηξκλΗΞΚΛ"
            to   = "hjklHJKL"
            "#,
        )
        .expect("a valid layout");
        assert_eq!(m.latin('η'), Some('h'));
        assert_eq!(m.latin('λ'), Some('l'));
        assert_eq!(m.latin('Κ'), Some('K'));
        // and the built-in is still there underneath
        assert_eq!(m.latin('р'), Some('h'));
    }

    /// A layout that disagrees with the built-in — Bulgarian puts `р` on
    /// the `r` key — has to be able to say so, or it is stuck with a table
    /// written for a different keyboard.
    #[test]
    fn config_wins_over_the_builtin() {
        let m = from_toml(
            r#"
            [keys.layouts.bg]
            from = "р"
            to   = "r"
            "#,
        )
        .expect("a valid layout");
        assert_eq!(m.latin('р'), Some('r'));
        // untouched characters keep the built-in
        assert_eq!(m.latin('о'), Some('j'));
    }

    /// The invariant that protects every other user. Without it a config
    /// could rebind `.` and open the filter on a US keyboard.
    #[test]
    fn an_ascii_source_in_config_is_an_error() {
        let e = from_toml(
            r#"
            [keys.layouts.bad]
            from = "α."
            to   = "a/"
            "#,
        )
        .expect_err("ASCII source must be refused");
        let msg = format!("{e:#}");
        assert!(
            msg.contains('.'),
            "the error must name the character: {msg}"
        );
        assert!(msg.contains("bad"), "and the layout: {msg}");
    }

    #[test]
    fn a_mismatched_pair_is_an_error() {
        let e = from_toml(
            r#"
            [keys.layouts.short]
            from = "αβγ"
            to   = "ab"
            "#,
        )
        .expect_err("unequal lengths must be refused");
        let msg = format!("{e:#}");
        assert!(msg.contains('3') && msg.contains('2'), "{msg}");
    }

    /// Two layouts that disagree cannot both be live: nothing in the
    /// keystroke says which keyboard it came from.
    #[test]
    fn two_layouts_disagreeing_is_an_error() {
        let e = from_toml(
            r#"
            [keys.layouts.one]
            from = "α"
            to   = "a"
            [keys.layouts.two]
            from = "α"
            to   = "b"
            "#,
        )
        .expect_err("a conflict must be refused");
        let msg = format!("{e:#}");
        assert!(msg.contains("one") && msg.contains("two"), "{msg}");
    }

    /// The same character mapped the same way by two layouts is not a
    /// conflict — Russian and Ukrainian overlap almost entirely, and so
    /// will any two config layouts from the same script.
    #[test]
    fn two_layouts_agreeing_is_fine() {
        let m = from_toml(
            r#"
            [keys.layouts.one]
            from = "α"
            to   = "a"
            [keys.layouts.two]
            from = "αβ"
            to   = "ab"
            "#,
        )
        .expect("agreement is not a conflict");
        assert_eq!(m.latin('β'), Some('b'));
    }

    #[test]
    fn a_target_that_is_not_a_key_is_an_error() {
        assert!(
            from_toml(
                r#"
                [keys.layouts.bad]
                from = "α"
                to   = "λ"
                "#,
            )
            .is_err()
        );
    }

    /// A layout we have no table for must not be silently mistranslated.
    #[test]
    fn an_unknown_layout_maps_to_nothing() {
        for c in ['λ', 'ש', 'م', '˙'] {
            assert_eq!(map().latin(c), None);
        }
    }
}

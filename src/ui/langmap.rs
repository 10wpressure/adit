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

/// Sources, and the key each one sits on. Kept as parallel strings because
/// the pairing is the whole content of this module and a reader should be
/// able to check it by eye against a keyboard.
const LOWER_FROM: &str = "фисвуапршолдьтщзйкыіегмцчня";
const LOWER_TO: &str = "abcdefghijklmnopqrsstuvwxyz";
const UPPER_FROM: &str = "ФИСВУАПРШОЛДЬТЩЗЙКЫІЕГМЦЧНЯ";
const UPPER_TO: &str = "ABCDEFGHIJKLMNOPQRSSTUVWXYZ";

/// The Latin key `c` was produced by, if we know the layout it came from.
///
/// `None` for anything ASCII — an ASCII key is already itself — and for
/// characters from a layout with no table, which the caller reports rather
/// than swallowing.
pub fn latin(c: char) -> Option<char> {
    if c.is_ascii() {
        return None;
    }
    let mut pairs = LOWER_FROM
        .chars()
        .zip(LOWER_TO.chars())
        .chain(UPPER_FROM.chars().zip(UPPER_TO.chars()));
    pairs.find(|(from, _)| *from == c).map(|(_, to)| to)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(latin(c), None, "{c} was translated");
        }
    }

    #[test]
    fn the_keys_adit_binds() {
        // the leader map, the one that prompted this
        assert_eq!(latin('р'), Some('h'));
        assert_eq!(latin('о'), Some('j'));
        assert_eq!(latin('л'), Some('k'));
        assert_eq!(latin('д'), Some('l'));
        assert_eq!(latin('й'), Some('q'));
        assert_eq!(latin('з'), Some('p'));
        assert_eq!(latin('к'), Some('r'));
        assert_eq!(latin('и'), Some('b'));
        assert_eq!(latin('с'), Some('c'));
        // and the shifted pair the results pane uses
        assert_eq!(latin('Н'), Some('Y'));
        assert_eq!(latin('П'), Some('G'));
    }

    /// Ukrainian `і` and Russian `ы` share a key, which is why the table
    /// can cover three layouts at once.
    #[test]
    fn ukrainian_shares_the_russian_keys() {
        assert_eq!(latin('і'), Some('s'));
        assert_eq!(latin('ы'), Some('s'));
    }

    /// A layout we have no table for must not be silently mistranslated.
    #[test]
    fn an_unknown_layout_maps_to_nothing() {
        for c in ['λ', 'ש', 'م', '˙'] {
            assert_eq!(latin(c), None);
        }
    }
}

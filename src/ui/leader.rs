//! The leader key.
//!
//! One grouping mechanism, not several. adit's global keys were a flat set
//! of ad-hoc chords — `^E` run, `^P` profile, `^R` access, `^B` back — and
//! adding `^W` for pane moves would have made a fifth namespace used for
//! nothing else. In vim `^W` earns that because windows are a large command
//! family; here it would be four bindings.
//!
//! Two of those chords were also simply broken where adit is usually run:
//! tmux takes `^B` as its prefix, and Zellij takes `^P`, `^T`, `^N`, `^S`,
//! `^O`, `^G` and `^B` as mode keys. Neither ever reached us inside a
//! multiplexer. Space is claimed by no multiplexer, and Neovim's terminal
//! forwards it — it reserves only `^\^N`.
//!
//! The `^P`/`^R`/`^B` aliases are gone as of 2026-10-01: they duplicated
//! leader bindings, two never worked in a multiplexer, and `^P` was
//! wanted by completion. `^E` and `^C` are the only chords left, because
//! the leader is normal-mode only and both have to work while typing.
//!
//! Space is normal-mode only, as in vim. In insert mode you press `Esc`
//! first, which nvim users do without thinking.

use crate::db::Access;

/// What a leader key does. Kept as data so the hint bar and the dispatcher
/// cannot disagree about what is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    PaneLeft,
    PaneDown,
    PaneUp,
    PaneRight,
    /// `␣⇥` — the next pane round, for when you do not want to think
    /// about the layout
    NextPane,
    Profiles,
    SwapAccess,
    CancelQuery,
    /// one query older in the history ring
    HistoryBack,
    /// one newer, and past the newest back to the draft
    HistoryForward,
    /// the last status line, for pasting into a bug report
    CopyMessage,
    Quit,
}

/// The whole map, in the order the hint bar shows it.
pub const KEYS: &[(char, Cmd, &str)] = &[
    ('h', Cmd::PaneLeft, "left"),
    ('j', Cmd::PaneDown, "down"),
    ('k', Cmd::PaneUp, "up"),
    ('l', Cmd::PaneRight, "right"),
    ('p', Cmd::Profiles, "config"),
    ('r', Cmd::SwapAccess, "ro/rw"),
    ('c', Cmd::CancelQuery, "cancel"),
    // Deliberately not `u`: edtui's `u` undoes a character and this
    // replaces the whole buffer. One key doing both, chosen by state
    // nobody can see, is the worst available outcome.
    ('[', Cmd::HistoryBack, "older"),
    (']', Cmd::HistoryForward, "newer"),
    ('y', Cmd::CopyMessage, "message"),
    ('q', Cmd::Quit, "quit"),
];

/// `␣⇥`. Not in `KEYS`, which is keyed by character, because Tab is not
/// one — and bare Tab belongs to the editor now that it accepts a
/// completion.
pub const NEXT_PANE: Cmd = Cmd::NextPane;

pub fn lookup(c: char) -> Option<Cmd> {
    KEYS.iter().find(|(k, ..)| *k == c).map(|(_, cmd, _)| *cmd)
}

/// How the menu groups the bindings. The four directions and `⇥` collapse
/// into one entry — they all move between panes, and `hjkl` needs no
/// spelling out to anyone who wanted directional panes. The bar has to
/// fit beside a profile name and a status on an eighty-column terminal,
/// which is what `the_menu_fits_a_narrow_terminal` is for; it caught this
/// going over the moment `y` was added.
const MENU: &[(&str, &str)] = &[
    ("hjkl/↔/⇥", "pane"),
    ("p", "config"),
    ("r", "ro/rw"),
    ("c", "cancel"),
    ("[]", "past"),
    ("y", "msg"),
    ("q", "quit"),
];

/// What the hint bar shows while the leader is pending. Zellij's model:
/// press, read the bar, press the letter — a visible state rather than a
/// race against a timeout.
pub fn menu() -> String {
    MENU.iter()
        .map(|(k, what)| format!("{k} {what}"))
        .collect::<Vec<_>>()
        .join("  ")
}

/// The other access level, for `<space>r`.
pub fn other(access: Access) -> Access {
    match access {
        Access::ReadOnly => Access::ReadWrite,
        Access::ReadWrite => Access::ReadOnly,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_key_resolves() {
        for (c, cmd, _) in KEYS {
            assert_eq!(lookup(*c), Some(*cmd), "{c} is advertised but not bound");
        }
        assert_eq!(lookup('z'), None);
    }

    #[test]
    fn no_key_is_bound_twice() {
        let mut seen: Vec<char> = KEYS.iter().map(|(c, ..)| *c).collect();
        let before = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), before, "a leader key is bound twice");
    }

    /// Every binding has to be reachable from the menu, or it is a secret.
    /// The directions are grouped, so the check is per character.
    #[test]
    fn the_menu_mentions_every_bound_key() {
        let m = menu();
        for (c, ..) in KEYS {
            assert!(
                m.contains(*c),
                "{c} is bound but never shown; the bar is the only documentation"
            );
        }
    }

    /// It has to fit next to a profile name and a status on an 80-column
    /// terminal, or the thing meant to make keys discoverable is cut off.
    #[test]
    fn the_menu_fits_a_narrow_terminal() {
        assert!(menu().len() <= 72, "{} chars: {}", menu().len(), menu());
    }
}

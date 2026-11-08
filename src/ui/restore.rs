//! Putting the terminal back, on every way out.
//!
//! `ratatui::init()` turns on raw mode and switches to the alternate screen.
//! Leaving without undoing that hands the user a shell with no echo, no line
//! editing and no prompt, which `reset` is the only cure for.
//!
//! Three ways out, and only the first used to be covered: a clean return, an
//! error propagating out of the render loop with `?`, and a panic.
//!
//! adit also turns on bracketed paste, so that a paste arrives as one piece
//! of text rather than as keystrokes that run as commands. That is a
//! terminal mode too, and a shell left with it on wraps every paste in
//! `\e[200~`…`\e[201~`. So it is turned on by `take` and off by `give_back`,
//! the only ways in and out, and every path above goes through them.
//! Mouse capture is opt-in at `take` and always disabled during restoration.

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use std::cell::Cell;
use std::io::Write;

/// Take the terminal: raw mode, the alternate screen and bracketed paste.
/// Used at start and on the way back from `$EDITOR`, so the two cannot
/// drift apart.
pub fn take(mouse: bool) -> ratatui::DefaultTerminal {
    let terminal = ratatui::init();
    // a terminal that does not know the mode ignores it, and pastes then
    // arrive as keys, as they always did
    let _ = modes_on(&mut std::io::stdout(), mouse);
    terminal
}

/// Put back everything `take` changed. Errors are ignored: this runs on
/// the way out, possibly inside a panic, with nobody left to tell.
fn give_back() {
    let _ = modes_off(&mut std::io::stdout());
    ratatui::restore();
}

fn modes_on(out: &mut impl Write, mouse: bool) -> std::io::Result<()> {
    crossterm::execute!(out, EnableBracketedPaste)?;
    if mouse {
        crossterm::execute!(out, EnableMouseCapture)?;
    }
    Ok(())
}

fn modes_off(out: &mut impl Write) -> std::io::Result<()> {
    crossterm::execute!(out, DisableMouseCapture, DisableBracketedPaste)
}

pub struct Restore {
    armed: Cell<bool>,
    /// `give_back`, except in a test, where touching the real terminal
    /// would write escape codes into whatever runs `cargo test`
    give_back: fn(),
}

impl Restore {
    /// Installs a panic hook and returns a guard. Both are needed: the hook
    /// runs before the default one prints, so the message is not written to
    /// an alternate screen that is about to disappear; the guard covers the
    /// ordinary and error paths, where no hook fires.
    pub fn install() -> Self {
        Self::install_with(give_back)
    }

    fn install_with(give_back: fn()) -> Self {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            give_back();
            previous(info);
        }));
        Self {
            armed: Cell::new(true),
            give_back,
        }
    }

    /// Restore now rather than at the end of the scope, so anything printed
    /// afterwards — a cancellation that could not be confirmed, say — lands
    /// on the user's actual screen. Idempotent.
    ///
    /// Returns whether it did anything, which is what makes the arming
    /// testable without a terminal to look at.
    pub fn now(&self) -> bool {
        if self.armed.replace(false) {
            (self.give_back)();
            return true;
        }
        false
    }

    /// The terminal was taken again after a `now`, so the guard has
    /// something to put back once more.
    ///
    /// Without this, handing the terminal to `$EDITOR` and coming back
    /// left the guard spent: adit re-entered the alternate screen and
    /// then never left it, so the shell drew its prompt onto adit's last
    /// frame. It looked like a redraw bug and reproduced "only
    /// sometimes" — only in sessions where `␣p` had been pressed.
    pub fn rearm(&self) {
        self.armed.set(true);
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        self.now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    static GIVEN_BACK: AtomicUsize = AtomicUsize::new(0);

    fn counted() {
        GIVEN_BACK.fetch_add(1, Ordering::SeqCst);
    }

    /// On, and off again: a shell left in bracketed paste wraps every
    /// paste in `^[[200~`, which is as broken as a shell left in raw mode.
    #[test]
    fn terminal_modes_are_enabled_as_configured_and_released() {
        let mut on = Vec::new();
        modes_on(&mut on, false).unwrap();
        assert_eq!(on, b"\x1b[?2004h");
        let mut off = Vec::new();
        modes_off(&mut off).unwrap();
        assert!(off.ends_with(b"\x1b[?2004l"));
        let mut captured = Vec::new();
        modes_on(&mut captured, true).unwrap();
        assert!(
            captured
                .windows(b"\x1b[?1006h".len())
                .any(|w| w == b"\x1b[?1006h")
        );
        assert!(
            off.windows(b"\x1b[?1006l".len())
                .any(|w| w == b"\x1b[?1006l")
        );
    }

    /// One test, not two: the panic hook is process-global, so anything that
    /// swaps it has to put it back before another test looks. It counts
    /// rather than restores: the real thing leaves the alternate screen on
    /// the terminal running the tests.
    #[test]
    fn the_terminal_is_restored_on_every_path_and_panics_still_report() {
        let original = std::panic::take_hook();

        let seen = Arc::new(AtomicBool::new(false));
        let flag = seen.clone();
        std::panic::set_hook(Box::new(move |_| flag.store(true, Ordering::SeqCst)));

        let guard = Restore::install_with(counted);
        // restoring twice must be harmless: the explicit call and the drop
        // both run on a clean exit
        assert!(guard.now(), "the first restore did nothing");
        assert!(!guard.now(), "it restored twice");

        // and taking the terminal again arms it again, or adit leaves the
        // alternate screen up after `␣p`
        guard.rearm();
        assert!(guard.now(), "the guard stayed spent after rearm");

        let panicked = std::panic::catch_unwind(|| panic!("inside the tui")).is_err();
        drop(guard);

        std::panic::set_hook(original);
        // twice by `now`, once by the hook, and not again by the drop
        assert_eq!(GIVEN_BACK.load(Ordering::SeqCst), 3);
        assert!(panicked);
        assert!(
            seen.load(Ordering::SeqCst),
            "the previous hook was replaced instead of wrapped, so a panic \
             inside the TUI would restore the terminal and then say nothing"
        );
    }
}

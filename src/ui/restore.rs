//! Putting the terminal back, on every way out.
//!
//! `ratatui::init()` turns on raw mode and switches to the alternate screen.
//! Leaving without undoing that hands the user a shell with no echo, no line
//! editing and no prompt, which `reset` is the only cure for.
//!
//! Three ways out, and only the first used to be covered: a clean return, an
//! error propagating out of the render loop with `?`, and a panic.

use std::cell::Cell;

pub struct Restore {
    armed: Cell<bool>,
}

impl Restore {
    /// Installs a panic hook and returns a guard. Both are needed: the hook
    /// runs before the default one prints, so the message is not written to
    /// an alternate screen that is about to disappear; the guard covers the
    /// ordinary and error paths, where no hook fires.
    pub fn install() -> Self {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            ratatui::restore();
            previous(info);
        }));
        Self {
            armed: Cell::new(true),
        }
    }

    /// Restore now rather than at the end of the scope, so anything printed
    /// afterwards — a cancellation that could not be confirmed, say — lands
    /// on the user's actual screen. Idempotent.
    pub fn now(&self) {
        if self.armed.replace(false) {
            ratatui::restore();
        }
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
    use std::sync::atomic::{AtomicBool, Ordering};

    /// One test, not two: the panic hook is process-global, so anything that
    /// swaps it has to put it back before another test looks.
    #[test]
    fn the_terminal_is_restored_on_every_path_and_panics_still_report() {
        let original = std::panic::take_hook();

        let seen = Arc::new(AtomicBool::new(false));
        let flag = seen.clone();
        std::panic::set_hook(Box::new(move |_| flag.store(true, Ordering::SeqCst)));

        let guard = Restore::install();
        // restoring twice must be harmless: the explicit call and the drop
        // both run on a clean exit
        guard.now();
        guard.now();

        let panicked = std::panic::catch_unwind(|| panic!("inside the tui")).is_err();
        drop(guard);

        std::panic::set_hook(original);
        assert!(panicked);
        assert!(
            seen.load(Ordering::SeqCst),
            "the previous hook was replaced instead of wrapped, so a panic \
             inside the TUI would restore the terminal and then say nothing"
        );
    }
}

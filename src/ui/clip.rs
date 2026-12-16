//! Getting a value out of adit and into something else.
//!
//! Copying is always a deliberate keystroke. Nothing returned by a server is
//! ever put on the clipboard on its own — the scope rules that out, and
//! a tool that quietly replaces your clipboard with a query result is a tool
//! you stop trusting with a terminal.
//!
//! The native clipboard, not OSC52. OSC52 would also work over SSH, but it
//! fails silently when the terminal does not support it or strips it, and a
//! copy that reports success while doing nothing is worse than one that
//! says it failed. OSC52 as a fallback is worth adding when adit is
//! actually run over SSH.

use anyhow::{Context, Result};

/// Put `text` on the system clipboard.
///
/// A fresh handle each time rather than one held open: on X11 the clipboard
/// belongs to a live process, and holding the handle for the lifetime of the
/// app has its own failure modes. Copying is rare and human-paced, so the
/// cost does not matter.
pub fn copy(text: &str) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new().context("opening the clipboard")?;
    clipboard
        .set_text(text.to_owned())
        .context("writing to the clipboard")
}

/// What to say afterwards. The byte count is there because a cell can have
/// been cut by the retention budget, and a copy that silently hands over a
/// prefix is the same lie as a display that does.
pub fn describe(what: &str, text: &str, truncated: bool) -> String {
    format!(
        "copied {what} · {} bytes{}",
        text.len(),
        if truncated {
            " · cut by the size cap, this is not the whole value"
        } else {
            ""
        }
    )
}

/// As `describe`, for a row: the cap cuts cells, not rows, so a cut cell
/// can be anywhere in it, not only at the end.
pub fn describe_row(text: &str, cut: usize) -> String {
    let head = format!("copied row · {} bytes", text.len());
    match cut {
        0 => head,
        1 => format!("{head} · 1 cell cut by the size cap, this is not the whole row"),
        n => format!("{head} · {n} cells cut by the size cap, this is not the whole row"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_reports_its_size() {
        assert_eq!(describe("cell", "abc", false), "copied cell · 3 bytes");
    }

    /// The budget cuts long cells. Handing over the prefix without saying so
    /// would make the clipboard quietly wrong.
    #[test]
    fn a_cut_value_says_it_is_incomplete() {
        let cut = format!("{}{}", "x".repeat(10), crate::db::ELIDED);
        assert!(describe("cell", &cut, true).contains("not the whole value"));
        assert!(!describe("cell", &cut, false).contains("not the whole value"));
    }
}

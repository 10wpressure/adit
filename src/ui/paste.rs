//! A paste, as text.
//!
//! Without bracketed paste a terminal hands a paste over as keystrokes, and
//! every one of them goes through the key handling: a newline accepts an
//! open completion, `dd` in normal mode deletes a line, and a Cyrillic
//! letter is read as the key it sits on. With it, the paste arrives as one
//! `Event::Paste`, and this is where that text goes in — never through a
//! key binding.
//!
//! edtui has a paste handler of its own, and it is not used: it puts the
//! text on the clipboard first, which is the user's system clipboard here,
//! it inserts one column past the cursor in insert mode, and in search mode
//! it does nothing.

use edtui::actions::{AppendCharToSearch, InsertChar, LineBreak, SwitchMode};
use edtui::{EditorMode, EditorState};

/// The newlines a paste arrives with, made the one kind the editor knows.
/// A paste from a Windows file or an old Mac one would otherwise leave a
/// `\r` in the middle of the query.
pub fn lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// For a field that holds one line: the line breaks become spaces, which
/// is what a URL broken across two lines by a chat client wants back. The
/// one a copied line ends with goes, rather than becoming a space that
/// narrows a filter to nothing.
pub fn one_line(text: &str) -> String {
    lines(text).trim_end_matches('\n').replace('\n', " ")
}

/// Insert a paste into the editor, in whatever mode it is in, as one undo
/// step, and leave the mode as it was — as nvim does.
///
/// In normal mode the text goes after the cursor, like nvim's paste and
/// `p`. In visual mode it replaces the selection. In search mode it is
/// more of the pattern.
pub fn into_editor(ed: &mut EditorState, text: &str) {
    let mut text = lines(text);
    if text.is_empty() {
        return;
    }
    let mode = ed.mode;
    if mode == EditorMode::Search {
        for c in one_line(&text).chars() {
            ed.execute(AppendCharToSearch(c));
        }
        return;
    }

    // edtui keeps its undo snapshot behind the crate, and switching into
    // insert from anywhere else is the public act that takes one. It also
    // clamps the cursor to normal mode's limits, so the cursor is put back.
    let at = ed.cursor;
    ed.mode = EditorMode::Normal;
    ed.execute(SwitchMode(EditorMode::Insert));
    ed.cursor = at;

    let mut linewise = false;
    match mode {
        EditorMode::Visual => {
            if let Some(sel) = ed.selection.take() {
                let to_the_end = sel.end().row + 1 >= ed.lines.len();
                let _ = sel.extract_from(&mut ed.lines);
                ed.cursor = sel.start();
                if sel.line_mode {
                    ed.cursor.col = 0;
                    linewise = true;
                    // the rows are gone, and with nothing after them the
                    // paste needs a row of its own, not the one above
                    if to_the_end && ed.cursor.row >= ed.lines.len() {
                        ed.lines.push(Vec::new());
                    }
                }
            }
        }
        // after the character under the cursor, unless there is none
        EditorMode::Normal if row_len(ed) > 0 => ed.cursor.col += 1,
        _ => {}
    }
    // a linewise selection can take every row with it
    if ed.lines.is_empty() {
        ed.lines.push(Vec::new());
    }
    ed.cursor.row = ed.cursor.row.min(ed.lines.len() - 1);
    ed.cursor.col = ed.cursor.col.min(row_len(ed));
    // whole lines are replaced by lines: the row that followed the
    // selection is now under the cursor, and must not be joined on
    let parted = linewise && row_len(ed) > 0 && !text.ends_with('\n');
    if parted {
        text.push('\n');
    }

    for c in text.chars() {
        if c == '\n' {
            ed.execute(LineBreak(1));
        } else {
            ed.execute(InsertChar(c));
        }
    }
    if parted {
        ed.cursor.row -= 1;
        ed.cursor.col = row_len(ed);
    }

    if mode == EditorMode::Insert {
        ed.mode = EditorMode::Insert;
    } else {
        // normal mode rests on the last character pasted, not after it
        ed.mode = EditorMode::Normal;
        ed.selection = None;
        ed.cursor.col = ed
            .cursor
            .col
            .saturating_sub(1)
            .min(row_len(ed).saturating_sub(1));
    }
}

fn row_len(ed: &EditorState) -> usize {
    ed.lines.len_col(ed.cursor.row).unwrap_or_default()
}

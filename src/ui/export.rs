//! Copying results and writing explicit CSV or SQL exports.

use super::{App, clip, csv, whole};
use crate::db::QueryResult;
use std::borrow::Cow;

/// What `y` in the results pane copies: the failure when there is one,
/// in full, since the pane may have wrapped or cut it; otherwise the cell.
pub(super) fn yank_target(app: &App) -> Option<(&'static str, String, bool)> {
    match &app.result_error {
        Some(why) => Some(("error", why.clone(), false)),
        None => selected_cell(app).map(|c| {
            let cut = app
                .result
                .truncated_cells
                .contains(&(app.row, app.col_offset));
            ("cell", c.to_owned(), cut)
        }),
    }
}

/// The exact stored value under the results cursor, not the escaped form
/// that is drawn. Keeping the two apart is the reason cells are sanitised
/// at render time rather than on the way in.
pub(super) fn selected_cell(app: &App) -> Option<&str> {
    let row = app.result.rows.get(app.row)?;
    row.get(app.col_offset).map(String::as_str)
}

/// The row under the cursor, tab separated so it pastes into a
/// spreadsheet and survives commas, and how many of its cells the size cap
/// cut. A cell holding a tab or a line break is quoted, as spreadsheets
/// read a pasted one, so it stays one cell rather than becoming two.
pub(super) fn selected_row(app: &App) -> Option<(String, usize)> {
    let row = app.result.rows.get(app.row)?;
    let cut = app
        .result
        .truncated_cells
        .iter()
        .filter(|&&(row, _)| row == app.row)
        .count();
    let cells: Vec<Cow<str>> = row.iter().map(|c| tsv_field(c)).collect();
    Some((cells.join("\t"), cut))
}

/// Quoted only when it has to be: a cell that is plain text pastes as
/// itself, quotes and all.
fn tsv_field(s: &str) -> Cow<'_, str> {
    if s.contains(['\t', '\n', '\r']) || s.starts_with('"') {
        Cow::Owned(format!("\"{}\"", s.replace('"', "\"\"")))
    } else {
        Cow::Borrowed(s)
    }
}

/// Copy the row under the cursor, and say how many of its cells are not
/// whole: one cut cell anywhere in the row makes the copy a prefix of it.
pub(super) fn copy_row(app: &mut App) {
    let Some((text, cut)) = selected_row(app) else {
        app.status = "no row selected".into();
        return;
    };
    app.status = match clip::copy(&text) {
        Ok(()) => clip::describe_row(&text, cut),
        Err(e) => format!("could not copy: {}", whole(&e)),
    };
}

/// Copy, and say what happened either way. A silent copy is indistinguishable
/// from a failed one.
pub(super) fn copy_to_clipboard(app: &mut App, what: &str, text: &str, cut: bool) {
    app.status = match clip::copy(text) {
        Ok(()) => clip::describe(what, text, cut),
        Err(e) => format!("could not copy: {}", whole(&e)),
    };
}

/// The whole result as CSV, on the clipboard.
pub(super) fn export_clipboard(app: &mut App) {
    if app.result.columns.is_empty() {
        app.status = "nothing to export".into();
        return;
    }
    let text = csv::encode(&app.result);
    let rows = app.result.rows.len();
    let bytes = text.len();
    app.status = match clip::copy(&text) {
        Ok(()) => with_caveats(
            format!("copied {rows} rows as CSV · {bytes} bytes"),
            &app.result,
        ),
        Err(e) => format!("could not copy: {}", whole(&e)),
    };
}

/// The whole result as CSV, in a file beside wherever adit was started.
pub(super) fn export_file(app: &mut App) {
    if app.result.columns.is_empty() {
        app.status = "nothing to export".into();
        return;
    }
    let text = csv::encode(&app.result);
    let rows = app.result.rows.len();
    let dir = std::env::current_dir().unwrap_or_else(|_| ".".into());
    app.status = match write_new(&dir, &csv::filename(&app.result_from, "csv"), &text) {
        Ok(path) => with_caveats(format!("wrote {rows} rows to {path}"), &app.result),
        Err(e) => format!("could not write: {}", whole(&e)),
    };
}

/// Never over an existing file. The name carries a timestamp to the
/// second, so a collision means two exports in the same second rather than
/// anything sinister — but silently replacing a file the user exported
/// moments ago is not a thing a tool should do.
pub(super) fn write_new(dir: &std::path::Path, name: &str, text: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    use std::io::Write;
    for attempt in 0..100 {
        let path = match attempt {
            0 => dir.join(name),
            n => {
                // `name-1.sql`, not `name.sql-1`: an extension a tool can
                // recognise is the point of writing a file at all
                let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
                dir.join(format!("{stem}-{n}.{ext}"))
            }
        };
        match std::fs::File::create_new(&path) {
            Ok(mut f) => {
                f.write_all(text.as_bytes())
                    .with_context(|| format!("writing {}", path.display()))?;
                return Ok(path.display().to_string());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!("creating {}", path.display())));
            }
        }
    }
    anyhow::bail!("100 files with that name already exist")
}

pub(super) fn with_caveats(head: String, r: &QueryResult) -> String {
    let mut caveats = csv::caveats(r);
    caveats.extend(csv::null_caveat(r).map(String::from));
    if caveats.is_empty() {
        head
    } else {
        format!("{head} · {}", caveats.join(" · "))
    }
}

/// `␣w`: write the query to a file beside you.
///
/// adit keeps queries in memory on purpose — see `ui::history` — so this
/// is the way one leaves. A generated name in the directory adit was run
/// from, like the CSV export, so there is no filename to invent and no
/// text input to build; never over an existing file.
pub(super) fn write_query(app: &mut App) {
    let sql = app.sql();
    if sql.trim().is_empty() {
        app.status = "nothing to write".into();
        return;
    }
    let Ok(dir) = std::env::current_dir() else {
        app.status = "cannot tell what directory adit is in".into();
        return;
    };
    let name = csv::filename(&app.active, "sql");
    app.status = match write_new(&dir, &name, &sql) {
        Ok(path) => {
            app.saved_sql = sql;
            format!("wrote {path}")
        }
        Err(e) => whole(&e),
    };
}

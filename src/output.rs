//! Shared CSV encoding and warnings about incomplete query results.
//!
//! Fields use RFC 4180 quoting with LF row endings. CSV renders SQL NULL
//! and the text NULL identically. Only CSV callers add the null warning.
//! All clients share the other warnings, including JSON and the desktop grid.

use crate::db::QueryResult;

/// The whole result — every row retained and every column, not the window
/// currently on screen. An export is not a screenshot.
pub fn encode_csv(r: &QueryResult) -> String {
    let mut out = String::new();
    let header: Vec<&str> = r.columns.iter().map(|(n, _)| n.as_str()).collect();
    push_row(&mut out, header.into_iter());
    for row in &r.rows {
        push_row(&mut out, row.iter().map(String::as_str));
    }
    out
}

/// Append a CSV record with LF termination and standard quoting.
pub fn push_row<'a>(out: &mut String, cells: impl Iterator<Item = &'a str>) {
    let mut cells = cells.peekable();
    let Some(first) = cells.next() else {
        return;
    };
    // A single empty field must survive readers that skip blank lines.
    if first.is_empty() && cells.peek().is_none() {
        out.push_str("\"\"");
    } else {
        push_field(out, first);
    }
    for cell in cells {
        out.push(',');
        push_field(out, cell);
    }
    out.push('\n');
}

/// Quote only when the field would otherwise be ambiguous, which keeps the
/// common case readable, and double any quote inside — the one escape RFC
/// 4180 has.
fn push_field(out: &mut String, s: &str) {
    if s.contains([',', '"', '\n', '\r']) {
        out.push('"');
        for c in s.chars() {
            if c == '"' {
                out.push('"');
            }
            out.push(c);
        }
        out.push('"');
    } else {
        out.push_str(s);
    }
}

/// Said beside a CSV holding a real NULL, which reads exactly as the text
/// `NULL` does. Not one of `caveats`, which JSON carries too, and JSON
/// spells NULL as null.
pub fn null_caveat(r: &QueryResult) -> Option<&'static str> {
    r.nulls
        .iter()
        .any(|row| !row.is_empty())
        .then_some("SQL NULL is written as NULL, the same as the text NULL")
}

/// What this export is not, in the user's words. Empty when it is the
/// whole truth.
pub fn caveats(r: &QueryResult) -> Vec<String> {
    let mut out = Vec::new();
    if r.truncated {
        // Both streaming paths check the row count before accepting the next row.
        let limit = if r.rows.len() == crate::db::ROW_CAP {
            format!("row cap ({} rows)", crate::db::ROW_CAP)
        } else {
            format!(
                "byte cap ({} MiB)",
                crate::db::TOTAL_BYTES_CAP / (1024 * 1024)
            )
        };
        out.push(format!(
            "stopped at the {limit} — this is not the whole result"
        ));
    }
    if r.cancelled {
        out.push("cancelled — this is a prefix".into());
    }
    if !r.truncated_cells.is_empty() {
        out.push("some cells were cut by the size cap".into());
    }
    for (col, n) in r.unreadable_columns() {
        if let Some((name, kind)) = r.columns.get(col) {
            let (what, verb) = if n == 1 {
                ("1 value".to_string(), "is")
            } else {
                (format!("{n} values"), "are")
            };
            out.push(format!(
                "{what} of {name} ({kind}) could not be read and {verb} left out; \
                 cast the column to text in the query to see them"
            ));
        }
    }
    for (col, n) in r.not_text_columns() {
        if let Some((name, kind)) = r.columns.get(col) {
            let (what, verb) = if n == 1 {
                ("1 value".to_string(), "holds")
            } else {
                (format!("{n} values"), "hold")
            };
            out.push(format!(
                "{what} of {name} ({kind}) {verb} bytes that are not UTF-8, shown as \u{FFFD}; \
                 hex() in the query shows them exactly"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(columns: &[&str], rows: &[&[&str]]) -> QueryResult {
        QueryResult {
            columns: columns
                .iter()
                .map(|c| ((*c).to_string(), "text".to_string()))
                .collect(),
            rows: rows
                .iter()
                .map(|r| r.iter().map(|c| (*c).to_string()).collect())
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn the_header_is_the_column_names() {
        let r = result(&["id", "name"], &[&["1", "alpha"]]);
        assert_eq!(encode_csv(&r), "id,name\n1,alpha\n");
    }

    /// The three characters that make a field ambiguous, and the one
    /// escape there is.
    #[test]
    fn ambiguous_fields_are_quoted() {
        let r = result(
            &["a"],
            &[
                &["plain"],
                &["has,comma"],
                &["has\"quote"],
                &["has\nnewline"],
                &["has\rreturn"],
            ],
        );
        assert_eq!(
            encode_csv(&r),
            "a\nplain\n\"has,comma\"\n\"has\"\"quote\"\n\"has\nnewline\"\n\"has\rreturn\"\n"
        );
    }

    /// A quote inside a quoted field doubles. Getting this wrong produces
    /// a file that parses, with the columns after it shifted.
    #[test]
    fn a_quote_doubles_rather_than_escaping() {
        let r = result(&["a"], &[&["say \"hi\", then go"]]);
        assert_eq!(encode_csv(&r), "a\n\"say \"\"hi\"\", then go\"\n");
    }

    #[test]
    fn an_empty_result_is_still_a_header() {
        let r = result(&["id"], &[]);
        assert_eq!(encode_csv(&r), "id\n");
        assert_eq!(encode_csv(&QueryResult::default()), "");
    }

    /// Every way the export can be less than the truth has to announce
    /// itself; a silent partial export is the failure this is guarding.
    #[test]
    fn every_kind_of_incompleteness_is_reported() {
        let whole = caveats(&result(&["a"], &[&["x"]]));
        assert!(whole.is_empty(), "a complete export caveated: {whole:?}");

        let mut capped = result(&["a"], &[&["x"]]);
        capped.truncated = true;
        assert!(caveats(&capped)[0].contains("byte cap"));

        let mut cancelled = result(&["a"], &[&["x"]]);
        cancelled.cancelled = true;
        assert_eq!(caveats(&cancelled).len(), 1);

        let marker = format!("long{}", crate::db::ELIDED);
        let mut cut = result(&["a"], &[&[&marker]]);
        assert_eq!(caveats(&cut), [] as [String; 0]);
        cut.truncated_cells.push((0, 0));
        assert_eq!(caveats(&cut).len(), 1);

        let mut all = cut;
        all.truncated = true;
        all.cancelled = true;
        assert_eq!(caveats(&all).len(), 3, "all three must be reported at once");
    }
}

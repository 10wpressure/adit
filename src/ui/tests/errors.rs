//! Every error reaches the screen through `reason` or `whole`.
//!
//! Both cut out every secret this process has resolved. The other ways
//! of turning an error into text — `{e:#}`, `e.to_string()`, a raw
//! `error::chain` — do not, and each was in use: the picker's table
//! index printed `e.to_string()`, which is also only the outermost
//! context, and the picker's preview printed `{e:#}`. They were safe
//! only where the error happened to come from `conn::open`, which scrubs
//! its own; nothing said a later one must.

/// A secret no library would have, cut out by both helpers wherever it
/// sits in the chain.
#[test]
fn both_helpers_cut_out_a_resolved_secret() {
    crate::db::remember_secrets(&["CanaryS3cretForTheUi".into()]);
    let e = anyhow::anyhow!("tls: bad key CanaryS3cretForTheUi")
        .context("connecting to h")
        .context("running query");
    for (how, text) in [
        ("reason", crate::ui::reason(&e)),
        ("whole", crate::ui::whole(&e)),
    ] {
        assert!(!text.contains("CanaryS3cret"), "{how}: {text}");
        assert!(
            text.contains("tls: bad key …"),
            "{how} lost the cause: {text}"
        );
    }
    assert!(
        crate::ui::whole(&e).starts_with("running query: connecting to h"),
        "whole lost adit's contexts: {}",
        crate::ui::whole(&e)
    );
}

/// The non-test code of every file that shows errors, with no other way
/// of wording one left in it.
#[test]
fn every_error_is_worded_by_reason_or_whole() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![
        root.join("main.rs"),
        root.join("query.rs"),
        root.join("catalog_cli.rs"),
    ];
    let mut stack = vec![root.join("ui")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("src/ui").flatten() {
            let path = entry.path();
            if path.is_dir() {
                // the tests word errors to assert on them
                if path.file_name().is_some_and(|n| n != "tests") {
                    stack.push(path);
                }
            } else if path.extension().is_some_and(|x| x == "rs") {
                files.push(path);
            }
        }
    }
    let mut found = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path).expect("a source file");
        let code = text.split("#[cfg(test)]").next().unwrap_or_default();
        for (n, line) in code.lines().enumerate() {
            let line = line.trim_start();
            // prose about the patterns, and the one place that may chain
            if line.starts_with("//") || line.contains("scrub_known(") {
                continue;
            }
            // `{e}` is left to review rather than scanned: it is also how a
            // file's or a terminal's own error is worded, and those carry
            // no secret. It is no less wrong for a database error — only
            // the outermost context, unscrubbed — which is how the cancel
            // on exit printed one.
            if [":#}", "{e:?}", "error::chain("]
                .iter()
                .any(|p| line.contains(p))
                || to_string_of_e(line)
            {
                found.push(format!("{}:{}: {line}", path.display(), n + 1));
            }
        }
    }
    assert!(
        found.is_empty(),
        "word these with ui::reason or ui::whole:\n{}",
        found.join("\n")
    );
}

/// `e.to_string()` on an error named `e`, not `name.to_string()`.
fn to_string_of_e(line: &str) -> bool {
    line.match_indices("e.to_string()").any(|(i, _)| {
        !line[..i]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

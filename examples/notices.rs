//! Generate release notices from a fresh, versioned cargo vendor directory.
//! See CONTRIBUTING.md. This tool is not part of either installed binary.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Deserialize)]
struct Checksums {
    files: BTreeMap<String, String>,
}

fn graph(target: &str, binary: &str) -> Result<BTreeSet<String>> {
    let mut cargo = Command::new("cargo");
    cargo.args([
        "tree",
        "--frozen",
        "--target",
        target,
        "--edges",
        "normal,build",
        "--prefix",
        "none",
        "--format",
        "{p}|{l}",
    ]);
    match binary {
        "adit" => {}
        "adit-gui" if target.ends_with("-apple-darwin") => {
            cargo.args(["--features", "gui"]);
        }
        _ => bail!("expected adit or the macOS adit-gui"),
    }
    let out = cargo.output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut packages = BTreeSet::new();
    for line in std::str::from_utf8(&out.stdout)?.lines() {
        let (package, license) = line
            .trim_end_matches(" (*)")
            .split_once('|')
            .context("cargo tree output")?;
        let (name, version) = package.split_once(" v").context("package version")?;
        if name == env!("CARGO_PKG_NAME") {
            continue;
        }
        let version = version.trim_end_matches(" (proc-macro)");
        ensure!(
            !version.contains(' ') && !license.is_empty(),
            "review dependency {line}"
        );
        packages.insert(format!("{name}-{version}|{license}"));
    }
    ensure!(!packages.is_empty(), "empty cargo tree");
    Ok(packages)
}

fn notice(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    !matches!(name.rsplit_once('.'), Some((_, "rs" | "svg")))
        && [
            "license",
            "licence",
            "unlicense",
            "notice",
            "copyright",
            "copying",
            "authors",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn supplement(id: &str, license: &str) -> Result<String> {
    let list = fs::read_to_string("dev/notice-fallbacks.txt")?;
    let (_, attribution) = list
        .lines()
        .filter_map(|s| s.split_once(' '))
        .find(|(k, _)| *k == id)
        .with_context(|| format!("review missing upstream license for {id}"))?;
    if attribution == "Apache-2.0" {
        ensure!(license.contains("Apache-2.0"), "review {id}");
        return Ok("Apache-2.0. See the accompanying LICENSE-APACHE.".into());
    }
    ensure!(license == "MIT", "review {id}");
    let mit = fs::read_to_string("LICENSE-MIT")?;
    let start = mit
        .find("Permission is hereby granted")
        .context("MIT terms")?;
    let credit = attribution.replace(" | ", "\n");
    Ok(format!("MIT License\n\n{credit}\n\n{}", &mit[start..]))
}

fn main() -> Result<()> {
    let [_, target, binary, vendor, output] = std::env::args()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| anyhow::anyhow!("usage: notices TARGET BINARY VENDOR NEW_DIRECTORY"))?;
    let packages = graph(&target, &binary)?;
    let dest = Path::new(&output);
    fs::create_dir(dest)?;
    let sources = dest.join("sources");
    fs::create_dir(&sources)?;
    let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut report =
        format!("{binary} for {target}\n\nDependencies including build tools and macros\n");
    for package in &packages {
        let (id, license) = package.split_once('|').context("missing license")?;
        let root = Path::new(&vendor).join(id);
        let manifest = root.join(".cargo-checksum.json");
        let sums: Checksums =
            serde_json::from_slice(&fs::read(&manifest).with_context(|| id.to_owned())?)?;
        ensure!(
            sums.files.keys().all(|file| Path::new(file)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))),
            "invalid path in {id}"
        );
        let mut found = false;
        for file in sums.files.keys().filter(|p| notice(Path::new(p))) {
            let path = root.join(file);
            let text = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
            ensure!(!text.trim().is_empty(), "empty notice in {id}/{file}");
            found |= !file.contains('/') && file != "LICENSE-LUCIDE";
            texts.entry(text).or_default().push(format!("{id}/{file}"));
        }
        if !found {
            texts
                .entry(supplement(id, license)?)
                .or_default()
                .push(id.to_owned());
        }
        write!(report, "\n{id}  {license}")?;
        // ring includes third-party notices in source file headers. Keep them intact.
        if license == "MPL-2.0" || id.starts_with("ring-") || id.starts_with("seahash-") {
            let dir = sources.join(id);
            for file in sums.files.keys() {
                let to = dir.join(file);
                fs::create_dir_all(to.parent().context("missing parent")?)?;
                fs::copy(root.join(file), to)?;
            }
            write!(report, "  (source included in sources/{id}/)")?;
        }
    }
    for (text, files) in texts {
        write!(report, "\n\n---\n{}\n\n{text}", files.join("\n"))?;
    }
    fs::write(dest.join("THIRD-PARTY-NOTICES.txt"), report)?;
    println!("{} packages for {binary} on {target}", packages.len());
    Ok(())
}

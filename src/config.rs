//! Profiles and secret resolution.
//!
//! The config file never contains a secret. It contains a *reference* to
//! one, resolved at connect time — never at load time, so opening the app
//! with several profiles does not trigger a queue of GPG prompts.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A resolved credential. Deliberately not `Debug`-printable.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// The config spelling of an access level. Separate from `db::Access`
/// because that one is a fact about an open connection and this is a wish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DefaultAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

impl DefaultAccess {
    pub fn is_read_only(self) -> bool {
        self == DefaultAccess::ReadOnly
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    ClickHouse,
    Postgres,
    MySql,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Profile {
    pub backend: Backend,
    pub url: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub database: String,
    /// Shell command whose stdout is the password, e.g.
    /// `gopass show -o db/analytics`. Run at connect time only.
    #[serde(default)]
    pub password_command: Option<String>,
    /// Environment variable holding the password.
    #[serde(default)]
    pub password_env: Option<String>,
    /// Refuse writes. Unset means "whatever `default_access` says", so a
    /// profile only carries this when it differs from the rest.
    #[serde(default)]
    pub read_only: Option<bool>,
    /// Mark this profile as production in the UI. Left unset, it is inferred
    /// from the profile name, because the profile most likely to be
    /// unmarked is the one somebody added in a hurry.
    #[serde(default)]
    pub production: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub default_profile: Option<String>,
    /// What a profile gets when it does not say. Read-only, because the
    /// wrong default here is a write to the wrong database, and the right
    /// one costs a keystroke to undo.
    #[serde(default)]
    pub default_access: DefaultAccess,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

impl Config {
    /// `$XDG_CONFIG_HOME/adit` or `~/.config/adit` when present, else the
    /// platform default. Terminal tools live in `~/.config` even on macOS,
    /// where `dirs` would otherwise pick Application Support.
    pub fn path() -> PathBuf {
        if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(x).join("adit/config.toml");
        }
        if let Some(home) = dirs::home_dir() {
            let xdg = home.join(".config/adit/config.toml");
            if xdg.exists() {
                return xdg;
            }
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("adit/config.toml")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        warn_if_world_readable(path);
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Pick a profile by name, falling back to `default_profile`, then to the
    /// only profile if there is exactly one.
    pub fn select(&self, name: Option<&str>) -> Result<(&str, &Profile)> {
        let chosen = name
            .map(str::to_owned)
            .or_else(|| self.default_profile.clone())
            .or_else(|| match self.profiles.len() {
                1 => self.profiles.keys().next().cloned(),
                _ => None,
            });
        let Some(chosen) = chosen else {
            bail!(
                "no profile given and no default_profile set; available: {}",
                self.names().join(", ")
            )
        };
        match self.profiles.get_key_value(chosen.as_str()) {
            Some((k, p)) => Ok((k.as_str(), p)),
            None => bail!(
                "unknown profile {chosen:?}; available: {}",
                self.names().join(", ")
            ),
        }
    }

    /// Whether `name` should open read-only, config only — a session choice
    /// made with `^R` is layered on top of this by the registry.
    pub fn read_only(&self, name: &str) -> bool {
        self.profiles
            .get(name)
            .and_then(|p| p.read_only)
            .unwrap_or_else(|| self.default_access.is_read_only())
    }

    pub fn names(&self) -> Vec<&str> {
        self.profiles.keys().map(String::as_str).collect()
    }
}

impl Profile {
    /// Whether to shout about this profile. The name heuristic is deliberately
    /// broad: a false positive costs a red label, a false negative costs a
    /// write to production.
    pub fn is_production(&self, name: &str) -> bool {
        self.production.unwrap_or_else(|| {
            let haystack = format!("{name} {}", self.url).to_ascii_lowercase();
            ["prod", "live", "master"]
                .iter()
                .any(|needle| haystack.contains(needle))
        })
    }

    /// Resolve the credential. Called when connecting, never when loading.
    pub fn resolve_password(&self) -> Result<Secret> {
        if let Some(var) = &self.password_env {
            let v = std::env::var(var).with_context(|| format!("password_env {var} is not set"))?;
            return Ok(Secret(v));
        }
        if let Some(cmd) = &self.password_command {
            return run_password_command(cmd);
        }
        Ok(Secret(String::new()))
    }
}

fn run_password_command(cmd: &str) -> Result<Secret> {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .with_context(|| format!("running password_command: {cmd}"))?;
    if !out.status.success() {
        // stderr may name the secret store entry; the value itself is not here
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("password_command failed ({}): {}", out.status, err.trim());
    }
    let v = String::from_utf8(out.stdout)
        .context("password_command produced non-utf8 output")?
        .trim_end_matches(['\n', '\r'])
        .to_string();
    if v.is_empty() {
        bail!("password_command produced no output: {cmd}");
    }
    Ok(Secret(v))
}

#[cfg(unix)]
fn warn_if_world_readable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(m) = std::fs::metadata(path) {
        let mode = m.permissions().mode() & 0o077;
        if mode != 0 {
            eprintln!(
                "adit: {} is readable by others (mode {:o}); chmod 600 it",
                path.display(),
                m.permissions().mode() & 0o777
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_world_readable(_: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
default_profile = "ch-dev"

[profiles.ch-dev]
backend = "clickhouse"
url = "http://127.0.0.1:18123"
user = "adit"
database = "adit_dev"
password_command = "printf hunter2"

[profiles.prod]
backend = "mysql"
url = "http://db.example:3306"
read_only = true
password_env = "ADIT_TEST_PW"
"#;

    fn cfg() -> Config {
        toml::from_str(SAMPLE).unwrap()
    }

    #[test]
    fn secret_never_prints_itself() {
        let s = Secret("hunter2".into());
        assert_eq!(format!("{s:?}"), "Secret([redacted])");
        assert_eq!(format!("{s}"), "[redacted]");
        assert!(!format!("{s:?} {s}").contains("hunter2"));
        assert_eq!(s.expose(), "hunter2");
    }

    #[test]
    fn profile_selection_prefers_argument_then_default() {
        let c = cfg();
        assert_eq!(c.select(Some("prod")).unwrap().0, "prod");
        assert_eq!(c.select(None).unwrap().0, "ch-dev");
        assert!(c.select(Some("nope")).is_err());
    }

    #[test]
    fn read_only_and_backend_parse() {
        let c = cfg();
        let (_, p) = c.select(Some("prod")).unwrap();
        assert_eq!(p.read_only, Some(true));
        assert_eq!(p.backend, Backend::MySql);
        let (_, d) = c.select(Some("ch-dev")).unwrap();
        assert_eq!(d.read_only, None);
        assert_eq!(d.backend, Backend::ClickHouse);
    }

    /// Loading must not run password commands — four profiles must not mean
    /// four GPG prompts at startup.
    #[test]
    fn loading_resolves_nothing() {
        let dir = std::env::temp_dir().join(format!("adit-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("ran");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[profiles.p]\nbackend = \"clickhouse\"\nurl = \"u\"\npassword_command = \"touch {}\"\n",
                marker.display()
            ),
        )
        .unwrap();

        let c = Config::load(&path).unwrap();
        assert!(!marker.exists(), "load() must not run password_command");

        let (_, p) = c.select(Some("p")).unwrap();
        p.resolve_password().ok();
        assert!(marker.exists(), "resolve_password() should run it");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn password_command_output_is_trimmed() {
        let p = Profile {
            backend: Backend::ClickHouse,
            url: String::new(),
            user: String::new(),
            database: String::new(),
            password_command: Some("printf 'hunter2\\n'".into()),
            password_env: None,
            read_only: Some(false),
            production: None,
        };
        assert_eq!(p.resolve_password().unwrap().expose(), "hunter2");
    }

    #[test]
    fn empty_password_command_output_is_an_error() {
        let p = Profile {
            backend: Backend::ClickHouse,
            url: String::new(),
            user: String::new(),
            database: String::new(),
            password_command: Some("true".into()),
            password_env: None,
            read_only: Some(false),
            production: None,
        };
        assert!(p.resolve_password().is_err());
    }
}

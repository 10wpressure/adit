//! Profiles and secret resolution.
//!
//! The config file never contains a secret. It contains a *reference* to
//! one, resolved at connect time — never at load time, so opening the app
//! with several profiles does not trigger a queue of GPG prompts.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    Sqlite,
    Redis,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub backend: Backend,
    /// SCAN exposes names even beyond the ACL key patterns.
    #[serde(default)]
    pub redis_allow_scan: bool,
    /// Every field below comes in three spellings: the value, a `_command`
    /// whose stdout is the value, or a `_env` naming a variable that holds
    /// it. Exactly one per field; two is a config bug and says so at load.
    ///
    /// The password has no literal spelling on purpose. A URL does, because
    /// a throwaway `postgres://u:p@localhost/db` for a local stack is not
    /// worth a secret store — but a URL that embeds a password is a
    /// credential value, so a real one belongs in `url_command`.
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub url_command: Option<String>,
    #[serde(default)]
    pub url_env: Option<String>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub user_command: Option<String>,
    #[serde(default)]
    pub user_env: Option<String>,
    /// e.g. `gopass show -o db/analytics`. Run at connect time only.
    #[serde(default)]
    pub password_command: Option<String>,
    #[serde(default)]
    pub password_env: Option<String>,
    #[serde(default)]
    pub database: String,
    /// Refuse writes. Unset means "whatever `default_access` says", so a
    /// profile only carries this when it differs from the rest.
    #[serde(default)]
    pub read_only: Option<bool>,
    /// Mark this profile as production in the UI. Left unset, it is inferred
    /// from the profile name, because the profile most likely to be
    /// unmarked is the one somebody added in a hurry.
    #[serde(default)]
    pub production: Option<bool>,
    /// The `[groups.<name>]` this profile sits under in the tree. A group
    /// needs no table of its own to exist; one with a table may make its
    /// members read-only or production, and a member can only be stricter
    /// than its group, never looser.
    #[serde(default)]
    pub group: Option<String>,
}

/// `[groups.<name>]`: what every member of a group is, at least.
///
/// Only the two settings where "at least" means something. Each can make
/// a member stricter and neither can make one looser: a production
/// profile added in a hurry, copied from a dev one and dropped into the
/// prod group, is protected by being there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub production: Option<bool>,
}

/// One keyboard layout, as the characters it produces and the keys those
/// sit on. See `ui::langmap` for why adit needs to know.
///
/// Both strings are read character by character and paired in order, so
/// they must be the same length. Include the shifted characters too — they
/// are separate characters, and a layout that only maps the lowercase ones
/// leaves `G` and `Y` unreachable.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    /// what your keyboard sends
    pub from: String,
    /// the key each one sits on, on a US keyboard
    pub to: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    /// How many queries to keep. In memory only — nothing is written
    /// to disk, because a query can hold an inlined credential and
    /// this config design exists to keep those out of files.
    #[serde(default = "default_history_limit")]
    pub limit: usize,
}

fn default_history_limit() -> usize {
    100
}

impl Default for History {
    fn default() -> Self {
        Self {
            limit: default_history_limit(),
        }
    }
}

fn default_focus_query() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tree {
    /// Close the previous database or schema when another is opened, so
    /// only one path is unfolded at a time.
    ///
    /// Off by default: closing something the user opened is the kind of
    /// help that is infuriating when it guesses wrong. On a server with
    /// twenty-five databases it is the difference between a tree and a
    /// scroll, which is why it exists at all.
    #[serde(default)]
    pub fold_others: bool,

    /// Move to the query pane when a table is opened.
    ///
    /// On by default: `⏎` on a table writes a `SELECT` and runs it, and
    /// the next thing you want is almost always to edit that query — add a
    /// `WHERE`, change the limit. Leaving the cursor in the tree means the
    /// pane that just changed is not the pane you are in. Browsing a schema
    /// without editing is the rarer trip, and it costs those people one
    /// line of config.
    #[serde(default = "default_focus_query")]
    pub focus_query: bool,

    /// The order groups are drawn in. Groups not named here follow,
    /// alphabetically; profiles in no group come last.
    #[serde(default)]
    pub group_order: Vec<String>,
}

impl Default for Tree {
    fn default() -> Self {
        Self {
            fold_others: false,
            focus_query: default_focus_query(),
            group_order: Vec::new(),
        }
    }
}

/// `[theme]`. Absent means the terminal's own colours, which is the
/// default and not a placeholder — see `ui::theme`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Theme {
    /// one of `ui::theme::BUILT_IN`
    #[serde(default)]
    pub name: Option<String>,
    /// per-role overrides, applied on top of `name` or of the default.
    /// Keyed by role rather than by widget: a widget asks the palette for
    /// meaning, so there is one place each colour is decided.
    #[serde(default)]
    pub colors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keys {
    /// Added to the built-in Cyrillic table rather than replacing it. An
    /// entry here wins for the characters it names, so a layout that
    /// disagrees with the built-in can correct it by listing those keys.
    #[serde(default)]
    pub layouts: BTreeMap<String, Layout>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mouse {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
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
    #[serde(default)]
    pub groups: BTreeMap<String, Group>,
    #[serde(default)]
    pub keys: Keys,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub tree: Tree,
    #[serde(default)]
    pub history: History,
    #[serde(default)]
    pub mouse: Mouse,
}

/// The commented reference config, compiled in.
///
/// The same bytes as `docs/config.example.toml` rather than a second
/// copy: a generator and a shipped example that drift apart is worse
/// than having only one of them.
pub const EXAMPLE: &str = include_str!("../docs/config.example.toml");

/// A TOML parse error as where it is and what is wrong, never the line.
///
/// `toml` and `toml_edit` both quote the offending line under a caret. A
/// config is parsed before any secret has been resolved, so nothing can cut
/// one out later, and the line may be a url with a password in it:
/// `url = "postgres://u:pw@h/db` without its closing quote printed `pw` on
/// stderr, and under `-f json` on stdout. The line and column are what
/// fixing the file needs. A url the message itself names is redacted too.
pub(crate) fn parse_failure(
    path: &Path,
    text: &str,
    span: Option<std::ops::Range<usize>>,
    message: &str,
) -> anyhow::Error {
    let at = span
        .and_then(|s| text.get(..s.start))
        .map_or_default(|before| {
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
            format!(" at line {line}, column {column}")
        });
    let said = redact_quoted(message);
    let said = said.trim_end();
    // what is wrong first, then where, then the rest: a status line cuts
    // from the right, and the path and serde's list of every key it would
    // have taken pushed "did you mean" off a 100-column screen
    let (head, tail) = match (unknown_key_hint(message), said.split_once(", expected")) {
        (Some(hint), Some((head, list))) => {
            (format!("{head} ({hint})"), format!("; expected{list}"))
        }
        (Some(hint), None) => (format!("{said} ({hint})"), String::new()),
        (None, _) => (said.to_owned(), String::new()),
    };
    let place = if at.is_empty() { " in" } else { " of" };
    anyhow::anyhow!("{head}{at}{place} {}{tail}", path.display())
}

/// What to say about an unknown key, from serde's own message:
/// ``unknown field `readonly`, expected one of `backend`, `url`, …``.
///
/// A key adit does not know used to be ignored, so `readonly = true` left a
/// profile writable under `default_access = "read-write"` without a word.
/// Refusing it is not enough on its own: the nearest real key is what the
/// person meant. The key is named, never its value, which may be a secret.
fn unknown_key_hint(message: &str) -> Option<String> {
    let rest = message.strip_prefix("unknown field `")?;
    let (key, rest) = rest.split_once('`')?;
    if key == "password" {
        return Some(
            "a password is never written in the config: use password_command (a command \
             that prints it) or password_env (a variable that holds it)"
                .into(),
        );
    }
    let fold = |k: &str| k.to_ascii_lowercase().replace(['-', '_'], "");
    let known: Vec<&str> = rest.split('`').skip(1).step_by(2).collect();
    let best = known
        .iter()
        .map(|k| (distance(&fold(key), &fold(k)), *k))
        .min()
        .filter(|(d, _)| *d <= 2)?;
    Some(format!("did you mean `{}`?", best.1))
}

/// Edit distance, for keys a few characters long.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let here = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(here + 1);
            prev = here;
        }
    }
    row[b.len()]
}

/// `message` with every quoted value that could be a url redacted whole.
///
/// A value is redacted as the span between its quotes, not word by word: a
/// password may hold a space, and a Go DSN (`u:pw@tcp(h)/db`) has no `://`
/// to find. Anything quoted with an `@` or a `://` in it goes through
/// `redact_url`; an email address in an error is over-redacted, which is
/// the right way round to be wrong. Unquoted, a word with `://` in it is
/// redacted on its own.
fn redact_quoted(message: &str) -> String {
    let mut out = message.to_owned();
    for quote in ['`', '"'] {
        out = out
            .split(quote)
            .enumerate()
            .map(|(i, piece)| {
                let inside = i % 2 == 1;
                if inside && (piece.contains('@') || piece.contains("://")) {
                    crate::db::redact_url(piece)
                } else {
                    piece.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(&quote.to_string());
    }
    out.split(' ')
        .map(|word| {
            if word.contains("://") && word.contains('@') {
                crate::db::redact_url(word)
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `Config::path`, apart from the environment so every case can be tested.
fn choose_path(
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
    platform: Option<PathBuf>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let file = |dir: PathBuf| dir.join("adit/config.toml");
    if let Some(x) = xdg {
        return file(x);
    }
    let dotconfig = home.map(|h| file(h.join(".config")));
    let legacy = platform.map(file);
    match (dotconfig, legacy) {
        (Some(d), Some(l)) if !exists(&d) && exists(&l) => l,
        (Some(d), _) => d,
        (None, Some(l)) => l,
        (None, None) => PathBuf::from("adit/config.toml"),
    }
}

/// Create `dir` and any missing parents as `0700`, leaving existing ones
/// as they are.
///
/// `create_dir_all` takes its mode from the umask, and under `002` — the
/// default where every user has a group of their own — that is `775`,
/// which `Config::load` refuses as writable by others. adit would then
/// refuse the config it had just written for you.
pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// Write the reference config, refusing to touch one that already exists.
///
/// `0600` from the start rather than written and then chmodded: between
/// those two calls the file is readable by everyone, and this is the file
/// that will hold the commands that fetch credentials.
pub fn write_example(path: &Path) -> Result<()> {
    use std::io::Write;
    if path.exists() {
        bail!("{} already exists; not overwriting it", path.display());
    }
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.write_all(EXAMPLE.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

impl Config {
    /// `$XDG_CONFIG_HOME/adit/config.toml`, else `~/.config/adit/config.toml`
    /// — terminal tools live in `~/.config` even on macOS. The platform's
    /// own directory (Application Support on macOS) is used only where a
    /// config already is and `~/.config` has none, so one written there by
    /// an older adit keeps working. It used to be the default whenever
    /// `~/.config` had none, so on a fresh Mac `␣p` wrote the config where
    /// no document said it would be.
    pub fn path() -> PathBuf {
        choose_path(
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            dirs::home_dir(),
            dirs::config_dir(),
            Path::exists,
        )
    }

    /// Keep Redis profiles and their helpers out of SQL entry points.
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg = Self::load_with_redis(path)?;
        cfg.profiles.retain(|_, p| p.backend != Backend::Redis);
        Ok(cfg)
    }

    pub fn load_with_redis(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        refuse_if_others_can_write(path)?;
        warn_if_world_readable(path);
        let cfg: Self =
            toml::from_str(&text).map_err(|e| parse_failure(path, &text, e.span(), e.message()))?;
        // A connection is named `profile` or `profile/database` once
        // Postgres opens a second database, so a slash in a profile name
        // would make the two unreadable apart. Refusing it here is one
        // line; discovering it as a connection opened against the wrong
        // database is not.
        for name in cfg.profiles.keys() {
            ensure!(
                !name.contains('/'),
                "profile {name:?} contains a slash, which adit uses to \
                 separate a profile from a database within it"
            );
        }
        Ok(cfg)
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
    /// made with `␣r` is layered on top of this by the registry. A
    /// read-only group wins over its member.
    pub fn read_only(&self, name: &str) -> bool {
        group_read_only(&self.profiles, &self.groups, name)
            || self
                .profiles
                .get(name)
                .and_then(|p| p.read_only)
                .unwrap_or_else(|| self.default_access.is_read_only())
    }

    /// What is in the file but will not do what it says, worth one line
    /// each on the status bar rather than a refusal to start: a member that
    /// asks for less than its group allows, and an order naming a group
    /// that does not exist.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, p) in &self.profiles {
            let Some(g) = p
                .group
                .as_ref()
                .and_then(|g| self.groups.get(g).map(|t| (g, t)))
            else {
                continue;
            };
            if g.1.read_only == Some(true) && p.read_only == Some(false) {
                out.push(format!(
                    "{name} says read_only = false, but group {} is read-only; it stays read-only",
                    g.0
                ));
            }
            if g.1.production == Some(true) && p.production == Some(false) {
                out.push(format!(
                    "{name} says production = false, but group {} is production; it stays marked",
                    g.0
                ));
            }
        }
        let used: std::collections::BTreeSet<&str> = self
            .profiles
            .values()
            .filter_map(|p| p.group.as_deref())
            .chain(self.groups.keys().map(String::as_str))
            .collect();
        for g in &self.tree.group_order {
            if !used.contains(g.as_str()) {
                out.push(format!("group_order names {g}, which no profile is in"));
            }
        }
        out
    }

    pub fn names(&self) -> Vec<&str> {
        self.profiles.keys().map(String::as_str).collect()
    }

    /// Every group a profile is in or a `[groups]` table names.
    pub fn group_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .profiles
            .values()
            .filter_map(|p| p.group.as_deref())
            .chain(self.groups.keys().map(String::as_str))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// `adit -g dev`: only the profiles in these groups, for the whole run.
    ///
    /// A limit, not a filter. What is outside is not hidden but *gone*: not
    /// in the registry, so it cannot be opened, listed, picked, completed,
    /// or have its password command run. Every way into a profile goes
    /// through the registry, so taking it out there is the one place this
    /// has to be right.
    ///
    /// Refuses rather than guesses: a group that does not exist, or a
    /// `-p` outside the scope, is a mistake to say — dropping the `-p`
    /// quietly would open something else than what was asked for. A
    /// `default_profile` outside the scope is simply not used, and the
    /// note says so.
    pub fn scoped(
        mut self,
        groups: &[String],
        profile: Option<&str>,
    ) -> Result<(Self, Option<String>)> {
        if groups.is_empty() {
            return Ok((self, None));
        }
        let known = self.group_names();
        for g in groups {
            ensure!(
                known.contains(&g.as_str()),
                "no group called {g:?}; the groups are: {}",
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            );
        }
        if let Some(p) = profile
            && let Some(found) = self.profiles.get(p)
            && !found.group.as_ref().is_some_and(|g| groups.contains(g))
        {
            bail!(
                "{p} is not in {}; drop -p, or add its group with -g",
                groups.join(" or ")
            );
        }
        self.retain_groups(groups);
        // an order naming a group the scope left out is not a mistake in
        // the file; without this it would be warned about on every start
        self.tree.group_order.retain(|g| groups.contains(g));
        let note = match self.default_profile.take() {
            Some(d) if self.profiles.contains_key(&d) => {
                self.default_profile = Some(d);
                None
            }
            Some(d) => Some(format!(
                "default_profile {d} is outside {} — not opened",
                groups.join("+")
            )),
            None => None,
        };
        Ok((self, note))
    }

    /// Keep the profiles in `groups`. Also what a config reload goes
    /// through, so a scope set at the start cannot be widened by editing
    /// the file mid-session.
    pub fn retain_groups(&mut self, groups: &[String]) {
        self.profiles
            .retain(|_, p| p.group.as_ref().is_some_and(|g| groups.contains(g)));
    }
}

impl Profile {
    /// What this profile points at, as a short stable hash: the catalog
    /// cache is thrown away when it changes, so editing a profile's host or
    /// database never shows the old server's tables under the new one.
    ///
    /// Built from what the config *says*, never from running anything — a
    /// `url_command` is hashed as its text, not its output — and with any
    /// password cut from a literal url first. A hash rather than the fields
    /// themselves, so the cache file holds nothing a `url_command` might
    /// have put on its command line. FNV-1a by hand because `DefaultHasher`
    /// promises nothing across Rust releases, and a toolchain update should
    /// not empty everyone's cache.
    pub fn fingerprint(&self) -> String {
        let parts = [
            format!("{:?}", self.backend),
            without_password(&self.url),
            self.url_command.clone().unwrap_or_default(),
            self.url_env.clone().unwrap_or_default(),
            self.user.clone(),
            self.user_command.clone().unwrap_or_default(),
            self.user_env.clone().unwrap_or_default(),
            self.database.clone(),
        ];
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in parts.join("\u{1f}").bytes() {
            h ^= u64::from(byte);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("{h:016x}")
    }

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
    /// Everything needed to open a connection, with every command run and
    /// every variable read. Called at connect time and never at load, so
    /// opening adit with six profiles does not queue six GPG prompts.
    pub fn resolve(&self) -> Result<Resolved> {
        let url = one_of(
            "url",
            &self.url,
            self.url_command.as_deref(),
            self.url_env.as_deref(),
        )?;
        Ok(Resolved {
            url,
            user: one_of(
                "user",
                &self.user,
                self.user_command.as_deref(),
                self.user_env.as_deref(),
            )?,
            // no literal spelling: a password in the config file is the one
            // thing the indirection exists to prevent
            password: one_of(
                "password",
                "",
                self.password_command.as_deref(),
                self.password_env.as_deref(),
            )?,
        })
    }
}

impl Default for Profile {
    /// Only so fixtures and future config writers can say
    /// `Profile { backend, url, ..Default::default() }`. Adding a field has
    /// broken every literal three times now.
    fn default() -> Self {
        Self {
            backend: Backend::ClickHouse,
            redis_allow_scan: false,
            url: String::new(),
            url_command: None,
            url_env: None,
            user: String::new(),
            user_command: None,
            user_env: None,
            password_command: None,
            password_env: None,
            database: String::new(),
            read_only: None,
            production: None,
            group: None,
        }
    }
}

/// A profile with its commands run. Every field is a `Secret`: the URL can
/// embed a password, and the username is not worth a second type.
#[derive(Debug, Clone, Default)]
pub struct Resolved {
    pub url: Secret,
    pub user: Secret,
    pub password: Secret,
}

/// Take a field from exactly one of its three spellings.
///
/// Two sources set is a config bug, not a precedence question: silently
/// preferring one is how someone edits the value that is being ignored and
/// cannot work out why nothing changed.
fn one_of(field: &str, literal: &str, command: Option<&str>, env: Option<&str>) -> Result<Secret> {
    let given = [
        (!literal.is_empty()).then_some(field.to_string()),
        command.map(|_| format!("{field}_command")),
        env.map(|_| format!("{field}_env")),
    ];
    let given: Vec<String> = given.into_iter().flatten().collect();
    if given.len() > 1 {
        bail!("{} are both set; choose one", given.join(" and "));
    }
    if let Some(cmd) = command {
        return run_secret_command(cmd).with_context(|| format!("resolving {field}_command"));
    }
    if let Some(var) = env {
        let v = std::env::var(var)
            .with_context(|| format!("{field}_env names {var}, which is not set"))?;
        return Ok(Secret(v));
    }
    Ok(Secret(literal.to_owned()))
}

/// How long a secret command may take before adit gives up on it.
///
/// Generous, because the legitimate slow case is a human: `gopass` with a
/// cold GPG agent opens a pinentry dialog and waits to be typed into.
/// Short enough that the illegitimate case ends — a pinentry that cannot
/// reach a terminal, an agent waiting on a socket nobody is answering, a
/// command reading from stdin that will never arrive.
const SECRET_TIMEOUT: Duration = Duration::from_secs(60);

/// Run a command and take its stdout as a secret. Used for both the
/// password and the whole URL; neither value is ever logged.
fn run_secret_command(cmd: &str) -> Result<Secret> {
    run_secret_command_within(cmd, SECRET_TIMEOUT)
}

/// The most a secret command may print. A password or a url is a line;
/// this is generous for either and small enough that a command printing
/// forever is cut off at once rather than read into memory.
const SECRET_OUTPUT_CAP: usize = 64 * 1024;

/// How long the pipes may stay open once the shell has exited. Whatever
/// the shell printed is already in them; one still open after this is
/// held by a child it left behind, which may never close it.
const PIPE_GRACE: Duration = Duration::from_millis(200);

fn run_secret_command_within(cmd: &str, limit: Duration) -> Result<Secret> {
    run_secret_command_in(&HELPERS, cmd, limit)
}

fn run_secret_command_in(helpers: &Helpers, cmd: &str, limit: Duration) -> Result<Secret> {
    use std::process::Stdio;
    use std::sync::mpsc;

    let mut command = std::process::Command::new("sh");
    command
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::null()) // a helper that reads stdin waits forever otherwise
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A group of its own, so the deadline can end what the shell started,
    // not only the shell.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let (mut child, _running) = helpers
        .spawn(&mut command)
        .context("starting the secret command")?;

    // Read on threads and collected here with a timeout, because a read
    // has no deadline and a descendant that escaped the group can hold a
    // pipe open forever. A thread stuck on such a pipe is left behind; it
    // ends when the pipe closes or its next send finds nobody listening.
    // `tx` is kept here so the channel never disconnects: with both pipes
    // closed and the shell still running, the wait below must still wait.
    let (tx, rx) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        drain(out, true, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        drain(err, false, tx.clone());
    }

    let deadline = std::time::Instant::now() + limit;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut open = 2;
    let mut exited = None;
    let mut ended = false;
    let mut give_up = None;
    let status = loop {
        if exited.is_none()
            && let Some(status) = child.try_wait().context("waiting for the secret command")?
        {
            exited = Some((status, std::time::Instant::now()));
        }
        let now = std::time::Instant::now();
        match exited {
            Some((status, _)) if open == 0 => break status,
            Some((status, at)) => {
                // a child holds a pipe: end it, then take what has arrived
                if !ended && now >= at + PIPE_GRACE {
                    end_group(&mut child);
                    ended = true;
                }
                if now >= at + 2 * PIPE_GRACE {
                    give_up = Some(status);
                }
                // and a child out of reach that never stops writing is not
                // read forever
                if now >= at + 3 * PIPE_GRACE {
                    break status;
                }
            }
            None if now >= deadline => {
                end_group(&mut child);
                let _ = child.wait(); // reap it rather than leaving a zombie
                bail!(
                    "secret command did not finish within {}s.\n\
                     If it needs a passphrase, unlock the store first — adit owns \
                     the terminal and a prompt cannot reach you here.",
                    limit.as_secs()
                );
            }
            None => {}
        }
        // giving up on a held pipe still takes what is already queued
        let wait = if give_up.is_some() {
            Duration::ZERO
        } else {
            Duration::from_millis(20)
        };
        match rx.recv_timeout(wait) {
            Ok((true, Some(bytes))) => {
                stdout.extend_from_slice(&bytes);
                if stdout.len() > SECRET_OUTPUT_CAP {
                    end_group(&mut child);
                    let _ = child.wait();
                    // what it printed is the secret, so none of it is said
                    bail!(
                        "secret command printed more than {} KiB",
                        SECRET_OUTPUT_CAP / 1024
                    );
                }
            }
            // Keep a prefix for GPG detection and drain the rest to avoid blocking.
            Ok((false, Some(bytes))) => {
                let room = SECRET_OUTPUT_CAP.saturating_sub(stderr.len());
                stderr.extend_from_slice(&bytes[..bytes.len().min(room)]);
            }
            Ok((_, None)) => open -= 1,
            Err(_) => {
                if let Some(status) = give_up {
                    break status;
                }
            }
        }
    };
    secret_from(status, stdout, &stderr)
}

/// What a finished secret command said: its trimmed stdout, or why not.
fn secret_from(status: std::process::ExitStatus, stdout: Vec<u8>, stderr: &[u8]) -> Result<Secret> {
    if !status.success() {
        // The command and either stream can contain secrets, even on failure.
        let said = format!("secret command failed ({status})");
        if GpgBlocked::seen_in(&String::from_utf8_lossy(stderr)) {
            return Err(GpgBlocked { said }.into());
        }
        bail!(said);
    }
    let v = String::from_utf8(stdout)
        .map_err(|_| anyhow::anyhow!("secret command produced non-utf8 output"))?
        .trim_end_matches(['\n', '\r'])
        .to_string();
    if v.is_empty() {
        bail!("secret command produced no output");
    }
    Ok(Secret(v))
}

/// Read `pipe` on a thread of its own, sending each chunk tagged with
/// whether it is stdout, then `None` once it closes or fails.
fn drain(
    mut pipe: impl std::io::Read + Send + 'static,
    is_stdout: bool,
    tx: std::sync::mpsc::Sender<(bool, Option<Vec<u8>>)>,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send((is_stdout, Some(buf[..n].to_vec()))).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = tx.send((is_stdout, None));
    });
}

/// The secret helpers running now, by process group.
///
/// A helper's group is its own, so the terminal's `^C` or hangup reaches
/// adit and not the helper. Were adit to die there, a helper hanging on a
/// prompt nobody answers would run on alone, the deadline that ends it
/// dying with adit. `end` is how the way out ends them.
///
/// A helper is started and recorded under one lock, and none is started
/// once `end` has run: otherwise a signal landing between the two, or a
/// profile that begins opening just after, leaves one nobody will end.
struct Helpers(std::sync::Mutex<HelperState>);

struct HelperState {
    #[cfg(all(target_os = "macos", feature = "gui"))]
    path: Option<&'static str>,
    running: Vec<u32>,
    ended: bool,
}

/// The process's own.
static HELPERS: Helpers = Helpers::new();

/// Finder omits Homebrew from PATH. Extend only the desktop helper's
/// child environment, leaving custom paths and the parent process alone.
#[cfg(all(target_os = "macos", feature = "gui"))]
pub fn use_desktop_helper_path() {
    HELPERS.configure_path(std::env::var_os("PATH").as_deref());
}

impl Helpers {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(HelperState {
            #[cfg(all(target_os = "macos", feature = "gui"))]
            path: None,
            running: Vec::new(),
            ended: false,
        }))
    }

    #[cfg(all(target_os = "macos", feature = "gui"))]
    fn configure_path(&self, path: Option<&std::ffi::OsStr>) {
        if path == Some(std::ffi::OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin")) {
            self.state().path =
                Some("/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin");
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, HelperState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Start `command`, recorded until the guard is dropped.
    fn spawn(
        &self,
        command: &mut std::process::Command,
    ) -> Result<(std::process::Child, Running<'_>)> {
        let mut state = self.state();
        ensure!(!state.ended, "adit is exiting");
        #[cfg(all(target_os = "macos", feature = "gui"))]
        if let Some(path) = state.path {
            command.env("PATH", path);
        }
        let child = command.spawn()?;
        let pid = child.id();
        state.running.push(pid);
        Ok((child, Running { helpers: self, pid }))
    }

    /// End every helper still running, and what each started, and refuse
    /// any after.
    fn end(&self) {
        let mut state = self.state();
        state.ended = true;
        for pid in state.running.drain(..) {
            #[cfg(unix)]
            if let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            #[cfg(not(unix))]
            let _ = pid;
        }
    }
}

/// A helper in its `Helpers` for as long as this is held.
struct Running<'a> {
    helpers: &'a Helpers,
    pid: u32,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.helpers.state().running.retain(|p| *p != self.pid);
    }
}

/// End every secret helper still running, and what each started, and start
/// no more. For the way out: a signal, or the TUI quitting while a profile
/// was opening.
pub fn end_secret_helpers() {
    HELPERS.end();
}

/// End the helper and everything still in its process group. Errors are
/// ignored: by now some or all of them may have exited already.
fn end_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    let _ = rustix::process::kill_process_group(
        rustix::process::Pid::from_child(child),
        rustix::process::Signal::KILL,
    );
    let _ = child.kill();
}

/// GPG reported an access denial. Keep a distinct code without exposing
/// the helper's diagnostics or assuming the key is valid.
#[derive(Debug)]
pub struct GpgBlocked {
    /// Helper exit status only.
    pub said: String,
}

impl GpgBlocked {
    pub const CODE: &'static str = "adit:gpg-blocked";
    pub const LEAD: &'static str = "GPG is blocked: check access to the GPG home and gpg-agent.";

    /// The signature: gpg itself reporting `Operation not permitted`, the
    /// operating system's refusal, on its lock files or its agent's socket.
    /// An agent that is merely not running fails with `IPC connect call
    /// failed` instead, and a wrong passphrase, a missing entry or a
    /// missing key say something else again.
    fn seen_in(stderr: &str) -> bool {
        stderr
            .lines()
            .any(|l| l.starts_with("gpg:") && l.contains("Operation not permitted"))
    }
}

impl std::fmt::Display for GpgBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n{}", Self::LEAD, self.said)
    }
}

impl std::error::Error for GpgBlocked {}

/// Refuse a config that someone else could have written.
///
/// It names commands adit runs as you, through `sh -c`:
/// `password_command`, `url_command`. Whoever can change the file can run
/// anything as you, and be handed what those commands print. So the file
/// must be yours (or root's), writable by nobody else, and so must the
/// directory it is in, or another user can swap the file for their own.
/// A sticky directory such as `/tmp` is fine: nobody can replace a file
/// in it they do not own. A symlink is judged where it leads.
#[cfg(unix)]
fn refuse_if_others_can_write(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let me = rustix::process::getuid().as_raw();
    let real =
        std::fs::canonicalize(path).with_context(|| format!("reading {}", path.display()))?;
    let dir = real.parent().unwrap_or(Path::new("/"));
    for (what, at) in [("it", real.as_path()), ("the directory it is in", dir)] {
        let m = std::fs::metadata(at).with_context(|| format!("reading {}", at.display()))?;
        let why = writable_by_others(what, m.uid(), m.permissions().mode(), m.is_dir(), me);
        if let Some(why) = why {
            bail!(
                "refusing {}: {why} ({}). Its password and url commands run as you, \
                 so whoever can change it can run anything as you. chmod go-w it, \
                 or chown it to yourself",
                path.display(),
                at.display()
            );
        }
    }
    Ok(())
}

/// Why someone other than `me` could change this file or directory, if
/// they could. Apart from the filesystem so every branch can be tested,
/// including another user's file, which a test cannot make without root.
#[cfg(unix)]
fn writable_by_others(what: &str, uid: u32, mode: u32, is_dir: bool, me: u32) -> Option<String> {
    const GROUP_OR_OTHER_WRITE: u32 = 0o022;
    const STICKY: u32 = 0o1000;
    let sticky_dir = is_dir && mode & STICKY != 0;
    if uid != me && uid != 0 {
        Some(format!("{what} belongs to another user (uid {uid})"))
    } else if mode & GROUP_OR_OTHER_WRITE != 0 && !sticky_dir {
        Some(format!(
            "{what} is writable by others (mode {:o})",
            mode & 0o777
        ))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn refuse_if_others_can_write(_: &Path) -> Result<()> {
    Ok(())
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

/// Whether `name`'s group makes it read-only. Shared by the config and the
/// registry, so the two cannot disagree about it.
pub fn group_read_only(
    profiles: &BTreeMap<String, Profile>,
    groups: &BTreeMap<String, Group>,
    name: &str,
) -> bool {
    group_of(profiles, groups, name).is_some_and(|(_, g)| g.read_only == Some(true))
}

/// `name`'s group, and its settings — a group named by a profile but with
/// no table of its own has the default ones, which promise nothing.
pub fn group_of<'a>(
    profiles: &'a BTreeMap<String, Profile>,
    groups: &'a BTreeMap<String, Group>,
    name: &str,
) -> Option<(&'a str, Group)> {
    let g = profiles.get(name)?.group.as_deref()?;
    Some((g, groups.get(g).cloned().unwrap_or_default()))
}
/// `scheme://user:secret@host` as `scheme://user@host`; anything else as
/// given. The user stays, since two profiles on one host as different
/// users are different catalogs.
fn without_password(url: &str) -> String {
    let (Some(s), Some(at)) = (url.find("://"), url.rfind('@')) else {
        return url.to_string();
    };
    if at < s {
        return url.to_string();
    }
    let userinfo = &url[s + 3..at];
    match userinfo.split_once(':') {
        Some((user, _)) => format!("{}{user}{}", &url[..s + 3], &url[at..]),
        None => url.to_string(),
    }
}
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

    /// A default-true setting is the one kind that a bare
    /// `#[serde(default)]` gets silently wrong, and the failure is
    /// invisible: the feature is simply off for everyone who did not ask
    /// for it. Both the missing section and the present-but-silent one.
    #[test]
    fn going_to_the_query_pane_is_on_unless_turned_off() {
        assert!(cfg().tree.focus_query, "no [tree] section at all");
        assert!(
            toml::from_str::<Config>("[tree]\nfold_others = true\n")
                .unwrap()
                .tree
                .focus_query,
            "a [tree] section that does not mention it"
        );
        assert!(
            !toml::from_str::<Config>("[tree]\nfocus_query = false\n")
                .unwrap()
                .tree
                .focus_query,
            "turning it off did nothing"
        );
        // and the other one in the section keeps its own default
        assert!(!cfg().tree.fold_others, "fold_others should stay off");
    }

    #[test]
    fn mouse_capture_is_opt_in_and_its_config_is_strict() {
        assert!(!cfg().mouse.enabled);
        assert!(!toml::from_str::<Config>("[mouse]").unwrap().mouse.enabled);
        assert!(
            toml::from_str::<Config>("[mouse]\nenabled = true")
                .unwrap()
                .mouse
                .enabled
        );
        assert!(toml::from_str::<Config>("[mouse]\nenable = true").is_err());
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
    /// The failure this guards: `gopass` with a cold agent opens a
    /// pinentry that cannot reach the terminal adit is holding, and waits.
    /// Without a deadline that profile never opens and never says why.
    #[test]
    fn a_hanging_secret_command_is_killed_and_reported() {
        let start = std::time::Instant::now();
        let e = run_secret_command_within("sleep 30", Duration::from_millis(200))
            .expect_err("a command past its deadline must fail");
        let took = start.elapsed();
        assert!(took < Duration::from_secs(5), "it waited {took:?}");
        let msg = format!("{e:#}");
        assert!(msg.contains("did not finish"), "{msg}");
        assert!(!msg.contains("sleep 30"));
        assert!(
            msg.contains("unlock the store"),
            "the error must say what to do: {msg}"
        );
    }

    /// A command reading stdin would otherwise block forever on a terminal
    /// adit has already taken over.
    #[test]
    fn a_secret_command_gets_no_stdin() {
        let e = run_secret_command_within("cat", Duration::from_millis(500))
            .expect_err("reading stdin must not hang");
        // closed stdin means `cat` exits with no output, not a timeout
        assert_eq!(format!("{e:#}"), "secret command produced no output");
    }

    /// What gpg printed when `sandbox-exec` denied it writes to its home
    /// and the connection to its agent's socket, captured on 2026-10-16
    /// with a throwaway key; only the home path and host are shortened.
    const SANDBOXED: &str = "\
gpg: failed to create temporary file '/Users/u/.gnupg/.#lk0x000000010190e3b0.host.84680': Operation not permitted
gpg: can't connect to the gpg-agent: Operation not permitted
gpg: failed to create temporary file '/Users/u/.gnupg/.#lk0x000000010190dd00.host.84680': Operation not permitted
gpg: can't connect to the gpg-agent: Operation not permitted
gpg: keydb_search failed: No agent running
gpg: public key decryption failed: No secret key
gpg: decryption failed: No secret key";

    fn fail_with(stderr: &str) -> anyhow::Error {
        // tests run in parallel, so each gets a file of its own
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("adit-gpg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = dir.join(format!("stderr-{n}"));
        std::fs::write(&file, stderr).unwrap();
        let cmd = format!("cat '{}' >&2; exit 2", file.display());
        let e =
            run_secret_command_within(&cmd, Duration::from_secs(5)).expect_err("the command fails");
        let _ = std::fs::remove_file(&file);
        e
    }

    #[test]
    fn a_blocked_gpg_reports_only_the_diagnosis_and_exit_status() {
        let e = fail_with(SANDBOXED);
        let blocked = e.downcast_ref::<GpgBlocked>().expect("labelled as blocked");
        let text = format!("{e:#}");
        assert!(text.starts_with("GPG is blocked: "), "{text}");
        assert_eq!(
            text.lines().next(),
            Some(GpgBlocked::LEAD.lines().next().unwrap())
        );
        assert_eq!(blocked.said, "secret command failed (exit status: 2)");
    }

    /// Either half of the signature is enough: an agent socket refused
    /// with no lock file in the way, and the other way round.
    #[test]
    fn either_half_of_the_signature_is_enough() {
        let agent = "gpg: can't connect to the gpg-agent: Operation not permitted\n\
                     gpg: decryption failed: No secret key";
        assert!(fail_with(agent).downcast_ref::<GpgBlocked>().is_some());
        let lock = "gpg: failed to create temporary file '/h/.gnupg/.#lk1': Operation not permitted\n\
                    gpg: decryption failed: No secret key";
        assert!(fail_with(lock).downcast_ref::<GpgBlocked>().is_some());
    }

    #[test]
    fn an_ordinary_gpg_failure_is_not_called_a_sandbox() {
        for stderr in [
            "gpg: decryption failed: Bad passphrase",
            "Error: db/orders is not in the password store.",
            "gpg: decryption failed: No secret key",
            // an agent that is not running, which a sandbox did not cause
            "gpg: can't connect to the gpg-agent: IPC connect call failed\n\
             gpg: decryption failed: No secret key",
            // not gpg's refusal, so not this
            "cat: /etc/secret: Operation not permitted",
        ] {
            let e = fail_with(stderr);
            assert!(
                e.downcast_ref::<GpgBlocked>().is_none(),
                "labelled: {stderr}"
            );
            assert_eq!(format!("{e:#}"), "secret command failed (exit status: 2)");
        }
    }

    #[cfg(all(target_os = "macos", feature = "gui"))]
    #[test]
    fn finder_helpers_search_homebrew_after_system_tools() -> Result<()> {
        let helpers = Helpers::new();
        helpers.configure_path(Some("/custom/bin".as_ref()));
        assert!(helpers.state().path.is_none());
        helpers.configure_path(Some("/usr/bin:/bin:/usr/sbin:/sbin".as_ref()));
        let path = run_secret_command_in(&helpers, "printf %s \"$PATH\"", SECRET_TIMEOUT)?;
        assert_eq!(
            path.expose(),
            "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
        );
        Ok(())
    }

    /// The deadline has to leave the ordinary case alone.
    #[test]
    fn a_prompt_command_still_works() {
        let s = run_secret_command_within("printf hunter2", Duration::from_secs(5))
            .expect("a fast command must succeed");
        assert_eq!(s.expose(), "hunter2");
    }

    /// Run `cmd` with `$PIDS` naming a file its background children write
    /// their pids to, and return the result, how long it took, and those
    /// pids.
    fn with_children(
        tag: &str,
        cmd: &str,
        limit: Duration,
    ) -> (Result<Secret>, Duration, Vec<String>) {
        let pids = std::env::temp_dir().join(format!("adit-{tag}-{}.pids", std::process::id()));
        let _ = std::fs::remove_file(&pids);
        let cmd = cmd.replace("$PIDS", &pids.display().to_string());
        let start = std::time::Instant::now();
        let r = run_secret_command_within(&cmd, limit);
        let took = start.elapsed();
        let found = std::fs::read_to_string(&pids).unwrap_or_default();
        let _ = std::fs::remove_file(&pids);
        (
            r,
            took,
            found.split_whitespace().map(String::from).collect(),
        )
    }

    /// True once none of `pids` is running. An orphan is reaped by init,
    /// so give that a moment rather than flaking on it.
    fn all_gone(pids: &[String]) -> bool {
        (0..50).any(|_| {
            let alive = pids.iter().any(|p| {
                std::process::Command::new("kill")
                    .args(["-0", p])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            });
            if alive {
                std::thread::sleep(Duration::from_millis(20));
            }
            !alive
        })
    }

    /// The shell exits having printed the secret, but a child it left
    /// behind still holds stdout. Waiting for that pipe to close is
    /// waiting for the child, which may be never.
    #[test]
    fn a_child_holding_stdout_does_not_hold_up_the_secret() {
        let (r, took, pids) = with_children(
            "stdout",
            "sleep 9 & echo $! > $PIDS; printf hunter2",
            Duration::from_secs(3),
        );
        assert_eq!(r.expect("the shell succeeded").expose(), "hunter2");
        assert!(took < Duration::from_secs(2), "it waited {took:?}");
        assert_eq!(pids.len(), 1, "the child's pid was recorded");
        assert!(all_gone(&pids), "the child was left running: {pids:?}");
    }

    #[test]
    fn a_child_holding_stderr_does_not_hold_up_the_secret() {
        let (r, took, pids) = with_children(
            "stderr",
            "sleep 9 >/dev/null & echo $! > $PIDS; printf hunter2",
            Duration::from_secs(3),
        );
        assert_eq!(r.expect("the shell succeeded").expose(), "hunter2");
        assert!(took < Duration::from_secs(2), "it waited {took:?}");
        assert_eq!(pids.len(), 1, "the child's pid was recorded");
        assert!(all_gone(&pids), "the child was left running: {pids:?}");
    }

    /// A child in a process group of its own is out of adit's reach, and
    /// may hold stdout as long as it likes. The secret the shell printed
    /// still arrives, on time.
    #[test]
    fn a_child_out_of_reach_does_not_hold_up_the_secret() {
        let (r, took, pids) = with_children(
            "escaped",
            "set -m; sleep 9 & echo $! > $PIDS; printf hunter2",
            Duration::from_secs(3),
        );
        // adit cannot end this one, so the test does
        for p in &pids {
            let _ = std::process::Command::new("kill").arg(p).status();
        }
        assert_eq!(r.expect("the shell succeeded").expose(), "hunter2");
        assert!(took < Duration::from_secs(2), "it waited {took:?}");
        assert_eq!(pids.len(), 1, "the child's pid was recorded");
    }

    /// What the way out relies on: a helper still running when adit quits
    /// is ended at once, not left to its deadline, nor held up by it. Its
    /// own `Helpers`, since ending the process's would end, and refuse, the
    /// helpers of every test running beside it.
    #[cfg(unix)]
    #[test]
    fn ending_the_helpers_ends_one_that_is_running() {
        static MINE: Helpers = Helpers::new();
        let dir = std::env::temp_dir().join(format!("adit-end-helpers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let marker = dir.join("started");
        let cmd = format!("echo $$ > {}; sleep 300", marker.display());
        let started = std::time::Instant::now();
        let helper = std::thread::spawn(move || run_secret_command_in(&MINE, &cmd, SECRET_TIMEOUT));
        while !std::fs::read_to_string(&marker).is_ok_and(|s| s.ends_with('\n')) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "it never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        MINE.end();
        let out = helper.join().expect("no panic");
        assert!(out.is_err(), "a killed helper produced a secret");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "it ran on until something else ended it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Once the way out has begun, a profile that starts opening gets no
    /// helper: one started then would be recorded after the sweep and left
    /// running when adit exits.
    #[test]
    fn no_helper_starts_once_they_have_been_ended() {
        static MINE: Helpers = Helpers::new();
        MINE.end();
        let dir = std::env::temp_dir().join(format!("adit-ended-helpers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let marker = dir.join("started");
        let cmd = format!("echo $$ > {}; sleep 300", marker.display());

        let out = run_secret_command_in(&MINE, &cmd, SECRET_TIMEOUT);
        assert!(out.is_err(), "a helper ran after the end");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!marker.exists(), "a helper was started after the end");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Killing the shell at the deadline is not enough: its children keep
    /// running, holding a pipe nobody reads.
    #[test]
    fn a_helper_past_its_deadline_leaves_no_children() {
        let (r, took, pids) = with_children(
            "deadline",
            "sleep 9 & echo $! > $PIDS; sleep 9",
            Duration::from_millis(300),
        );
        let e = r.expect_err("the shell was still running");
        assert!(format!("{e:#}").contains("did not finish"), "{e:#}");
        assert!(took < Duration::from_secs(2), "it waited {took:?}");
        assert_eq!(pids.len(), 1, "the child's pid was recorded");
        assert!(all_gone(&pids), "the child was left running: {pids:?}");
    }

    /// A secret is a line, not a stream: a helper that never stops writing
    /// is cut off and said to be one, rather than read into memory until
    /// the deadline.
    #[test]
    fn a_helper_that_floods_is_cut_off() {
        let start = std::time::Instant::now();
        let e = run_secret_command_within("yes", Duration::from_secs(5))
            .expect_err("endless output is not a secret");
        assert!(format!("{e:#}").contains("more than"), "{e:#}");
        assert!(!format!("{e:#}").contains("yes"));
        let took = start.elapsed();
        assert!(took < Duration::from_secs(2), "it waited {took:?}");
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("adit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("adit/config.toml")
    }

    /// The whole point: what adit writes is a config adit can read. A
    /// template that does not parse would be discovered by a user, in
    /// the one moment they have nothing else to fall back on.
    #[test]
    fn the_written_config_parses() {
        let path = scratch("write");
        write_example(&path).expect("writing");
        let cfg = Config::load(&path).expect("the template must parse");

        // Two properties a file adit wrote must have, because the person
        // reading it has not reviewed it yet.
        assert!(
            cfg.default_access.is_read_only(),
            "a config adit wrote must default to read-only"
        );
        for (name, p) in &cfg.profiles {
            assert_ne!(
                p.read_only,
                Some(false),
                "{name} grants writes in a file adit wrote for someone"
            );
            assert!(
                p.url.contains("127.0.0.1"),
                "{name} points off this machine: {}",
                p.url
            );
        }
        std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).ok();
    }

    /// It holds the commands that fetch credentials, so it must never be
    /// world-readable — not even for the instant between create and
    /// chmod, which is why it is created with the mode rather than given
    /// one afterwards.
    #[cfg(unix)]
    #[test]
    fn the_written_config_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("mode");
        write_example(&path).expect("writing");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode was {mode:o}");
        std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).ok();
    }

    /// Someone's real config, with their real credential commands in it,
    /// must survive a stray keystroke.
    #[test]
    fn an_existing_config_is_never_overwritten() {
        let path = scratch("keep");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "default_profile = \"mine\"\n").unwrap();

        let e = write_example(&path).expect_err("it must refuse");
        assert!(format!("{e:#}").contains("already exists"), "{e:#}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "default_profile = \"mine\"\n",
            "the existing file was touched"
        );
        std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).ok();
    }

    /// One template, not two that drift.
    #[test]
    fn the_template_is_the_shipped_example() {
        assert_eq!(EXAMPLE, include_str!("../docs/config.example.toml"));
        assert!(EXAMPLE.contains("[profiles."), "it should show the shape");
        assert!(
            EXAMPLE.contains("password_command"),
            "and the thing it exists to teach"
        );
    }

    #[test]
    fn no_engine_puts_a_placeholder_where_a_value_goes() {
        // spelled in pieces, so this test is not its own match
        let fakes = [
            concat!("<unsup", "ported>"),
            concat!("bytes>\"", ", v.len()"),
        ];
        let db = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/db");
        for e in std::fs::read_dir(&db).expect("src/db").flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            for fake in fakes {
                assert!(
                    !text.contains(fake),
                    "{} renders {fake:?} as a cell: say the type could not be read instead",
                    e.path().display()
                );
            }
        }
    }

    #[test]
    fn the_crate_mentions_no_private_tracker() {
        let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut found = Vec::new();
        let mut stack = vec![here.join("src"), here.join("docs")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let path = e.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(text) = std::fs::read_to_string(&path) {
                    let lower = text.to_lowercase();
                    let legacy_id = lower.as_bytes().windows(5).any(|w| {
                        matches!(
                            w,
                            [b'a'..=b'z', b'0'..=b'9', b'a'..=b'z', b'.', b'0'..=b'9']
                        )
                    });
                    let renamed_id = lower.match_indices("adit-").any(|(i, m)| {
                        lower[i + m.len()..].starts_with(|c: char| c.is_ascii_digit())
                    });
                    if legacy_id || lower.contains(concat!("://open?", "path=")) || renamed_id {
                        found.push(path.display().to_string());
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "these ship in the crate and point at a tracker nobody else \
             can read: {found:?}"
        );
    }

    fn three_groups() -> Config {
        toml::from_str(
            r#"
            default_profile = "live"
            [groups.prod]
            read_only = true
            [profiles.live]
            backend = "postgres"
            group = "prod"
            password_command = "touch /nonexistent/marker"
            [profiles.dev-a]
            backend = "postgres"
            group = "dev"
            [profiles.demo-a]
            backend = "postgres"
            group = "demo"
            [profiles.loose]
            backend = "postgres"
            "#,
        )
        .expect("parse")
    }

    #[test]
    fn a_scope_keeps_its_groups_and_nothing_else() {
        let (c, note) = three_groups()
            .scoped(&["dev".into(), "demo".into()], None)
            .expect("scope");
        assert_eq!(
            c.names(),
            ["demo-a", "dev-a"],
            "an ungrouped profile is outside every scope"
        );
        assert!(
            note.is_some_and(|n| n.contains("live")),
            "the dropped default was not said"
        );
        assert_eq!(c.default_profile, None);

        // an order naming a group the scope left out is not warned about on
        // every scoped start
        let mut ordered = three_groups();
        ordered.tree.group_order = vec!["prod".into(), "dev".into()];
        let (c, _) = ordered.scoped(&["dev".into()], None).expect("scope");
        assert_eq!(c.warnings(), Vec::<String>::new());
    }

    #[test]
    fn a_scope_refuses_what_it_cannot_honour() {
        let why = three_groups()
            .scoped(&["staging".into()], None)
            .expect_err("an unknown group")
            .to_string();
        assert!(why.contains("demo, dev, prod"), "{why}");

        let why = three_groups()
            .scoped(&["dev".into()], Some("live"))
            .expect_err("-p outside the scope")
            .to_string();
        assert!(why.contains("live is not in dev"), "{why}");

        // and no scope is no change
        let (c, note) = three_groups().scoped(&[], Some("live")).expect("unscoped");
        assert_eq!(c.profiles.len(), 4);
        assert!(note.is_none());
    }

    /// What the file asks for and will not get is said, once, rather than
    /// applied: a member looser than its group, an order naming nothing.
    #[test]
    fn a_member_looser_than_its_group_is_warned_about_not_obeyed() {
        let c: Config = toml::from_str(
            r#"
            [tree]
            group_order = ["prod", "staging"]
            [groups.prod]
            read_only = true
            production = true
            [profiles.live]
            backend = "postgres"
            group = "prod"
            read_only = false
            production = false
            "#,
        )
        .expect("parse");
        assert!(c.read_only("live"), "the group's read-only was overridden");
        let w = c.warnings();
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w[0].contains("stays read-only"), "{w:?}");
        assert!(w[1].contains("stays marked"), "{w:?}");
        assert!(w[2].contains("staging"), "{w:?}");
    }

    /// Groups are optional to the last detail: a config without them reads
    /// exactly as before.
    #[test]
    fn a_config_without_groups_is_unchanged() {
        let c = cfg();
        assert!(c.groups.is_empty());
        assert_eq!(c.tree.group_order, Vec::<String>::new());
        assert_eq!(c.warnings(), Vec::<String>::new());
        assert!(c.profiles.values().all(|p| p.group.is_none()));
    }

    /// The cache is thrown away when the target changes, and only then: a
    /// new password is the same server, a new host is not.
    #[test]
    fn a_fingerprint_follows_the_target_and_not_the_password() {
        let at = |url: &str| Profile {
            backend: Backend::Postgres,
            url: url.into(),
            ..Profile::default()
        };
        let a = at("postgres://u:first@db.internal/app").fingerprint();
        assert_eq!(a, at("postgres://u:second@db.internal/app").fingerprint());
        assert_ne!(a, at("postgres://u:first@other.internal/app").fingerprint());
        assert_ne!(
            a,
            at("postgres://v:first@db.internal/app").fingerprint(),
            "another user"
        );
        assert!(
            !a.contains("first"),
            "a password reached the fingerprint: {a}"
        );
        let cmd = Profile {
            url_command: Some("gopass show -o db/app".into()),
            ..Profile::default()
        };
        assert_ne!(cmd.fingerprint(), Profile::default().fingerprint());
    }

    /// adit writes this file for anyone who has none, so a typo in it is a
    /// first run that cannot load its own config. Nothing checked that
    /// until 2026-10-05, which is a long time to ship a template on the
    /// strength of it looking fine.
    #[test]
    fn the_shipped_example_parses() {
        let c: Config = toml::from_str(EXAMPLE).expect("the example must load");
        assert!(
            !c.profiles.is_empty(),
            "every profile in it is commented out, so it teaches nothing"
        );
        // the commented-out sections are the documentation for the
        // defaults, so the defaults are what an unedited copy gets
        assert!(c.tree.focus_query, "the example should show the default on");
        assert!(!c.tree.fold_others);
    }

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
        p.resolve().ok();
        assert!(marker.exists(), "resolve() should run it");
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
            read_only: Some(false),
            ..Profile::default()
        };
        assert_eq!(p.resolve().unwrap().password.expose(), "hunter2");
    }

    #[test]
    fn empty_password_command_output_is_an_error() {
        let p = Profile {
            backend: Backend::ClickHouse,
            url: String::new(),
            user: String::new(),
            database: String::new(),
            password_command: Some("true".into()),
            read_only: Some(false),
            ..Profile::default()
        };
        assert!(p.resolve().is_err());
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;

    fn profile() -> Profile {
        Profile {
            backend: Backend::MySql,
            ..Profile::default()
        }
    }

    /// The store holds a DSN, not a bare password. Splitting one out of the
    /// other in shell is a regex nobody should own.
    #[test]
    fn a_url_can_come_from_a_command() {
        let p = Profile {
            url_command: Some("printf 'mysql://u:p@h:3306/d'".into()),
            ..profile()
        };
        let r = p.resolve().unwrap();
        assert_eq!(r.url.expose(), "mysql://u:p@h:3306/d");
    }

    #[test]
    fn a_user_can_come_from_a_command_too() {
        let p = Profile {
            url: "mysql://h/d".into(),
            user_command: Some("printf reader".into()),
            ..profile()
        };
        assert_eq!(p.resolve().unwrap().user.expose(), "reader");
    }

    /// Silently preferring one source is how someone edits the value that is
    /// being ignored and cannot work out why nothing changed.
    #[test]
    fn two_sources_for_one_field_is_an_error() {
        let p = Profile {
            url: "mysql://h/d".into(),
            url_command: Some("printf x".into()),
            ..profile()
        };
        let e = format!("{:#}", p.resolve().unwrap_err());
        assert!(e.contains("url and url_command"), "{e}");
        assert!(e.contains("choose one"), "{e}");
    }

    /// A JDBC url is the usual paste from a GUI client. The backends strip
    /// the prefix, so the config layer must not refuse it first.
    #[test]
    fn a_jdbc_url_reaches_the_backend() {
        let p = Profile {
            url: "jdbc:mysql://h:3306/d".into(),
            ..profile()
        };
        assert_eq!(p.resolve().unwrap().url.expose(), "jdbc:mysql://h:3306/d");
    }

    /// A password still has no literal spelling.
    #[test]
    fn a_password_can_only_come_from_a_command_or_the_environment() {
        // there is no literal `password` field to set — that is the point,
        // and it is enforced by the struct rather than by this test
        let p = Profile {
            url: "mysql://h/d".into(),
            ..profile()
        };
        assert_eq!(p.resolve().unwrap().password.expose(), "");
    }
}

/// Who may have written the config. Unix only, as the check is.
#[cfg(all(test, unix))]
mod permission_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const TEXT: &str = "[profiles.p]\nbackend = \"postgres\"\nurl = \"u\"\n\
                        password_command = \"printf NotInAnyMessage\"\n";

    /// A config in a fresh directory, each with the mode given.
    fn written(tag: &str, dir_mode: u32, file_mode: u32) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("adit-perm-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, TEXT).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(file_mode)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(dir_mode)).unwrap();
        (dir, path)
    }

    fn gone(dir: &Path) {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).ok();
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_config_only_you_can_write_loads() {
        for (tag, file_mode) in [("own", 0o600), ("readable", 0o644)] {
            let (dir, path) = written(tag, 0o755, file_mode);
            let got = Config::load(&path);
            gone(&dir);
            assert!(got.is_ok(), "mode {file_mode:o}: {:#}", got.unwrap_err());
        }
    }

    /// Writable by the group or by anyone: refused, naming the path and the
    /// mode, and quoting nothing from inside it.
    #[test]
    fn a_config_others_can_write_is_refused() {
        for (tag, file_mode) in [("group", 0o620), ("world", 0o602)] {
            let (dir, path) = written(tag, 0o755, file_mode);
            let got = Config::load(&path);
            gone(&dir);
            let why = format!("{:#}", got.expect_err("loaded a config others can write"));
            assert!(why.contains("writable by others"), "{why}");
            assert!(why.contains(&format!("{file_mode:o}")), "{why}");
            assert!(why.contains("config.toml"), "{why}");
            assert!(
                !why.contains("NotInAnyMessage"),
                "the file's text leaked: {why}"
            );
        }
    }

    /// Whoever can write the directory can replace the file in it, unless
    /// the directory is sticky.
    #[test]
    fn a_directory_others_can_write_is_refused_unless_sticky() {
        let (dir, path) = written("opendir", 0o777, 0o600);
        let got = Config::load(&path);
        gone(&dir);
        let why = format!("{:#}", got.expect_err("loaded from an open directory"));
        assert!(why.contains("the directory it is in"), "{why}");

        let (dir, path) = written("sticky", 0o1777, 0o600);
        let got = Config::load(&path);
        gone(&dir);
        assert!(got.is_ok(), "{:#}", got.unwrap_err());
    }

    /// The reference config, written where no directory exists yet, loads:
    /// the directory adit made for it is private.
    #[test]
    fn the_config_adit_writes_for_you_loads() {
        let root = std::env::temp_dir().join(format!("adit-perm-fresh-{}", std::process::id()));
        let path = root.join("adit/config.toml");
        write_example(&path).expect("written");
        let dir_mode =
            std::fs::metadata(root.join("adit")).map_or(0, |m| m.permissions().mode() & 0o777);
        let loaded = Config::load(&path);
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(dir_mode & 0o077, 0, "mode {dir_mode:o}");
        assert!(loaded.is_ok(), "{:#}", loaded.unwrap_err());
    }

    /// Every branch of the decision, owners included.
    #[test]
    fn who_may_have_written_it() {
        const ME: u32 = 501;
        let judge = |uid, mode, is_dir| writable_by_others("it", uid, mode, is_dir, ME);
        assert!(judge(ME, 0o100_600, false).is_none(), "mine");
        assert!(judge(0, 0o100_644, false).is_none(), "root's");
        let other = judge(502, 0o100_600, false).expect("another user's");
        assert!(other.contains("another user (uid 502)"), "{other}");
        assert!(judge(ME, 0o100_620, false).is_some(), "group-writable");
        assert!(judge(ME, 0o40_777, true).is_some(), "an open directory");
        assert!(judge(0, 0o41_777, true).is_none(), "a sticky one, /tmp");
        assert!(
            judge(ME, 0o101_777, false).is_some(),
            "sticky means nothing on a file"
        );
    }

    /// A dotfiles symlink is judged by the file it points at.
    #[test]
    fn a_symlink_is_judged_where_it_leads() {
        let (dir, target) = written("linked", 0o755, 0o620);
        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let got = Config::load(&link);
        gone(&dir);
        assert!(got.is_err(), "a symlink hid a writable config");
    }
}

/// Where the config is looked for, and written when there is none.
#[cfg(test)]
mod path_tests {
    use super::*;

    fn at(xdg: Option<&str>, existing: &[&str]) -> PathBuf {
        let existing: Vec<PathBuf> = existing.iter().map(PathBuf::from).collect();
        choose_path(
            xdg.map(PathBuf::from),
            Some(PathBuf::from("/home/me")),
            Some(PathBuf::from("/home/me/Library/Application Support")),
            |p| existing.iter().any(|e| e == p),
        )
    }

    #[test]
    fn a_fresh_machine_gets_dot_config_not_application_support() {
        assert_eq!(
            at(None, &[]),
            PathBuf::from("/home/me/.config/adit/config.toml")
        );
    }

    #[test]
    fn an_existing_application_support_config_keeps_working() {
        let legacy = "/home/me/Library/Application Support/adit/config.toml";
        assert_eq!(at(None, &[legacy]), PathBuf::from(legacy));
        // and ~/.config wins once it has one
        let both = [legacy, "/home/me/.config/adit/config.toml"];
        assert_eq!(
            at(None, &both),
            PathBuf::from("/home/me/.config/adit/config.toml")
        );
    }

    #[test]
    fn xdg_config_home_wins_whatever_exists() {
        let legacy = "/home/me/Library/Application Support/adit/config.toml";
        assert_eq!(
            at(Some("/x"), &[legacy]),
            PathBuf::from("/x/adit/config.toml")
        );
    }
}

/// A config that will not parse says where, and never quotes a secret.
#[cfg(test)]
mod parse_failure_tests {
    use super::*;

    fn refused(tag: &str, text: &str) -> String {
        let dir = std::env::temp_dir().join(format!("adit-parse-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let got = Config::load(&path);
        let _ = std::fs::remove_dir_all(&dir);
        format!("{:#}", got.expect_err("it should not parse"))
    }

    /// The reproduction: a url missing its closing quote.
    #[test]
    fn a_broken_line_is_located_not_quoted() {
        let why = refused(
            "userinfo",
            "[profiles.x]\nbackend = \"postgres\"\nurl = \"postgres://u:FakePw123@h/db\n",
        );
        assert!(!why.contains("FakePw123"), "{why}");
        assert!(why.contains("line 3, column 35"), "{why}");
        let why = refused(
            "param",
            "[profiles.x]\nurl = \"postgres://h/db?password=FakePw456\n",
        );
        assert!(!why.contains("FakePw456"), "{why}");
    }

    /// A key adit does not know is refused, with the one that was meant,
    /// and never its value. `readonly = true` was ignored, which left a
    /// profile writable under `default_access = "read-write"`.
    #[test]
    fn an_unknown_key_is_refused_with_the_one_that_was_meant() {
        for (tag, line, meant) in [
            ("ro", "readonly = true", "read_only"),
            ("ro-dash", "read-only = true", "read_only"),
            ("prod", "prodution = true", "production"),
        ] {
            let why = refused(
                tag,
                &format!(
                    "default_access = \"read-write\"\n[profiles.x]\nbackend = \"postgres\"\nurl = \"u\"\n{line}\n"
                ),
            );
            assert!(
                why.contains(&format!("did you mean `{meant}`?")),
                "{tag}: {why}"
            );
            assert!(why.contains("line 5"), "{tag}: {why}");
        }
        for (tag, text, meant) in [
            ("tree", "[tree]\nfold_other = true\n", "fold_others"),
            ("keys", "[keys]\nlayout = 1\n", "layouts"),
            ("top", "default_acess = \"read-only\"\n", "default_access"),
        ] {
            let why = refused(tag, text);
            assert!(
                why.contains(&format!("did you mean `{meant}`?")),
                "{tag}: {why}"
            );
        }
    }

    /// A password in the config is refused for what it is, and the
    /// message does not repeat it.
    #[test]
    fn a_password_key_points_at_the_ways_to_give_one() {
        let why = refused(
            "password",
            "[profiles.x]\nbackend = \"postgres\"\nurl = \"u\"\npassword = \"FakePwKey\"\n",
        );
        assert!(why.contains("password_command"), "{why}");
        assert!(!why.contains("FakePwKey"), "{why}");
    }

    /// Nothing near enough, nothing suggested: a wrong guess is worse.
    #[test]
    fn a_key_like_no_other_gets_no_guess() {
        let why = refused(
            "far",
            "[profiles.x]\nbackend = \"postgres\"\nurl = \"u\"\nzzzzzz = 1\n",
        );
        assert!(why.contains("unknown field `zzzzzz`"), "{why}");
        assert!(!why.contains("did you mean"), "{why}");
    }

    /// A value in the wrong place is quoted by the message itself; a url
    /// among them is redacted.
    #[test]
    fn a_url_the_message_quotes_is_redacted() {
        let why = refused(
            "type",
            "[profiles.x]\nbackend = \"postgres://u:FakePw789@h/db\"\nurl = \"u\"\n",
        );
        assert!(!why.contains("FakePw789"), "{why}");
        assert!(why.contains("line 2"), "{why}");
        // a password with a space in it, and a Go DSN, which has no `://`
        for (tag, value, secret) in [
            ("space", "postgres://u:Fake Pw321@h/db", "Pw321"),
            ("dsn", "u:FakePwDsn@tcp(h:3306)/db", "FakePwDsn"),
        ] {
            let why = refused(
                tag,
                &format!("[profiles.x]\nbackend = \"{value}\"\nurl = \"u\"\n"),
            );
            assert!(!why.contains(secret), "{tag}: {why}");
        }
    }
}

//! Writing profiles back into the config file, without eating it.
//!
//! ## Why `toml_edit` and not `toml`
//!
//! Serialising the parsed struct back out would discard every comment,
//! the ordering, and the formatting. Someone's hand-written config should
//! survive a round trip through the UI untouched apart from the profile
//! that changed — a tool that silently reformats the file you asked it to
//! amend is a tool you stop letting near the file.
//!
//! ## Why there is no password field
//!
//! Not "the form hides it": there is nowhere to put one. `Draft` has no
//! password, so no path through this module can write credential material
//! to disk, which is the guarantee `config::Secret` exists to make. What
//! the form collects is a *source* — a command, an environment variable,
//! or nothing and prompt at connect time.
//!
//! The one way a password could still reach the file is inside a URL, and
//! that hole is closed below rather than left to the user to notice.

use crate::config::Backend;
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;

/// Where a profile's password comes from. Never the password itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Source {
    /// stdout of a command, run at connect time: `gopass show -o db/x`
    Command(String),
    /// the name of an environment variable holding it
    Env(String),
    /// neither — the connection is made with an empty password.
    ///
    /// Not "ask at connect time", which is what this was called while it
    /// was only a plan: adit owns the terminal and `one_of` returns an
    /// empty secret rather than prompting, deliberately — see the note in
    /// `run_secret_command` about a passphrase prompt that cannot reach
    /// you. The name stays `None` so nothing reads as a promise to ask.
    #[default]
    None,
}

impl Draft {
    /// The profile this draft would become, for testing a connection with
    /// it before anything is written.
    pub fn to_profile(&self) -> crate::config::Profile {
        crate::config::Profile {
            backend: self.backend,
            url: self.url.trim().to_owned(),
            user: self.user.trim().to_owned(),
            database: self.database.trim().to_owned(),
            password_command: match &self.secret {
                Source::Command(c) => Some(c.trim().to_owned()),
                _ => None,
            },
            password_env: match &self.secret {
                Source::Env(v) => Some(v.trim().to_owned()),
                _ => None,
            },
            read_only: self.read_only,
            group: Some(self.group.trim().to_owned()).filter(|g| !g.is_empty()),
            ..crate::config::Profile::default()
        }
    }
}

/// A profile as the form collects it. Deliberately not `config::Profile`:
/// that has `password_command`, `password_env`, `url_command` and the rest
/// of the three-spellings machinery, and a form that could set all of them
/// would be a TOML editor with extra steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub name: String,
    pub backend: Backend,
    pub url: String,
    pub user: String,
    pub database: String,
    pub secret: Source,
    pub read_only: Option<bool>,
    /// the `[groups]` heading; empty for none
    pub group: String,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            name: String::new(),
            backend: Backend::Postgres,
            url: String::new(),
            user: String::new(),
            database: String::new(),
            secret: Source::None,
            read_only: None,
            group: String::new(),
        }
    }
}

/// Every engine, in the order the form offers them. One list, so a fifth
/// is one line rather than four match arms in three places.
pub const BACKENDS: [Backend; 4] = [
    Backend::ClickHouse,
    Backend::MySql,
    Backend::Postgres,
    Backend::Sqlite,
];

/// The spelling the config uses, which is also what the form shows.
pub fn backend_name(b: Backend) -> &'static str {
    match b {
        Backend::ClickHouse => "clickhouse",
        Backend::Postgres => "postgres",
        Backend::MySql => "mysql",
        Backend::Sqlite => "sqlite",
        Backend::Redis => "redis",
    }
}

/// Is this URL's authority carrying `user:password@`, against something
/// that is not this machine?
///
/// The config design tolerates a literal URL — `config::Profile` says so:
/// a throwaway `postgres://u:p@localhost/db` for a local stack is not
/// worth a secret store. It does not tolerate one against a real server,
/// and a form is exactly where somebody pastes a DSN out of a password
/// manager without thinking about where it is about to be written.
fn inline_password(url: &str) -> Option<&str> {
    let after_scheme = url.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?']).next()?;
    let (userinfo, host) = authority.rsplit_once('@')?;
    if !userinfo.contains(':') {
        return None;
    }
    // an IPv6 literal is bracketed and full of colons, so the port cannot
    // be split off by the first one — `[::1]:5432` would give `[`
    let bare = if host.starts_with('[') {
        host.split_inclusive(']').next().unwrap_or(host)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    let local =
        matches!(bare, "localhost" | "127.0.0.1" | "::1" | "[::1]") || bare.starts_with("127.");
    if local { None } else { Some(bare) }
}

impl Draft {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.name.trim().is_empty(), "the profile needs a name");
        ensure!(
            !self.name.contains(['.', '"', '\'', '[', ']', '\n']),
            "`{}` cannot be a profile name: it would not survive being a \
             TOML key, and the name is also what `-p` takes",
            self.name
        );
        // the conn key for a secondary database is `profile/database`, so a
        // slash in a profile name would make the two indistinguishable
        ensure!(
            !self.name.contains('/'),
            "`/` separates a profile from a database in adit's connection \
             names, so it cannot be in a profile name"
        );
        ensure!(!self.url.trim().is_empty(), "the profile needs a url");
        if let Some(host) = inline_password(&self.url) {
            bail!(
                "that url has a password in it, for {host}. adit's config \
                 holds references to credentials, not credentials — put it \
                 in the password command instead, or use `url_command` by \
                 hand for a url that must stay whole"
            );
        }
        match &self.secret {
            Source::Command(c) => ensure!(!c.trim().is_empty(), "the command is empty"),
            Source::Env(v) => {
                ensure!(!v.trim().is_empty(), "the variable name is empty");
                ensure!(
                    !v.contains('='),
                    "that is a variable *name*, not an assignment: `{v}`"
                );
            }
            Source::None => {}
        }
        Ok(())
    }
}

/// Read one profile out of the file as a draft the form can hold.
///
/// Refuses a profile the form cannot represent. `config::Profile` gives
/// every field three spellings — the value, a `_command` and an `_env` —
/// and the form offers only the literal one for all of them except the
/// password. Opening such a profile and saving it would quietly drop the
/// `url_command` that makes it work, so it is not opened at all.
pub fn draft_from(path: &Path, name: &str) -> Result<Draft> {
    let cfg = crate::config::Config::load(path)?;
    let p = cfg
        .profiles
        .get(name)
        .with_context(|| format!("there is no profile called `{name}` in {}", path.display()))?;

    let indirect = [
        ("url_command", p.url_command.is_some()),
        ("url_env", p.url_env.is_some()),
        ("user_command", p.user_command.is_some()),
        ("user_env", p.user_env.is_some()),
    ];
    let used: Vec<&str> = indirect
        .iter()
        .filter(|(_, set)| *set)
        .map(|(k, _)| *k)
        .collect();
    ensure!(
        used.is_empty(),
        "`{name}` uses {}, which this form cannot show — editing it here \
         would drop it. Edit the file directly.",
        used.join(" and ")
    );

    // The form would draw this url on screen, and a screen is shared,
    // recorded and screenshotted. Saving one is already refused; showing
    // one is the same decision a step earlier.
    ensure!(
        inline_password(&p.url).is_none(),
        "`{name}`'s url carries a password, which this form would print on \
         screen. Edit the file directly, or move it to password_command."
    );

    Ok(Draft {
        name: name.to_owned(),
        backend: p.backend,
        url: p.url.clone(),
        user: p.user.clone(),
        database: p.database.clone(),
        secret: match (&p.password_command, &p.password_env) {
            (Some(c), _) => Source::Command(c.clone()),
            (_, Some(v)) => Source::Env(v.clone()),
            _ => Source::None,
        },
        read_only: p.read_only,
        group: p.group.clone().unwrap_or_default(),
    })
}

/// Add or replace one profile, leaving everything else in the file exactly
/// as it was.
/// `replacing` is the profile this draft opened on, when it is an edit.
/// A rename removes the old entry in the *same* document as it writes the
/// new one: two writes could be interrupted between them, and the state
/// that leaves is the old profile gone and the new one absent.
pub fn upsert(path: &Path, draft: &Draft, replacing: Option<&str>) -> Result<()> {
    draft.validate()?;
    let mut doc = read_doc(path)?;
    let name = draft.name.trim();

    let profiles = doc["profiles"].or_insert(toml_edit::table());
    if let Some(t) = profiles.as_table_mut() {
        // not inline: a profile is a section with a header, like every
        // other one in the file
        t.set_implicit(true);
    }
    // A name already in the file belongs to that profile. Saving over it
    // from the add form, or renaming onto it, would replace a profile the
    // form never showed — under `adit -g`, possibly one outside the scope,
    // password command and all. Checked against the file, which sees every
    // profile, not against what the session lists.
    let taken = profiles.as_table().is_some_and(|t| t.contains_key(name));
    ensure!(
        !taken || replacing == Some(name),
        "a profile called `{name}` already exists — pick another name, or edit that one"
    );
    // A rename moves the table to its new name before the form's fields go
    // in, so what the form never showed goes with it: `production`, and the
    // comments. Rebuilt from the draft, a production profile came back
    // unmarked. The old name goes in this same document, not a second write.
    if let Some(old) = replacing.filter(|o| *o != name)
        && let Some(t) = profiles.as_table_mut()
        && let Some(moved) = t.remove(old)
    {
        t.insert(name, moved);
    }
    let entry = &mut profiles[name];
    if entry.is_none() {
        *entry = toml_edit::table();
    }
    let Some(t) = entry.as_table_mut() else {
        bail!("`profiles.{name}` is in the file but is not a table");
    };

    t["backend"] = toml_edit::value(backend_name(draft.backend));
    t["url"] = toml_edit::value(draft.url.trim());
    set_or_clear(t, "user", draft.user.trim());
    set_or_clear(t, "database", draft.database.trim());
    set_or_clear(t, "group", draft.group.trim());
    match draft.read_only {
        Some(v) => t["read_only"] = toml_edit::value(v),
        None => {
            t.remove("read_only");
        }
    }

    // the three password spellings are mutually exclusive, so changing the
    // source has to remove the other one — otherwise a profile switched
    // from a command to a variable keeps both and fails to load
    t.remove("password_command");
    t.remove("password_env");
    match &draft.secret {
        Source::Command(c) => t["password_command"] = toml_edit::value(c.trim()),
        Source::Env(v) => t["password_env"] = toml_edit::value(v.trim()),
        Source::None => {}
    }

    write_atomically(path, &doc.to_string())
}

/// Remove a profile. Everything else in the file is left alone.
pub fn remove(path: &Path, name: &str) -> Result<()> {
    let mut doc = read_doc(path)?;
    let Some(profiles) = doc.get_mut("profiles").and_then(|p| p.as_table_mut()) else {
        bail!("there are no profiles in {}", path.display());
    };
    ensure!(
        profiles.remove(name).is_some(),
        "there is no profile called `{name}` in {}",
        path.display()
    );
    write_atomically(path, &doc.to_string())
}

fn set_or_clear(t: &mut toml_edit::Table, key: &str, value: &str) {
    if value.is_empty() {
        t.remove(key);
    } else {
        t[key] = toml_edit::value(value);
    }
}

fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    if !path.exists() {
        return Ok(toml_edit::DocumentMut::new());
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.parse::<toml_edit::DocumentMut>()
        .map_err(|e| crate::config::parse_failure(path, &text, e.span(), e.message()))
}

/// Write via a temporary file in the same directory, then rename.
///
/// A crash midway through must not leave a truncated config: that file is
/// the only way into every database, and a half-written one locks the user
/// out of all of them at once. `rename` within a directory is atomic, so
/// the file is either the old one or the new one and never neither.
///
/// `0600` from creation rather than afterwards, for the reason
/// `config::write_example` gives: between `create` and `chmod` the file is
/// readable by everyone, and this one holds the commands that fetch
/// credentials. A file that already exists keeps its own mode, copied
/// across before the rename: the new file is a different file, and left
/// alone it would turn a config locked down to 0400 back into 0600.
///
/// A symlink is followed and its target replaced, not the link: a config
/// kept in a dotfiles repository and linked into place would otherwise
/// become a plain file, and the repository's copy would silently stop
/// being the one in use.
pub fn write_atomically(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let resolved = match std::fs::canonicalize(path) {
        Ok(target) => target,
        // nothing there yet: it is created where it was asked for
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e).with_context(|| format!("resolving {}", path.display())),
    };
    let path = resolved.as_path();
    #[cfg(unix)]
    let keep = std::fs::metadata(path).ok().map(|m| {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o7777
    });
    let parent = path.parent().unwrap_or(Path::new("."));
    crate::config::create_private_dir(parent)?;

    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options
        .open(&temp)
        .with_context(|| format!("creating {}", temp.display()))?;
    let written = f
        .write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .with_context(|| format!("writing {}", temp.display()));
    drop(f);
    #[cfg(unix)]
    let written = written.and_then(|()| match keep {
        Some(mode) => {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(mode))
                .with_context(|| format!("keeping the mode of {}", path.display()))
        }
        None => Ok(()),
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HAND_WRITTEN: &str = r#"# My databases.
# The analytics one is slow before 09:00.

default_access = "read-only"
default_profile = "ch-dev"

[profiles.ch-dev]
backend = "clickhouse"
# this host moved in March
url = "http://ch.example:8123"
user = "me"
password_command = "gopass show -o db/ch"

[profiles.pg-dev]
backend = "postgres"
url = "postgres://pg.example:5432/app"
user = "me"
"#;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "adit-edit-{}-{name}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join("config.toml")
    }

    fn written(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).expect("the file should exist")
    }

    /// A first profile saved where no directory exists yet: the directory
    /// adit makes is its owner's alone, so the config it wrote loads. Under
    /// a `002` umask it came out `775` and was refused.
    #[cfg(unix)]
    #[test]
    fn a_directory_made_for_a_new_config_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("adit-edit-fresh-{}", std::process::id()));
        let path = root.join("a/b/config.toml");
        let saved = upsert(&path, &draft("my-new"), None);
        let modes: Vec<u32> = ["a", "a/b"]
            .iter()
            .map(|d| std::fs::metadata(root.join(d)).map_or(0, |m| m.permissions().mode() & 0o777))
            .collect();
        let loaded = crate::config::Config::load(&path);
        std::fs::remove_dir_all(&root).ok();
        saved.expect("saved");
        assert!(modes.iter().all(|m| *m == 0o700), "modes {modes:?}");
        assert!(loaded.is_ok(), "{:#}", loaded.unwrap_err());
    }

    /// Saving into a file that will not parse says where, and does not
    /// quote the line: it may hold a password.
    #[test]
    fn a_broken_file_is_located_not_quoted() {
        let path = scratch("broken");
        std::fs::write(&path, "[profiles.x]\nurl = \"mysql://u:FakePwEdit@h/db\n").unwrap();
        let why = format!(
            "{:#}",
            upsert(&path, &draft("new"), None).expect_err("refused")
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        assert!(!why.contains("FakePwEdit"), "{why}");
        assert!(why.contains("line 2"), "{why}");
    }

    fn draft(name: &str) -> Draft {
        Draft {
            name: name.into(),
            backend: Backend::MySql,
            url: "mysql://my.example:3306".into(),
            user: "me".into(),
            database: "app".into(),
            secret: Source::Command("gopass show -o db/my".into()),
            read_only: Some(true),
            group: String::new(),
        }
    }

    /// The criterion the whole module turns on: someone's file comes back
    /// with its comments, its ordering and its other profiles intact.
    /// Adding a profile, or renaming one, onto a name already in the file
    /// is refused and the file left alone: it would replace a profile the
    /// form never showed — under `-g`, perhaps one outside the scope.
    #[test]
    fn a_taken_name_is_refused_not_overwritten() {
        let path = scratch("taken");
        std::fs::write(&path, HAND_WRITTEN).expect("write");
        let before = written(&path);

        let why = upsert(&path, &draft("pg-dev"), None).expect_err("an add onto pg-dev");
        assert!(why.to_string().contains("already exists"), "{why}");
        let why =
            upsert(&path, &draft("pg-dev"), Some("ch-dev")).expect_err("a rename onto pg-dev");
        assert!(why.to_string().contains("already exists"), "{why}");
        assert_eq!(written(&path), before, "the file changed");

        // the control: editing pg-dev itself is fine
        upsert(&path, &draft("pg-dev"), Some("pg-dev")).expect("an edit in place");
    }

    /// The group goes in, comes back out to edit, and goes away when
    /// emptied — with the hand-written parts of the file left alone.
    #[test]
    fn a_group_round_trips_through_the_form() {
        let path = scratch("group");
        std::fs::write(&path, HAND_WRITTEN).expect("write");
        let mut d = draft("orders-live");
        d.group = "prod".into();
        upsert(&path, &d, None).expect("upsert");
        let after = written(&path);
        assert!(after.contains("group = \"prod\""), "{after}");
        assert!(after.contains("# My databases."), "a comment went");
        assert_eq!(
            draft_from(&path, "orders-live").expect("read back").group,
            "prod"
        );

        d.group = String::new();
        upsert(&path, &d, Some("orders-live")).expect("upsert");
        assert!(
            !written(&path).contains("group ="),
            "an emptied group was left behind"
        );
    }

    #[test]
    fn a_hand_written_config_survives_a_round_trip() {
        let path = scratch("roundtrip");
        std::fs::write(&path, HAND_WRITTEN).expect("write");

        upsert(&path, &draft("my-dev"), None).expect("upsert");
        let after = written(&path);

        assert!(after.contains("# My databases."), "the header comment went");
        assert!(
            after.contains("# the analytics one is slow before 09:00.")
                || after.contains("# The analytics one is slow before 09:00."),
            "a comment went:\n{after}"
        );
        assert!(
            after.contains("# this host moved in March"),
            "a comment inside a profile went:\n{after}"
        );
        assert!(after.contains("[profiles.ch-dev]"), "a profile went");
        assert!(after.contains("[profiles.pg-dev]"), "a profile went");
        assert!(
            after.contains("[profiles.my-dev]"),
            "the new one is missing"
        );
        // and the file still loads
        let cfg: crate::config::Config = toml::from_str(&after).expect("still valid");
        assert_eq!(cfg.profiles.len(), 3);
        assert_eq!(cfg.default_profile.as_deref(), Some("ch-dev"));
    }

    /// There is no password field, so the guarantee is structural — but
    /// the *source* must land in the file as a reference and nothing else.
    #[test]
    fn only_a_reference_to_the_secret_is_written() {
        let path = scratch("reference");
        upsert(&path, &draft("my-dev"), None).expect("upsert");
        let after = written(&path);

        assert!(after.contains(r#"password_command = "gopass show -o db/my""#));
        assert!(!after.contains("password ="), "a literal password key");
        let cfg: crate::config::Config = toml::from_str(&after).expect("valid");
        let p = &cfg.profiles["my-dev"];
        assert_eq!(p.password_command.as_deref(), Some("gopass show -o db/my"));
        assert_eq!(p.password_env, None);
    }

    /// The three spellings are mutually exclusive, so switching sources has
    /// to clear the other — a profile carrying both fails to load, which
    /// would be adit breaking a config it wrote itself.
    #[test]
    fn changing_the_secret_source_clears_the_previous_one() {
        let path = scratch("switch");
        upsert(&path, &draft("my-dev"), None).expect("first");
        assert!(written(&path).contains("password_command"));

        let mut d = draft("my-dev");
        d.secret = Source::Env("ADIT_MY_PW".into());
        // an edit says which profile it is editing, as the form does
        upsert(&path, &d, Some("my-dev")).expect("second");
        let after = written(&path);
        assert!(after.contains(r#"password_env = "ADIT_MY_PW""#));
        assert!(
            !after.contains("password_command"),
            "both spellings are in the file:\n{after}"
        );

        let mut d = draft("my-dev");
        d.secret = Source::None;
        upsert(&path, &d, Some("my-dev")).expect("third");
        let after = written(&path);
        assert!(!after.contains("password_env"), "{after}");
        assert!(!after.contains("password_command"), "{after}");
    }

    /// The one way credential material could still reach the file. The
    /// config design tolerates a literal URL for a throwaway local stack —
    /// `config::Profile` says so — and a form is exactly where somebody
    /// pastes a real DSN out of a password manager.
    #[test]
    fn a_url_with_a_password_in_it_is_refused_unless_it_is_local() {
        let mut d = draft("my-dev");
        d.url = "postgres://me:hunter2@db.example:5432/app".into();
        let why = d.validate().expect_err("it should refuse").to_string();
        assert!(why.contains("db.example"), "{why}");
        assert!(why.contains("password command"), "{why}");

        // the dev stack's own spelling, which the shipped example uses
        for ok in [
            "postgres://adit:adit@127.0.0.1:15432/adit_dev",
            "mysql://adit:adit@localhost:13306/adit_dev",
            "postgres://adit:adit@[::1]:5432/adit_dev",
        ] {
            d.url = ok.into();
            d.validate()
                .unwrap_or_else(|e| panic!("{ok} was refused: {e}"));
        }

        // and a url with no password at all is fine anywhere
        d.url = "postgres://db.example:5432/app".into();
        d.validate().expect("no userinfo");
        d.url = "postgres://me@db.example:5432/app".into();
        d.validate().expect("a user but no password");
    }

    #[test]
    fn the_file_is_not_world_readable() {
        let path = scratch("perms");
        upsert(&path, &draft("my-dev"), None).expect("upsert");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "mode was {mode:o}");
        }
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).expect("stat").permissions().mode() & 0o777
    }

    /// The new file is written beside the old and renamed over it, so it
    /// has the new file's mode unless that is copied across: a config
    /// somebody locked down to 0400 came back 0600, and the test that was
    /// meant to catch it only asked for "no looser than 0600".
    #[cfg(unix)]
    #[test]
    fn an_existing_file_keeps_its_exact_mode() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("keep-perms");
        std::fs::write(&path, HAND_WRITTEN).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).expect("chmod");

        upsert(&path, &draft("my-dev"), None).expect("upsert");

        assert_eq!(mode_of(&path), 0o400, "mode was {:o}", mode_of(&path));
        assert!(written(&path).contains("[profiles.my-dev]"));
    }

    /// A config kept in a dotfiles repository and linked into place stays
    /// linked. Renaming over the link replaced it with a plain file, and
    /// the repository's copy silently stopped being the one adit used.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_is_still_a_symlink_after_a_save() {
        let path = scratch("symlink");
        let target = path.with_file_name("dotfiles-config.toml");
        std::fs::write(&target, HAND_WRITTEN).expect("write");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");

        upsert(&path, &draft("my-dev"), None).expect("upsert");

        let link = std::fs::symlink_metadata(&path).expect("lstat");
        assert!(
            link.file_type().is_symlink(),
            "the link was replaced by a file"
        );
        assert!(
            written(&target).contains("[profiles.my-dev]"),
            "the target does not hold the new text"
        );
        assert!(written(&target).contains("# this host moved in March"));
    }

    /// A refused draft must not have touched the file. Validation happens
    /// before the read, so there is nothing to undo — this is the test
    /// that keeps it that way.
    #[test]
    fn a_refused_draft_leaves_the_file_alone() {
        let path = scratch("refused");
        std::fs::write(&path, HAND_WRITTEN).expect("write");

        let mut d = draft("my-dev");
        d.url = "postgres://me:hunter2@db.example/app".into();
        upsert(&path, &d, None).expect_err("it should refuse");
        assert_eq!(written(&path), HAND_WRITTEN, "the file changed anyway");

        let mut d = draft("");
        d.name = "  ".into();
        upsert(&path, &d, None).expect_err("a nameless profile");
        assert_eq!(written(&path), HAND_WRITTEN);
    }

    /// `/` is how adit spells "this database on that profile", so a
    /// profile containing one would be indistinguishable from a secondary
    /// connection.
    /// The form draws the url, and a screen is shared, recorded and
    /// screenshotted. Refusing to *open* such a profile is the same
    /// decision as refusing to save one, a step earlier.
    #[test]
    fn a_profile_whose_url_hides_a_password_will_not_open_in_the_form() {
        let path = scratch("no-show");
        std::fs::write(
            &path,
            "[profiles.leaky]\nbackend = \"postgres\"\n\
             url = \"postgres://me:hunter2@db.example/app\"\n",
        )
        .expect("write");

        let why = draft_from(&path, "leaky")
            .expect_err("it should refuse")
            .to_string();
        assert!(why.contains("on screen"), "{why}");
        assert!(!why.contains("hunter2"), "the refusal echoed it");

        // the dev-stack spelling is still editable: it is loopback, and
        // the config design says so explicitly
        std::fs::write(
            &path,
            "[profiles.local]\nbackend = \"postgres\"\n\
             url = \"postgres://adit:adit@127.0.0.1:15432/adit_dev\"\n",
        )
        .expect("write");
        draft_from(&path, "local").expect("loopback is fine");
    }

    #[test]
    fn a_name_that_would_break_a_connection_key_is_refused() {
        for bad in ["pg/other", "with.dot", "with\"quote", "with[bracket"] {
            let mut d = draft("x");
            d.name = bad.into();
            assert!(d.validate().is_err(), "`{bad}` was accepted");
        }
        for ok in ["pg-dev", "pg_dev", "PG2", "ch-east2"] {
            let mut d = draft("x");
            d.name = ok.into();
            d.validate()
                .unwrap_or_else(|e| panic!("`{ok}` was refused: {e}"));
        }
    }

    #[test]
    fn editing_a_profile_replaces_its_fields_and_not_its_neighbours() {
        let path = scratch("edit");
        std::fs::write(&path, HAND_WRITTEN).expect("write");

        let mut d = draft("ch-dev");
        d.backend = Backend::ClickHouse;
        d.url = "http://ch2.example:8123".into();
        d.user = "someone-else".into();
        upsert(&path, &d, Some("ch-dev")).expect("upsert");

        let cfg: crate::config::Config = toml::from_str(&written(&path)).expect("valid");
        assert_eq!(cfg.profiles["ch-dev"].url, "http://ch2.example:8123");
        assert_eq!(cfg.profiles["ch-dev"].user, "someone-else");
        assert_eq!(
            cfg.profiles["pg-dev"].url, "postgres://pg.example:5432/app",
            "the neighbour changed"
        );
    }

    /// A rename is one write, not a remove and an add: two writes can be
    /// interrupted between them, and that leaves the old profile gone and
    /// the new one absent — every connection in it lost.
    #[test]
    fn a_rename_removes_the_old_entry_in_the_same_write() {
        let path = scratch("rename");
        std::fs::write(&path, HAND_WRITTEN).expect("write");

        let mut d = draft("pg-prod");
        d.backend = Backend::Postgres;
        upsert(&path, &d, Some("pg-dev")).expect("upsert");

        let after = written(&path);
        assert!(
            !after.contains("[profiles.pg-dev]"),
            "the old name stayed:\n{after}"
        );
        assert!(after.contains("[profiles.pg-prod]"), "{after}");
        assert!(after.contains("[profiles.ch-dev]"), "a bystander went");

        let cfg: crate::config::Config = toml::from_str(&after).expect("valid");
        assert_eq!(cfg.profiles.len(), 2);
    }

    /// A rename moves the profile rather than rebuilding it, so what the
    /// form cannot show goes with it: `production`, and the comments around
    /// it. Rebuilt, a production profile lost its label and the question
    /// before `␣r` made it writable. Both spellings are checked, since the
    /// url says `prod` and a lost `false` would turn into a guessed `true`.
    #[test]
    fn a_rename_keeps_what_the_form_does_not_show() {
        for flag in [true, false] {
            let path = scratch(&format!("rename-production-{flag}"));
            std::fs::write(
                &path,
                format!(
                    "# the warehouse\n[profiles.warehouse]\nbackend = \"postgres\"\n\
                     url = \"postgres://prod-wh.example:5432/app\"\n\
                     # never write here\nproduction = {flag}\nread_only = true\n"
                ),
            )
            .expect("write");

            let mut d = draft_from(&path, "warehouse").expect("opens in the form");
            d.name = "analytics".into();
            upsert(&path, &d, Some("warehouse")).expect("renamed");

            let after = written(&path);
            let cfg: crate::config::Config = toml::from_str(&after).expect("valid");
            assert!(!cfg.profiles.contains_key("warehouse"), "{after}");
            let p = &cfg.profiles["analytics"];
            assert_eq!(p.production, Some(flag), "{after}");
            assert_eq!(p.is_production("analytics"), flag, "{after}");
            assert_eq!(p.read_only, Some(true), "{after}");
            assert!(after.contains("# the warehouse"), "{after}");
            assert!(after.contains("# never write here"), "{after}");
        }
    }

    /// Editing without renaming must not remove anything.
    #[test]
    fn editing_under_the_same_name_keeps_it() {
        let path = scratch("same-name");
        std::fs::write(&path, HAND_WRITTEN).expect("write");
        let mut d = draft("pg-dev");
        d.backend = Backend::Postgres;
        upsert(&path, &d, Some("pg-dev")).expect("upsert");

        let cfg: crate::config::Config = toml::from_str(&written(&path)).expect("valid");
        assert_eq!(cfg.profiles.len(), 2);
        assert_eq!(cfg.profiles["pg-dev"].user, "me");
    }

    /// What the form would test a connection with, before writing it.
    #[test]
    fn the_draft_becomes_a_profile_with_the_source_in_the_right_field() {
        let d = draft("x");
        let p = d.to_profile();
        assert_eq!(p.password_command.as_deref(), Some("gopass show -o db/my"));
        assert_eq!(p.password_env, None);

        let mut d = draft("x");
        d.secret = Source::Env("ADIT_PW".into());
        let p = d.to_profile();
        assert_eq!(p.password_env.as_deref(), Some("ADIT_PW"));
        assert_eq!(p.password_command, None);

        let mut d = draft("x");
        d.secret = Source::None;
        let p = d.to_profile();
        assert_eq!(p.password_command, None);
        assert_eq!(p.password_env, None);
    }

    #[test]
    fn removing_a_profile_keeps_the_rest_and_the_comments() {
        let path = scratch("remove");
        std::fs::write(&path, HAND_WRITTEN).expect("write");

        remove(&path, "pg-dev").expect("remove");
        let after = written(&path);
        assert!(!after.contains("[profiles.pg-dev]"), "{after}");
        assert!(after.contains("[profiles.ch-dev]"), "{after}");
        assert!(after.contains("# My databases."), "{after}");

        remove(&path, "nope").expect_err("there is no such profile");
    }

    /// An empty field is an absent key, not `user = ""`. The loader treats
    /// them the same, but a file full of empty strings is one somebody has
    /// to read.
    #[test]
    fn empty_fields_are_left_out_rather_than_written_blank() {
        let path = scratch("empty");
        let mut d = draft("bare");
        d.user = String::new();
        d.database = "  ".into();
        d.read_only = None;
        d.secret = Source::None;
        upsert(&path, &d, None).expect("upsert");

        let after = written(&path);
        assert!(!after.contains("user ="), "{after}");
        assert!(!after.contains("database ="), "{after}");
        assert!(!after.contains("read_only ="), "{after}");
    }

    #[test]
    fn a_missing_file_is_created_rather_than_refused() {
        let path = scratch("missing");
        let _ = std::fs::remove_file(&path);
        upsert(&path, &draft("first"), None).expect("upsert");
        let cfg: crate::config::Config = toml::from_str(&written(&path)).expect("valid");
        assert_eq!(cfg.profiles.len(), 1);
    }

    /// The temporary file must not be left behind, or the config directory
    /// fills with half-written copies of a file full of credential
    /// references.
    #[test]
    fn no_temporary_file_is_left_behind() {
        let path = scratch("temp");
        upsert(&path, &draft("my-dev"), None).expect("upsert");
        let dir = path.parent().expect("parent");
        let strays: Vec<_> = std::fs::read_dir(dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                std::path::Path::new(n)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("tmp"))
            })
            .collect();
        assert!(strays.is_empty(), "left behind: {strays:?}");
    }
}

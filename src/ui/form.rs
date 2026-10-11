//! The add-and-edit-a-profile form.
//!
//! ## What it deliberately cannot collect
//!
//! A password. `config_edit::Draft` has no field for one, so this has
//! nowhere to put it — the form collects a *source* instead, and says so
//! on the row rather than leaving someone hunting for a password box that
//! does not exist. That is the whole point of the config design, and a
//! form is where it would otherwise be undone.
//!
//! ## Why the fields are computed rather than listed
//!
//! The row that holds the secret's value only exists when there is a
//! value to hold: choosing "prompt at connect" should not leave a dead
//! input on screen. So `fields()` is derived from the draft, and the
//! cursor is clamped into it whenever it changes — which is the bug this
//! shape prevents rather than a thing it merely tolerates.

use crate::config_edit::{Draft, Source};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Backend,
    Url,
    User,
    Database,
    Secret,
    /// the command, or the variable name — never the password
    SecretValue,
    Access,
    /// the `[groups]` heading it is drawn under; empty for none
    Group,
}

impl Field {
    /// Whether typing goes into this row, or whether it cycles.
    pub fn is_text(self) -> bool {
        matches!(
            self,
            Field::Name
                | Field::Url
                | Field::User
                | Field::Database
                | Field::SecretValue
                | Field::Group
        )
    }

    pub fn label(self, draft: &Draft) -> &'static str {
        match self {
            Field::Name => "name",
            Field::Backend => "engine",
            Field::Url => "url",
            Field::User => "user",
            Field::Database => "database",
            Field::Secret => "password from",
            Field::SecretValue => match draft.secret {
                Source::Command(_) => "command",
                Source::Env(_) => "variable",
                Source::None => "unused",
            },
            Field::Access => "access",
            Field::Group => "group",
        }
    }
}

pub struct Form {
    pub draft: Draft,
    /// the profile this is editing, or `None` when it is a new one. Kept
    /// so a rename removes the old entry rather than leaving two.
    pub editing: Option<String>,
    at: usize,
    /// why the last save was refused, shown until something changes
    pub error: Option<String>,
}

impl Form {
    pub fn adding() -> Self {
        Self {
            draft: Draft::default(),
            editing: None,
            at: 0,
            error: None,
        }
    }

    pub fn editing(name: &str, draft: Draft) -> Self {
        Self {
            draft,
            editing: Some(name.to_owned()),
            at: 0,
            error: None,
        }
    }

    /// The rows on screen, in order. Derived rather than fixed: the
    /// secret's value row does not exist when there is no value.
    pub fn fields(&self) -> Vec<Field> {
        let mut f = vec![
            Field::Name,
            Field::Backend,
            Field::Url,
            Field::User,
            Field::Database,
            Field::Secret,
        ];
        if self.draft.secret != Source::None {
            f.push(Field::SecretValue);
        }
        f.push(Field::Access);
        f.push(Field::Group);
        f
    }

    pub fn at(&self) -> usize {
        self.at
    }

    pub fn current(&self) -> Field {
        let fields = self.fields();
        fields[self.at.min(fields.len() - 1)]
    }

    pub fn next(&mut self) {
        self.at = (self.at + 1) % self.fields().len();
    }

    pub fn previous(&mut self) {
        let n = self.fields().len();
        self.at = (self.at + n - 1) % n;
    }

    /// What is in a row, for drawing.
    pub fn value(&self, f: Field) -> String {
        match f {
            Field::Name => self.draft.name.clone(),
            // the config's own spelling, from the one place that knows
            // it, so the form cannot drift from what it writes
            Field::Backend => crate::config_edit::backend_name(self.draft.backend).into(),
            Field::Url => self.draft.url.clone(),
            Field::User => self.draft.user.clone(),
            Field::Database => self.draft.database.clone(),
            Field::Secret => match self.draft.secret {
                Source::Command(_) => "a command".into(),
                Source::Env(_) => "an environment variable".into(),
                Source::None => "none — an empty password".into(),
            },
            Field::SecretValue => match &self.draft.secret {
                Source::Command(c) | Source::Env(c) => c.clone(),
                Source::None => String::new(),
            },
            Field::Access => match self.draft.read_only {
                Some(true) => "read-only".into(),
                Some(false) => "read-write".into(),
                None => "whatever default_access says".into(),
            },
            Field::Group => self.draft.group.clone(),
        }
    }

    pub fn push(&mut self, c: char) {
        self.error = None;
        match self.current() {
            Field::Name => self.draft.name.push(c),
            Field::Url => self.draft.url.push(c),
            Field::User => self.draft.user.push(c),
            Field::Database => self.draft.database.push(c),
            Field::Group => self.draft.group.push(c),
            Field::SecretValue => match &mut self.draft.secret {
                Source::Command(s) | Source::Env(s) => s.push(c),
                Source::None => {}
            },
            _ => {}
        }
    }

    pub fn pop(&mut self) {
        self.error = None;
        match self.current() {
            Field::Name => self.draft.name.pop(),
            Field::Url => self.draft.url.pop(),
            Field::User => self.draft.user.pop(),
            Field::Database => self.draft.database.pop(),
            Field::Group => self.draft.group.pop(),
            Field::SecretValue => match &mut self.draft.secret {
                Source::Command(s) | Source::Env(s) => s.pop(),
                Source::None => None,
            },
            _ => None,
        };
    }

    /// Move a non-text row on. The secret's text is carried between
    /// command and variable rather than cleared, because switching
    /// between them is usually a correction, not a fresh start.
    pub fn cycle(&mut self, forward: bool) {
        self.error = None;
        match self.current() {
            Field::Backend => {
                let all = crate::config_edit::BACKENDS;
                let at = all
                    .iter()
                    .position(|b| *b == self.draft.backend)
                    .unwrap_or(0);
                let step = if forward { 1 } else { all.len() - 1 };
                self.draft.backend = all[(at + step) % all.len()];
            }
            Field::Secret => {
                let carried = match &self.draft.secret {
                    Source::Command(s) | Source::Env(s) => s.clone(),
                    Source::None => String::new(),
                };
                self.draft.secret = match (&self.draft.secret, forward) {
                    (Source::Command(_), true) | (Source::None, false) => Source::Env(carried),
                    (Source::Env(_), true) | (Source::Command(_), false) => Source::None,
                    (Source::None, true) | (Source::Env(_), false) => Source::Command(carried),
                };
                // the value row may have just stopped existing
                let n = self.fields().len();
                self.at = self.at.min(n - 1);
            }
            Field::Access => {
                self.draft.read_only = match (self.draft.read_only, forward) {
                    (None, true) | (Some(false), false) => Some(true),
                    (Some(true), true) | (None, false) => Some(false),
                    (Some(false), true) | (Some(true), false) => None,
                };
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_form_starts_on_the_name() {
        let f = Form::adding();
        assert_eq!(f.current(), Field::Name);
        assert_eq!(f.editing, None);
    }

    /// Choosing "ask me at connect time" should not leave a dead input on
    /// screen, and moving off it must not leave the cursor past the end.
    #[test]
    fn the_secret_value_row_exists_only_when_there_is_a_value() {
        let mut f = Form::adding();
        assert!(
            !f.fields().contains(&Field::SecretValue),
            "prompt has no value"
        );

        while f.current() != Field::Secret {
            f.next();
        }
        f.cycle(true);
        assert_eq!(f.draft.secret, Source::Command(String::new()));
        assert!(f.fields().contains(&Field::SecretValue));

        // stand on the value row, then take it away
        f.next();
        assert_eq!(f.current(), Field::SecretValue);
        f.previous();
        f.cycle(false);
        assert_eq!(f.draft.secret, Source::None);
        assert!(f.at() < f.fields().len(), "the cursor is past the end");
    }

    /// Switching between a command and a variable is usually a correction,
    /// not a fresh start.
    #[test]
    fn the_secret_text_is_carried_between_sources() {
        let mut f = Form::adding();
        while f.current() != Field::Secret {
            f.next();
        }
        f.cycle(true);
        f.next();
        for c in "gopass show -o db/x".chars() {
            f.push(c);
        }
        assert_eq!(f.value(Field::SecretValue), "gopass show -o db/x");

        f.previous();
        f.cycle(true);
        assert_eq!(f.draft.secret, Source::Env("gopass show -o db/x".into()));
    }

    #[test]
    fn typing_goes_into_the_row_the_cursor_is_on() {
        let mut f = Form::adding();
        for c in "pg-dev".chars() {
            f.push(c);
        }
        assert_eq!(f.draft.name, "pg-dev");

        f.next();
        // the engine row is not text: typing must not land in the name
        f.push('x');
        assert_eq!(
            f.draft.name, "pg-dev",
            "a keystroke leaked into another row"
        );

        f.next();
        for c in "postgres://h:5432".chars() {
            f.push(c);
        }
        assert_eq!(f.draft.url, "postgres://h:5432");
    }

    #[test]
    fn backspace_takes_from_the_current_row_only() {
        let mut f = Form::adding();
        for c in "abc".chars() {
            f.push(c);
        }
        f.pop();
        assert_eq!(f.draft.name, "ab");
        f.next();
        f.pop();
        assert_eq!(f.draft.name, "ab", "it took from another row");
    }

    /// Derived from the engine list rather than naming three, so a fifth
    /// engine is covered without editing this.
    #[test]
    fn every_engine_is_reachable_both_ways() {
        let all = crate::config_edit::BACKENDS;
        let mut f = Form::adding();
        f.next();
        assert_eq!(f.current(), Field::Backend);

        let mut seen = vec![f.value(Field::Backend)];
        for _ in 1..all.len() {
            f.cycle(true);
            seen.push(f.value(Field::Backend));
        }
        seen.sort();
        let mut expected: Vec<String> = all
            .iter()
            .map(|b| crate::config_edit::backend_name(*b).to_string())
            .collect();
        expected.sort();
        assert_eq!(seen, expected, "an engine cannot be reached by cycling");

        // the loop above moved len-1 times; one more completes the turn
        f.cycle(true);
        // and comes back where it started — which is the
        // *default* engine, not the list's first entry. Asserting the
        // latter is how this failed when it was first written.
        assert_eq!(f.value(Field::Backend), seen_first(&mut Form::adding()));

        // and the two directions are inverses, which is the part that was
        // written backwards the first time
        let here = f.value(Field::Backend);
        f.cycle(false);
        assert_ne!(f.value(Field::Backend), here);
        f.cycle(true);
        assert_eq!(f.value(Field::Backend), here);
    }

    fn seen_first(f: &mut Form) -> String {
        f.next();
        f.value(Field::Backend)
    }

    #[test]
    fn access_cycles_through_unset() {
        let mut f = Form::adding();
        while f.current() != Field::Access {
            f.next();
        }
        assert_eq!(f.draft.read_only, None);
        f.cycle(true);
        assert_eq!(f.draft.read_only, Some(true));
        f.cycle(true);
        assert_eq!(f.draft.read_only, Some(false));
        f.cycle(true);
        assert_eq!(f.draft.read_only, None, "it should come back round");
    }

    #[test]
    fn moving_wraps_at_both_ends() {
        let mut f = Form::adding();
        f.previous();
        assert_eq!(f.current(), Field::Group, "up from the first row");
        f.next();
        assert_eq!(f.current(), Field::Name);
    }

    /// A rename has to remove the old entry, so the form remembers which
    /// profile it opened on.
    #[test]
    fn editing_remembers_the_original_name() {
        let d = Draft {
            name: "pg-dev".into(),
            ..Draft::default()
        };
        let mut f = Form::editing("pg-dev", d);
        for _ in 0..6 {
            f.pop();
        }
        for c in "pg-prod".chars() {
            f.push(c);
        }
        assert_eq!(f.draft.name, "pg-prod");
        assert_eq!(f.editing.as_deref(), Some("pg-dev"));
    }

    /// The label on the value row says what is wanted, so nobody types a
    /// password into a box labelled "command".
    #[test]
    fn the_value_row_is_labelled_by_its_source() {
        let mut f = Form::adding();
        f.draft.secret = Source::Command(String::new());
        assert_eq!(Field::SecretValue.label(&f.draft), "command");
        f.draft.secret = Source::Env(String::new());
        assert_eq!(Field::SecretValue.label(&f.draft), "variable");
    }

    #[test]
    fn typing_clears_the_last_error() {
        let mut f = Form::adding();
        f.error = Some("nope".into());
        f.push('a');
        assert_eq!(f.error, None);
    }
}

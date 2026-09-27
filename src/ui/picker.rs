//! The profile picker, an overlay over the three panes.

use crate::conn::ProfileRow;
use ratatui::widgets::ListState;

pub struct Picker {
    pub rows: Vec<ProfileRow>,
    pub state: ListState,
}

impl Picker {
    /// Opens on the active profile, so `^P` then `⏎` is a no-op rather than a
    /// switch to whatever happened to be listed first.
    pub fn open(rows: &[ProfileRow], active: &str) -> Self {
        let at = rows.iter().position(|r| r.name == active).unwrap_or(0);
        Self {
            rows: rows.to_vec(),
            state: ListState::default().with_selected(Some(at)),
        }
    }

    pub fn chosen(&self) -> Option<&str> {
        self.rows
            .get(self.state.selected().unwrap_or(0))
            .map(|r| r.name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<ProfileRow> {
        vec![
            ProfileRow {
                name: "ch-dev".into(),
                production: false,
            },
            ProfileRow {
                name: "pg-prod".into(),
                production: true,
            },
        ]
    }

    #[test]
    fn the_picker_opens_on_the_active_profile() {
        assert_eq!(Picker::open(&rows(), "pg-prod").chosen(), Some("pg-prod"));
    }

    #[test]
    fn an_unknown_active_profile_does_not_panic() {
        assert_eq!(Picker::open(&rows(), "gone").chosen(), Some("ch-dev"));
    }

    #[test]
    fn an_empty_list_has_nothing_to_choose() {
        assert_eq!(Picker::open(&[], "x").chosen(), None);
    }
}

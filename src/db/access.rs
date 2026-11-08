//! Whether a connection may write, and how that is held server-side.
//!
//! Every mechanism below was measured against the `dev/compose.yaml`
//! fixtures; `adit --readonly-check` re-runs those measurements. A client
//! keyword filter is deliberately absent. MariaDB additionally requires
//! the server to prepare EXPLAIN, refusing compound/control commands that
//! could end the guard transaction before writing.

/// What a connection is allowed to do. Two variants rather than a `bool`,
/// so no call site can read the polarity backwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
}

impl Access {
    pub fn read_only(flag: bool) -> Self {
        if flag {
            Access::ReadOnly
        } else {
            Access::ReadWrite
        }
    }

    pub fn is_read_only(self) -> bool {
        self == Access::ReadOnly
    }

    /// For the status bar. Short, because it sits next to the profile name.
    pub fn label(self) -> &'static str {
        match self {
            Access::ReadWrite => "rw",
            Access::ReadOnly => "ro",
        }
    }
}

/// `readonly=2`, never `1`: level 1 also refuses the client's own formatting
/// settings, so `output_format_json_quote_decimals` stops arriving and
/// decimals lose precision. Level 2 accepts settings and still refuses every
/// write, and refuses to lower itself — both `SET readonly=0` and a trailing
/// `SETTINGS readonly=0` come back as code 164.
pub const CLICKHOUSE_READONLY: (&str, &str) = ("readonly", "2");

/// A transaction, not a session setting. A session setting lives on one
/// pooled connection, is lost on reconnect and can be undone by the user's
/// own SQL; a transaction's access mode cannot be changed once a statement
/// has run inside it.
pub const PG_BEGIN_READ_ONLY: &str = "START TRANSACTION READ ONLY";

/// Postgres needs only the transaction. MySQL needs this as well, because
/// DDL there commits the surrounding transaction before running, which lets
/// `CREATE TABLE` straight through a read-only transaction — measured, not
/// assumed. The session setting refuses DDL and DML alike, and is re-sent
/// before every statement so a user's `SET SESSION TRANSACTION READ WRITE`
/// cannot survive on a pooled connection.
pub const MYSQL_SESSION_READ_ONLY: &str = "SET SESSION TRANSACTION READ ONLY";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polarity_matches_the_config_flag() {
        assert_eq!(Access::read_only(true), Access::ReadOnly);
        assert_eq!(Access::read_only(false), Access::ReadWrite);
        assert!(Access::read_only(true).is_read_only());
    }

    #[test]
    fn the_status_bar_label_distinguishes_the_two() {
        assert_eq!(Access::ReadOnly.label(), "ro");
        assert_eq!(Access::ReadWrite.label(), "rw");
    }

    #[test]
    fn clickhouse_level_is_two() {
        // level 1 would silently drop our decimal formatting settings
        assert_eq!(CLICKHOUSE_READONLY.1, "2");
    }
}

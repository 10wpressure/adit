//! Checks that need real servers, so they cannot be `#[test]`s.
//!
//! Each is a subcommand rather than a test binary: `adit --cancel-check`,
//! `adit --readonly-check`. Both are wired into `mise run smoke`.

pub mod cancel;
pub mod read_only;
pub mod switch;

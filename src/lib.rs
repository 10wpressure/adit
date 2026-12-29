#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod batch;
pub mod config;
pub mod config_edit;
pub mod conn;
pub mod db;
pub mod output;
#[cfg(feature = "dev")]
pub mod seed;
pub mod ui;

#[cfg(all(test, feature = "dev"))]
mod fuzz_tests;

///  prints startup splits to stderr. Off by default, and
/// never on the hot path — a target nobody measures is a wish.
pub fn timing(label: &str, at: std::time::Duration) {
    if std::env::var_os("ADIT_TIMING").is_some() {
        eprintln!("adit: {label} at {at:.1?}");
    }
}

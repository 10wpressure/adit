//! Standalone graphical client for macOS.
#[cfg(target_os = "macos")]
mod completion;
#[cfg(target_os = "macos")]
mod desktop;
#[cfg(target_os = "macos")]
mod drafts;
#[cfg(target_os = "macos")]
mod grid;
#[cfg(target_os = "macos")]
mod tabs;
#[cfg(target_os = "macos")]
mod worksheet;

fn main() -> anyhow::Result<()> {
    if let Some(arg) = std::env::args_os().nth(1) {
        anyhow::ensure!(
            arg == "--help" || arg == "-h",
            "unsupported argument; use adit-gui --help"
        );
        println!(
            "adit-gui — read-only desktop SQL client\n\nReads the usual Adit config. Select a profile to connect."
        );
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    return desktop::run();
    #[cfg(not(target_os = "macos"))]
    anyhow::bail!("the Adit desktop prototype currently supports macOS")
}

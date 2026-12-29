use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    process::Command,
};

pub fn fixture(tag: &str) -> anyhow::Result<std::path::PathBuf> {
    let dir = std::env::temp_dir().join(format!("adit-query-{tag}-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    fs::create_dir(dir.join("adit"))?;
    let database = dir.join("fixture.db");
    fs::File::create(&database)?;
    let config = dir.join("adit/config.toml");
    fs::write(
        &config,
        format!(
            "[profiles.fixture]\nbackend = \"sqlite\"\nurl = {:?}\nread_only = false\n",
            database.display().to_string()
        ),
    )?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    Ok(dir)
}

pub fn run(dir: &std::path::Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_adit"))
        .current_dir(dir)
        .args(args)
        .env("XDG_CONFIG_HOME", dir)
        .output()
}

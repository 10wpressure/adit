# Contributing to Adit

Start with the [architecture guide](docs/ARCHITECTURE.md) for the query
path, access policy and session lifecycle. For security issues, follow
[private reporting instructions](SECURITY.md).

## Local checks

The minimum Rust version is set in [Cargo.toml](Cargo.toml).
[mise.toml](mise.toml) pins the development toolchain.

```sh
mise run check
```

This runs formatting, Clippy with warnings denied, unit tests and process
tests. The tests use temporary SQLite files, offline clients and loopback
stubs. To run the checks individually without mise, use the following
commands.

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

For adapter or SQL changes, run `mise run full-check` with Docker.
It includes the [database fixtures and MariaDB regressions](dev/README.md).
On macOS, run `cargo run --features gui --bin adit-gui` to test desktop
changes with a local profile.

`mise run hooks` installs a pre-commit hook for the fast checks.
`mise run install-on-commit` installs an optional post-commit hook that
reinstalls Adit in the background. Check `.git/adit-install.log` for failures.
These commands replace hooks at the corresponding paths.

## Changes and tests

- Keep backend behavior in `src/db/`. Match the `Db` variants explicitly
  and expose capabilities shared by callers.
- Keep slow work outside the UI loop and registry lock. Test delayed
  replies and cancellation when changing connection or tab ownership.
- Preserve structured database errors. Use the existing redaction paths
  when adding diagnostics. Avoid printing SQL, config lines or raw errors.
- Put focused unit tests beside the code, shared terminal tests in
  `src/ui/tests/` and executable-level regressions in `tests/`. For a
  refusal test, include a control showing that the operation can succeed
  under the intended conditions.
- Explain unusual invariants in comments. Keep private ticket IDs,
  credentials and work-specific examples out of code, fixtures and commits.
  Give lint suppressions a reason.

For a pull request, describe the user-visible change, the checks you ran
and any remaining platform gaps. Update the [CLI](docs/cli.md) or
[terminal guide](docs/tui.md) when commands, output or shortcuts change.

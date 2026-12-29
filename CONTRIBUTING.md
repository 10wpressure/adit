# Contributing to Adit

Start with the [architecture guide](docs/ARCHITECTURE.md) for the query
path, access policy and session lifecycle. For security issues, follow
[private reporting instructions](SECURITY.md).

For [CLI changes](AGENTS.md#cli-changes), check the agent skill and examples
against the updated behavior.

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

On macOS, run `cargo test --locked --features gui --bin adit-gui` when
changing the GUI, shared APIs or dependencies. The tests run without
opening a window or loading profiles. For manual testing, run
`cargo run --features gui --bin adit-gui` with a local profile.

Linux CI runs on PRs and on `master`. The [macOS desktop check](.github/workflows/desktop.yml)
runs automatically only on PRs touching `src/bin/adit-gui/`, `build.rs`,
`.cargo/` or the workflow itself. Wait for it when triggered. Changes to
`Cargo.toml` and `Cargo.lock` alone skip it, including version bumps.
For shared API or dependency changes without a local Mac, run **Actions →
desktop → Run workflow** on the PR branch.

`mise run hooks` installs a pre-commit hook for the fast checks.
`mise run install-on-commit` installs an optional post-commit hook that
reinstalls Adit in the background. Check `.git/adit-install.log` for failures.
These commands replace hooks at the corresponding paths.

## Fuzz tests

Run the two offline fuzz tests with the existing development feature.
Each target mutates 10,000 synthetic inputs and reports its elapsed time.
The SQL target also builds a valid batch per seed and checks splitting,
cursor placement and selections against the original statement ranges.

```sh
cargo test --locked --features dev --lib fuzz_ -- --ignored --nocapture
```

Replay the seed from a failure on the same revision. For example, replay
seed 42 for the SQL splitter.

```sh
ADIT_FUZZ_SEED=42 cargo test --locked --features dev --lib fuzz_sql_statement_boundaries -- --ignored --nocapture
```

When a case fails, reduce the reported input and add it as an ordinary
regression test.

## Release process

Use a patch release for fixes and a minor release for new features during
0.x development. Call out breaking changes in the release notes. Update
`Cargo.toml` and `Cargo.lock` together through a pull request.

From a clean, current `master` with green CI, run the packaging checks
below and confirm the version matches the release. Create a signed tag
only when ready to release. The commands for 0.1.0 are shown below.

```sh
git tag -s v0.1.0 -m "Adit v0.1.0"
git verify-tag v0.1.0
git push origin refs/tags/v0.1.0
```

Pushing the signed tag starts the [release workflow](.github/workflows/release.yml).
It checks the version, builds and verifies CLI archives for Apple Silicon
macOS and x86-64 Linux, then drafts a GitHub Release with `SHA256SUMS`.
Check the downloaded archives and edit the draft notes before publication.

## Publishing to crates.io

Run [Publish Adit](https://github.com/10wpressure/adit/actions/workflows/publish.yml)
from `master`. Enter the signed tag, for example `v0.1.0`. Leave the publish
box unchecked to verify the package and test authentication without
uploading anything. For a draft, verification compares the two archives
and `SHA256SUMS` with the signed tag’s successful build. A dry run on a
public version skips the draft check so expired artifacts do not block it.

For a new version, review the draft and the files listed by
`cargo package --list --locked` on the tagged commit. Run the workflow
with the publish box checked to publish `adit-db` and then make the GitHub
draft public. The CLI and library are both named `adit`.

If the upload succeeds and the final step fails, confirm the version on
crates.io. Check the signed tag and restore any missing or changed assets
from that build. Run verification with publishing unchecked, then publish
the matching draft on GitHub without repeating the registry upload.

[Trusted Publishing](https://crates.io/docs/trusted-publishing) links
`adit-db` to `10wpressure/adit`, workflow `publish.yml`, and the
`crates-io` environment. Restrict this environment to the `master` branch.
The registry job obtains a temporary token with GitHub OIDC. Keep registry
credentials out of repository secrets and source files.

## Dependency licenses

Run the same check as CI after a dependency change.

```sh
cargo install cargo-deny --version 0.22.3 --locked
cargo deny --locked --all-features check licenses
```

[deny.toml](deny.toml) covers the active graph across targets, including the
macOS GUI, build tools and development features. An SPDX `OR` needs one
permitted option. An `AND` needs all its terms. Review changes to the list,
scope exceptions to an exact crate version and inspect bundled assets
separately. Adit remains licensed under MIT or Apache-2.0.

### Binary notices

From a clean checkout, use the same host, target and features as the release.
Fetch dependencies once with `cargo fetch --locked`. The remaining steps
run offline. Use fresh directories under `target/` for each release.

```sh
cargo vendor --frozen --versioned-dirs target/vendor >/dev/null
cargo run --frozen --example notices -- x86_64-unknown-linux-gnu adit target/vendor target/cli-notices
cargo run --frozen --example notices -- aarch64-apple-darwin adit-gui target/vendor target/gui-notices
```

The generator collects license files from the target's normal and build
dependencies. It assumes default CLI features or `gui` for the desktop app.
It includes nested notices, Lucide and Feather terms and the source of
MPL-2.0 dependencies, ring and SeaHash in `sources/`. Ship this directory
intact with `THIRD-PARTY-NOTICES.txt` and both Adit licenses. Inspect upstream
terms and assets on upgrades, including any code with notices in its headers.
Review [missing package texts](dev/notice-fallbacks.txt) against the upstream
revision recorded in the crate. For a patched dependency, review its license
and include the actual modified sources before distributing the binary.

### Checking a binary archive

Build each executable separately with `--locked --release --target TARGET`.
Add `--features gui --bin adit-gui` for the standalone macOS client.
With a fresh `target/vendor` as above, run these commands from the repo root.

```sh
target=aarch64-apple-darwin
for bin in adit adit-gui; do
  exe="target/$target/release/$bin"
  archive="target/$bin-$target.tar.gz"
  dev/package.sh pack "$target" "$exe" "$archive"
  dev/package.sh check "$target" "$exe" "$archive"
done
```

For Linux, select the matching target and run the CLI steps only. The script
unpacks the local archive and compares the executable, both licenses, notices
and corresponding sources with the release inputs. Use only trusted local
artifacts. Check the target matches the build. No upload is performed.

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

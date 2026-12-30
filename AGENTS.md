# Working on Adit

Follow the [local checks](CONTRIBUTING.md#local-checks) for the code you change.

## Branches and pull requests

Start each change on a short-lived branch from up-to-date `master`, such
as `fix/query-deadline`. Keep private tracker IDs out of branch names,
commits and pull requests. Sign commits with GPG and use Conventional Commits.

Push the branch and open a pull request against `master`. Wait for the Linux
checks `check`, `licenses`, `msrv` and `databases` on the latest revision.
Use a merge commit to retain the original signatures. Verify the merge on
`master`, then remove the merged branch. Keep releases separate from merges.

Run desktop tests locally on macOS for GUI, shared API or dependency
changes and before tagging a release. Signed tags trigger CLI archive
builds for macOS and Linux. These builds do not compile `adit-gui`.

## Database libraries

Prefer established libraries with active releases and multiple maintainers
for database drivers, protocols and SQL parsing. Keep Adit-specific policy
in small adapters. Check dialect coverage, memory limits and cancellation
against the existing fixtures before replacing working code.

## CLI changes

When changing commands, flags, access rules, output, exit codes or batch
behavior, review the [agent skill](skills/adit/SKILL.md), [CLI reference](docs/cli.md),
README examples and built-in help. Update affected instructions in the same
change. Keep the skill focused on how to use Adit safely and interpret results.
Put detailed CLI contracts in the reference and link to them from the skill.

Run affected examples against the [SQLite quickstart](docs/getting-started.md#try-the-cli)
or the [local database fixtures](dev/README.md). Check the output and exit
status. Use synthetic data and keep personal profiles, hosts and credentials
out of the repository.

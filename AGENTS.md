# Working on Adit

Follow the [local checks](CONTRIBUTING.md#local-checks) for the code you change.

## CLI changes

When changing commands, flags, access rules, output, exit codes or batch
behavior, review the [agent skill](skills/adit/SKILL.md), [CLI reference](docs/cli.md),
README examples and built-in help. Update affected instructions in the same
change. Keep the skill focused on how to use Adit safely and interpret results.
Put detailed CLI contracts in the reference and link to them from the skill.

Run affected examples against the [SQLite quickstart](README.md#try-the-cli)
or the [local database fixtures](dev/README.md). Check the output and exit
status. Use synthetic data and keep personal profiles, hosts and credentials
out of the repository.

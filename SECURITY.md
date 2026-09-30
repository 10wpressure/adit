# Security

adit's main claim is that a read-only connection cannot write. If you find
that it can, that is the bug this file exists for.

## Reporting

Ask the maintainer for a private security contact. Please
do not open a public issue first.

I will acknowledge within a week. This is a personal project with one
maintainer, so I cannot promise more than that — if you need a faster
guarantee, please say so and I will tell you honestly whether I can meet
it.

## What counts

- **A write that reaches the server through a read-only connection.**
  Include the engine and version, the statement, and what the server did.
  `adit --readonly-check` is the shape a reproduction can take.
- **A credential appearing anywhere it should not**: a log line, an error
  message, the status bar, a panic, a written file, an exported CSV.
  adit resolves secrets at connect time and never stores them; a path
  where one survives into text is a bug regardless of how narrow.
- **A config or a server response that can execute something.**
  `password_command` runs a command *by design* — that is not a
  vulnerability. A server-controlled value reaching a shell is.
- **Escape sequences from a server reaching the terminal.** Cell values,
  catalog names and error messages are escaped before drawing, because a
  table name is attacker-controlled input in the cases that matter.

## What does not

- **Read-write mode doing what it is told.** Choosing read-write and then
  writing is the feature.
- **A server that permits a write despite being asked not to.** adit
  verifies the server agreed before handing over a connection, so this
  should fail to open rather than allow the write — report it if the
  connection opens anyway, and that is the first bullet above.
- **Anything requiring an attacker who can already edit your config**, who
  by then can run commands as you.

## What adit does with your credentials

Resolved at connect time, from a command or an environment variable, and
held in memory for the life of the connection. Never written to disk,
never logged, and constructed so that connection errors carry the URL with
the credentials removed rather than relying on remembering to strip them.

A config file readable by others prints a warning on every run.

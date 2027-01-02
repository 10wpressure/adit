# Security

## Reporting a vulnerability

Open [Adit’s Security tab](https://github.com/10wpressure/adit/security)
and select **Report a vulnerability** to send a private report.
If the button is unavailable, open an issue asking only for a private
security contact. Keep all details out of issues and pull requests.

Please keep the report private while we investigate. I will acknowledge
it within a week.

Include the Adit version or commit, operating system, database engine
and version, and a minimal reproduction using synthetic data. Remove
credentials, hostnames and private schema names. Report unexpected
writes in read-only mode, credential exposure, unintended command
execution and terminal escape sequences from database content.

## Database access

Adit asks each SQL engine to enforce read-only access and checks the
[engine-specific guard](docs/ARCHITECTURE.md#read-only-enforcement)
when connecting. SQL can still expose data, consume resources and have
engine-specific side effects. Give agents a dedicated account with the
minimum privileges they need. Restrict network and file access separately.

Use a read-only group to lock access across CLI and TUI sessions.
A profile's own `read_only` setting can be changed interactively.
Use `adit --read-only` to lock a TUI run. Only run write-refusal
diagnostics against the [disposable fixtures](dev/README.md).

## Redis access

Use a dedicated [ACL user](https://redis.io/docs/latest/operate/oss_and_stack/management/security/acl/)
with a password, restricted key patterns and only the commands you need.
Start with `SELECT`, `TYPE` and `PTTL`. For strings grant `STRLEN` and
`GETRANGE`. Hash metadata needs `HLEN`, `HSCAN` and `HSTRLEN`. Other
collection counts use `LLEN`, `SCARD`, `ZCARD` or `XLEN`. A credential
with `HSCAN` can read matching hash values outside Adit.

Grant `SCAN` and enable `redis_allow_scan` only for users who may see
all key names. Key ACL patterns do not hide names from SCAN.
`MATCH` filters results and [SELECT](https://redis.io/docs/latest/commands/select/)
routes the connection. Neither restricts access. Use separate instances
for isolation. Use loopback or a trusted tunnel because Adit sends AUTH
and data over plain TCP. See [Redis inspection](docs/cli.md#redis-inspection).

## Agent credentials

Configure [gopass](https://www.gopass.pw/) or [pass](https://www.passwordstore.org/)
yourself using the [profile example](docs/getting-started.md#connect-to-a-database).
Adit runs `password_command` via `sh -c` when connecting. Use a trusted
executable and PATH. Never put a password in the command itself, a URL,
the agent's environment or a prompt.

An agent running as your user may be able to invoke the helper directly,
change the config or use your unlocked GPG agent. For isolation, run Adit
under a separate account behind a service that only accepts approved
profiles and operations. Keep its config, environment, password store
and GPG socket out of the agent's reach.

## Local state

- Keep `config.toml` private (`chmod 600`). Anyone who can change a
  credential command can run shell commands as your user. Review config
  files before installing them.
- Adit resolves credentials when connecting. It retains copies of resolved
  secrets in process memory for error redaction, including after disconnect.
  Redaction has [limits](docs/ARCHITECTURE.md#credentials-and-errors).
  Keep secrets out of helper stderr, SQL text and bug reports.
- Query history and terminal buffers live in memory. Batch JSON includes
  SQL text. Saved queries, exports and clipboard contents may contain
  sensitive data.
- Desktop draft saving is off by default. **Remember drafts…** stores
  worksheet SQL, tab numbers, profile names and target fingerprints in
  `$XDG_STATE_HOME/adit/gui-drafts/<config-id>/worksheets.json`. The default
  state root is `~/.local/state`. The directory is private
  (0700) and the file is plain text (0600). Anyone running as your user can
  read SQL literals. Keep secrets out of SQL. The absolute configuration path scopes opt-in and
  erasure. Restoration also checks the resolved file path or server endpoint,
  user and database. Replacing a database behind the same address or file
  path is indistinguishable. Use distinct config paths for such environments.
  The legacy unscoped file in `gui-drafts/` must be recovered or removed manually.
- **Turn off and erase drafts…** removes the saved file and any pending
  write. If the file is damaged, quit all desktop instances and move the
  directory aside for recovery or delete it to start over. Copies in
  external backups are outside Adit's control.
- The catalog cache stores database, schema and table names under
  `$XDG_CACHE_HOME/adit/catalog` or the platform cache directory
  (`~/Library/Caches/adit/catalog` on macOS). Close Adit and remove the
  catalog directory to clear it. Favorites and hidden names are kept
  separately in `$XDG_STATE_HOME/adit/tree.toml`, normally
  `~/.local/state/adit/tree.toml`.

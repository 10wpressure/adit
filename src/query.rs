//! `adit query`: one statement, no terminal.
//!
//! ## Why this exists at all
//!
//! adit's one real differentiator is worth most when a *machine* is
//! writing the SQL. Read-only here is not a flag the client respects: the
//! server is asked to refuse writes and then asked whether it agreed, and
//! the connection fails to open if it did not. For an agent that means
//! something a prompt cannot — it may compose any statement it likes and
//! the database will not change.
//!
//! ## What it is not
//!
//! One subcommand. Not a shell, not a REPL, not a daemon. No retry: a
//! failed statement is the caller's to decide about. No credential on the
//! command line, where it would land in the shell history and the process
//! table — the config's three spellings already cover that and this
//! inherits them unchanged.
//!
//! ## stdout is data
//!
//! Everything else goes to stderr, so a caller can pipe stdout into a
//! parser with nothing else in it. Cell values are **strings**, in JSON as
//! everywhere else: adit's whole point is that a `Decimal(38, 18)` or a
//! `UInt64` survives exactly, and JSON numbers are doubles.

use std::io::{BufWriter, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

mod export;

use adit::batch;
use adit::config::{Backend, Config};
use adit::conn::{Registry, conn_key};
use adit::db::{Db, QUERY_TIMEOUT, QueryResult, error::whole, new_query_id};
use tokio_util::sync::CancellationToken;

/// 0 is success. The rest are split so a caller can tell a bad query from
/// a bad tunnel without parsing a message.
pub const OK: i32 = 0;
pub const QUERY_FAILED: i32 = 1;
pub const CANNOT_CONNECT: i32 = 2;
pub const USAGE: i32 = 3;

// PostgreSQL's statement_timeout is a signed 32-bit number of milliseconds.
const MAX_TIMEOUT_SECS: u64 = i32::MAX as u64 / 1000;
static ACTIVE_QUERY: OnceLock<CancellationToken> = OnceLock::new();
static INTERRUPT_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
pub fn interrupt(signal: i32) -> bool {
    let Some(cancel) = ACTIVE_QUERY.get() else {
        return false;
    };
    INTERRUPT_SIGNAL.store(signal, Ordering::Release);
    cancel.cancel();
    true
}

pub const HELP: &str = "\
adit query — run one statement and print the result

    adit query --demo [-f json|csv] SQL
    adit query [-p PROFILE] [-g GROUP]... [--database D] [--timeout SECONDS] [-f json|csv] [--allow-writes] SQL
    adit query [-p PROFILE] [-f json|csv] --file PATH
    adit query ... --file -            read the statement from stdin

--demo queries the built-in read-only SQLite database without loading config.
It cannot be combined with -p, -g, --database or --allow-writes.
Profile queries are read-only unless --allow-writes is given.
-g limits the run to profiles in that group; -p outside it is refused.
--database selects a database on the profile's PostgreSQL, MySQL/MariaDB,
or ClickHouse server for this invocation, including --batch.
--timeout SECONDS sets the deadline per statement, including in --batch.
The default is 30 seconds. Supply a whole number from 1 to 2147483.
Single queries and batches reject empty or comment-only input before connecting.
--require-complete fails with adit:incomplete (exit 1) instead of returning
partial rows. Only for one read-only JSON statement, including --demo or --file.
--batch runs several statements in order, resolving the password once.
It produces one JSON entry per statement. SQL errors allow the next
statement to run. A client timeout or lost connection skips the rest.
PostgreSQL, MySQL/MariaDB and SQLite share one connection for explicit
writable transactions. ClickHouse sends separate HTTP requests without
a shared transaction. Without --batch, only one statement is allowed.

Exit codes: 0 ok · 1 the query failed · 2 could not connect, or the config
would not load · 3 usage · 128 + the signal when interrupted (130 for ^C)

A failure prints its code and message on stderr, and with -f json also
{\"error\": {\"code\", \"message\", \"detail\", \"hint\"}} on stdout: the
server's SQLSTATE or number, or one of adit's own — adit:usage (exit 3),
adit:config (exit 2), adit:not-found (exit 1, describe of a missing table),
adit:not-run (exit 1, a batch statement skipped after an uncertain outcome),
adit:gpg-blocked (exit 2: GPG reported an access denial). Only a command line adit
cannot parse is stderr alone: until it is read there is no -f to honour.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Export(std::path::PathBuf),
    Single,
    Complete,
    Batch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Csv,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub demo: bool,
    pub profile: Option<String>,
    pub database: Option<String>,
    pub timeout: Duration,
    pub format: Format,
    pub sql: Source,
    /// Deliberately long. A machine-facing interface that can write by
    /// accident is one that will, and `-w` next to `-p` on a line somebody
    /// copied from a wiki is exactly how.
    pub allow_writes: bool,
    /// `-g`: only profiles in these groups may be used. For a script or an
    /// agent this is the whole boundary in one flag — run against dev, it
    /// cannot reach prod however its `-p` is spelled.
    pub groups: Vec<String>,
    /// A single preview, a complete result or an ordered batch.
    pub mode: Mode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Literal(String),
    File(std::path::PathBuf),
    /// `--file -`, which is explicit: reading stdin when nobody asked
    /// would hang on a terminal.
    Stdin,
}

/// Parse `adit query ...`. `None` when this is not that command.
///
/// `args` includes the program name, as `std::env::args` gives it.
pub fn parse(args: &[String]) -> Option<Result<Args, String>> {
    let export = match args.get(1)?.as_str() {
        "query" => false,
        "export" => true,
        _ => return None,
    };
    Some(parse_rest(&args[2..], export))
}

pub(crate) fn unknown_option(option: &str, help: &str) -> String {
    if matches!(option.split('=').next(), Some("--password" | "--pass")) {
        return "adit never takes a password on the command line — it would be in your \
                shell history and the process table. Use password_command or \
                password_env in the profile."
            .into();
    }
    format!("unknown option {option:?}\n\n{help}")
}

fn parse_rest(rest: &[String], export: bool) -> Result<Args, String> {
    let help = if export { export::HELP } else { HELP };
    let mut output = None;
    let mut demo = false;
    let mut require_complete = false;
    let mut profile = None;
    let mut database = None;
    let mut timeout = QUERY_TIMEOUT;
    let mut format = Format::Json;
    let mut file = None;
    let mut literal: Option<String> = None;
    let mut allow_writes = false;
    let mut groups = Vec::new();
    let mut batch = false;

    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--output" if export => {
                output = Some(export::destination(output.as_deref(), it.next())?);
            }
            "--allow-writes" | "--batch" | "--require-complete" | "--database" | "-f"
            | "--format"
                if export =>
            {
                return Err(export::HELP.to_string());
            }
            "--demo" => demo = true,
            "--require-complete" => require_complete = true,
            "-p" | "--profile" => {
                profile = Some(it.next().ok_or("--profile needs a name")?.clone());
            }
            "-g" | "--group" => {
                groups.push(it.next().ok_or("--group needs a name")?.clone());
            }
            "--database" => {
                let name = it.next().filter(|name| !name.is_empty());
                database = Some(name.ok_or("--database needs a name")?.clone());
            }
            "--timeout" => timeout = parse_timeout(it.next().map(String::as_str))?,
            "-f" | "--format" => {
                let f = it.next().ok_or("--format needs json or csv")?;
                format = match f.as_str() {
                    "json" => Format::Json,
                    "csv" => Format::Csv,
                    other => return Err(format!("unknown format {other:?}; json or csv")),
                };
            }
            "--file" => {
                if file.is_some() {
                    return Err("give --file only once".into());
                }
                let p = it.next().ok_or("--file needs a path, or - for stdin")?;
                file = Some(if p == "-" {
                    Source::Stdin
                } else {
                    Source::File(p.into())
                });
            }
            "--allow-writes" => allow_writes = true,
            "--batch" => batch = true,
            "-h" | "--help" => return Err(help.to_string()),
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(unknown_option(other, help));
            }
            other => {
                if literal.is_some() {
                    return Err("give one statement, not several".into());
                }
                literal = Some(other.to_string());
            }
        }
    }

    if demo && (profile.is_some() || !groups.is_empty() || database.is_some() || allow_writes) {
        return Err(
            "--demo cannot be combined with --profile, --group, --database or --allow-writes"
                .into(),
        );
    }

    if require_complete && (batch || format != Format::Json || allow_writes) {
        return Err("--require-complete needs one read-only JSON query".into());
    }
    let sql = Source::from_input(literal, file, help)?;
    Ok(Args {
        demo,
        profile,
        database,
        timeout,
        format,
        sql,
        allow_writes,
        groups,
        mode: if export {
            Mode::Export(output.ok_or("export requires --output PATH")?)
        } else if batch {
            Mode::Batch
        } else if require_complete {
            Mode::Complete
        } else {
            Mode::Single
        },
    })
}

pub(crate) fn parse_timeout(value: Option<&str>) -> Result<Duration, String> {
    value
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .filter(|seconds| (1..=MAX_TIMEOUT_SECS).contains(seconds))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            format!("--timeout requires a whole number of seconds from 1 to {MAX_TIMEOUT_SECS}")
        })
}

impl Source {
    fn from_input(literal: Option<String>, file: Option<Self>, help: &str) -> Result<Self, String> {
        match (literal, file) {
            (Some(_), Some(_)) => Err("give the statement, or --file, not both".into()),
            (Some(s), None) => Ok(Self::Literal(s)),
            (None, Some(source)) => Ok(source),
            (None, None) => Err(format!("no statement given\n\n{help}")),
        }
    }

    pub fn read(&self) -> Result<String, String> {
        match self {
            Source::Literal(s) => Ok(s.clone()),
            Source::File(p) => {
                std::fs::read_to_string(p).map_err(|e| format!("reading {}: {e}", p.display()))
            }
            Source::Stdin => {
                use std::io::Read;
                let mut s = String::new();
                std::io::stdin()
                    .read_to_string(&mut s)
                    .map_err(|e| format!("reading stdin: {e}"))?;
                Ok(s)
            }
        }
    }
}

/// The one place a result becomes text, shared with `--dump` so two
/// headless paths cannot disagree about what a row looks like.
pub fn render(r: &QueryResult, format: Format) -> String {
    match format {
        Format::Csv => adit::output::encode_csv(r),
        Format::Json => serde_json::to_string_pretty(&result_json(r))
            .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}")),
    }
}

/// One result as JSON — the whole output of a single statement, and one
/// entry of a batch, so the two have the same shape.
pub fn result_json(r: &QueryResult) -> serde_json::Value {
    let columns: Vec<serde_json::Value> = r
        .columns
        .iter()
        .map(|(name, kind)| serde_json::json!({"name": name, "type": kind}))
        .collect();
    let unreadable_cells: Vec<_> = r
        .unreadable
        .iter()
        .filter(|&&(row, _)| row < r.rows.len())
        .collect();
    serde_json::json!({
        "columns": columns,
        // strings, always: a Decimal(38, 18) does not survive a JSON
        // number, and an agent reasoning over a rounded figure is the
        // failure this whole project exists to avoid. Except SQL NULL,
        // which is JSON null — the grid's `NULL` is also what the text
        // `NULL` reads, and a program must be able to tell them apart —
        // and a value adit could not read, which a caveat names.
        "rows": json_rows(r),
        "row_count": r.rows.len(),
        "truncated": r.truncated,
        "truncated_cells": r.truncated_cells,
        "unreadable_cells": unreadable_cells,
        "cancelled": r.cancelled,
        "cancel_error": r.cancel_error,
        // present even when empty, so a caller can check one field rather
        // than knowing which flags imply which warning
        "caveats": adit::output::caveats(r),
    })
}

/// Keep an entry for every statement, including those the session skipped.
async fn run_batch(
    db: &Db,
    statements: &[String],
    timeout: Duration,
    cancel: &CancellationToken,
    stdout: &mut impl Write,
    note: &mut impl FnMut(&str),
) -> Outcome {
    let mut session = match open_session(db, timeout).await {
        Ok(s) => s,
        Err(e) => return Outcome::server(CANNOT_CONNECT, &e, Format::Json),
    };
    let mut output = stdout.write_all(b"{\"statements\":[");
    let mut failed = 0;
    for (i, sql) in statements.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let mut entry = match session
            .query_cancellable(sql, &new_query_id(), cancel)
            .await
        {
            Ok(r) => result_json(&r),
            Err(e) => {
                let err = adit::db::ServerError::from_error(&e);
                failed += 1;
                note(&format!("statement {}: {err}", i + 1));
                err.to_json()
            }
        };
        entry["sql"] = serde_json::Value::String(sql.clone());
        // Keep running the batch if its output consumer goes away.
        output = output.and_then(|()| {
            stdout.write_all(if i == 0 { b"\n" } else { b",\n" })?;
            serde_json::to_writer(&mut *stdout, &entry)?;
            Ok(())
        });
    }
    drop(session);
    let output = output
        .and_then(|()| writeln!(stdout, "\n],\"failed\":{failed}}}"))
        .and_then(|()| stdout.flush());
    let code = match output {
        Err(e) => {
            note(&format!("writing batch JSON: {e}"));
            QUERY_FAILED
        }
        Ok(()) if failed > 0 => QUERY_FAILED,
        Ok(()) => OK,
    };
    Outcome {
        failure: None,
        code,
        data: String::new(),
        notes: Vec::new(),
    }
}

async fn open_session(db: &Db, timeout: Duration) -> anyhow::Result<adit::db::Session<'_>> {
    db.session().await?.with_statement_timeout(timeout).await
}

async fn run_single(
    db: &Db,
    sql: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> anyhow::Result<QueryResult> {
    let id = new_query_id();
    if timeout == QUERY_TIMEOUT && !matches!(db, Db::ClickHouse(_)) {
        db.query_cancellable(sql, &id, cancel, timeout).await
    } else {
        open_session(db, timeout)
            .await?
            .query_cancellable(sql, &id, cancel)
            .await
    }
}

/// Rows for JSON: every value an exact string, SQL NULL a JSON null.
pub(crate) fn json_rows(r: &QueryResult) -> Vec<Vec<serde_json::Value>> {
    let unreadable: std::collections::HashSet<(usize, usize)> =
        r.unreadable.iter().copied().collect();
    r.rows
        .iter()
        .enumerate()
        .map(|(ri, row)| {
            row.iter()
                .enumerate()
                .map(|(ci, cell)| {
                    if r.is_null(ri, ci) || unreadable.contains(&(ri, ci)) {
                        serde_json::Value::Null
                    } else {
                        serde_json::Value::String(cell.clone())
                    }
                })
                .collect()
        })
        .collect()
}

/// What a run produced. The split is structural rather than a convention
/// the body has to remember: `data` is the only thing that reaches stdout,
/// so a caller can pipe it into a parser with nothing else in it.
pub struct Outcome {
    pub code: i32,
    pub data: String,
    /// diagnostics, caveats and failures — stderr
    pub notes: Vec<String>,
    /// adit's own code for a failure no server reported — `adit:usage`,
    /// `adit:config`, `adit:not-found` — written as the JSON error object
    /// by `finish`, so stdout says what went wrong under `-f json` too
    pub failure: Option<&'static str>,
}

/// Usage and scope: a flag, a `-p` outside `-g`, two statements without
/// `--batch`. Exit 3.
pub const USAGE_FAILURE: &str = "adit:usage";
/// A config that would not load, or that adit refuses. Exit 2.
pub const CONFIG_FAILURE: &str = "adit:config";
/// `describe` of a table that is not there. Exit 1.
pub const NOT_FOUND: &str = "adit:not-found";

impl Outcome {
    pub(crate) fn print(&self, format: Format) -> i32 {
        for note in &self.notes {
            let _ = writeln!(std::io::stderr(), "adit: {note}");
        }
        if !self.data.is_empty() {
            let mut out = std::io::stdout().lock();
            let written = match format {
                Format::Json => writeln!(out, "{}", self.data),
                Format::Csv => out.write_all(self.data.as_bytes()),
            };
            if let Err(e) = written.and_then(|()| out.flush()) {
                let _ = writeln!(std::io::stderr(), "adit: writing output: {e}");
                return QUERY_FAILED;
            }
        }
        self.code
    }

    pub(crate) fn failed(code: i32, failure: &'static str, note: String) -> Self {
        Self {
            code,
            data: String::new(),
            notes: vec![note],
            failure: Some(failure),
        }
    }

    /// With `-f json`, a failure of adit's own is data as well as a note:
    /// the same error object a server's failure writes, so a caller that
    /// parses stdout is never handed nothing. It used to be stderr only,
    /// and an unknown group, a refused config or `--batch -f csv` left
    /// stdout empty.
    pub(crate) fn finish(mut self, format: Format) -> Self {
        if format == Format::Json
            && self.data.is_empty()
            && let Some(code) = self.failure
        {
            let err = adit::db::ServerError {
                code: Some(code.to_owned()),
                message: self.notes.last().cloned().unwrap_or_default(),
                ..Default::default()
            };
            self.data = err.to_json().to_string();
        }
        self
    }

    /// A failure that came from the database or the connection to it.
    /// With `-f json` it is also data — one error object on stdout — so a
    /// caller parsing stdout learns what went wrong, not only that
    /// something did. The exit code is unchanged either way.
    pub(crate) fn server(code: i32, e: &anyhow::Error, format: Format) -> Self {
        let err = adit::db::ServerError::from_error(e);
        Self {
            code,
            data: match format {
                Format::Json => err.to_json().to_string(),
                Format::Csv => String::new(),
            },
            notes: vec![err.to_string()],
            failure: None,
        }
    }
}

/// Print the result and return the CLI exit code.
pub async fn run(args: Args) -> i32 {
    // No fallback here: an agent pointed at a machine with no config must
    // not quietly end up connected to whatever happens to be on loopback.
    let format = args.format;
    let out = run_with(
        || Config::load(&Config::path()),
        args,
        &mut BufWriter::new(std::io::stdout()),
        &mut |note| eprintln!("adit: {note}"),
        Some(&ACTIVE_QUERY),
    )
    .await;
    let code = out.print(format);
    let signal = INTERRUPT_SIGNAL.load(Ordering::Acquire);
    if signal == 0 { code } else { 128 + signal }
}

async fn run_with(
    load: impl FnOnce() -> anyhow::Result<Config>,
    args: Args,
    stdout: &mut impl Write,
    note: &mut impl FnMut(&str),
    interrupt: Option<&OnceLock<CancellationToken>>,
) -> Outcome {
    let format = args.format;
    match (!args.demo).then(load).transpose() {
        Ok(cfg) => outcome(cfg, args, stdout, note, interrupt).await,
        Err(e) => Outcome::failed(CANNOT_CONNECT, CONFIG_FAILURE, whole(&e)),
    }
    .finish(format)
}

/// Let `--query-check` capture the same output against a supplied fixture config.
pub async fn execute(cfg: Config, args: Args) -> Outcome {
    let mut data = Vec::new();
    let mut notes = Vec::new();
    let mut capture_note = |note: &str| notes.push(note.to_owned());
    let mut out = run_with(|| Ok(cfg), args, &mut data, &mut capture_note, None).await;
    if !data.is_empty() {
        data.pop(); // The CLI's trailing newline is outside Outcome::data.
        out.data = String::from_utf8_lossy(&data).into_owned();
    }
    notes.append(&mut out.notes);
    Outcome { notes, ..out }
}

/// Why `--allow-writes` left `name` read-only, if it did.
///
/// Said, not just enforced: a caller who asked to write and was quietly
/// read-only would read the server's refusal as a fault. A read-only group
/// cannot be widened; nor can a profile, or the config's default, that
/// keeps it read-only — `--allow-writes` only lifts the CLI's own floor.
fn still_read_only(reg: &Registry, name: &str, profile_says: Option<bool>) -> Option<String> {
    if let Some(g) = reg.read_only_group(name) {
        return Some(format!(
            "{name} is in read-only group {g}; --allow-writes cannot widen it"
        ));
    }
    if !reg.access_for(name).is_read_only() {
        return None;
    }
    let why = if profile_says == Some(true) {
        "its profile sets read_only = true"
    } else {
        "default_access is read-only and its profile does not set read_only = false"
    };
    Some(format!(
        "{name} stays read-only: {why}; --allow-writes does not widen it"
    ))
}

fn select_profile(cfg: Config, args: &Args) -> anyhow::Result<(Config, String, Backend)> {
    let profile = args.profile.as_deref();
    let (cfg, scope_note) = cfg.scoped(&args.groups, profile)?;
    // A scoped run must not fall back to the only remaining profile.
    if profile.is_none()
        && let Some(note) = scope_note
    {
        anyhow::bail!("{note}; give -p");
    }
    let (name, selected) = cfg.select(profile)?;
    let name = name.to_owned();
    let backend = selected.backend;
    Ok((cfg, name, backend))
}

fn validate_sql(args: &Args, backend: Backend, sql: &str) -> Result<Vec<String>, Outcome> {
    if matches!(args.mode, Mode::Export(_)) && backend != Backend::Sqlite {
        return Err(Outcome::failed(
            USAGE,
            USAGE_FAILURE,
            "export currently supports only SQLite".into(),
        ));
    }
    if args.database.is_some() && backend == Backend::Sqlite {
        return Err(Outcome::failed(
            USAGE,
            USAGE_FAILURE,
            "--database requires a server profile; SQLite uses the profile's file".into(),
        ));
    }
    // before the count, which would only send a stored program to
    // `--batch` to be refused there
    if let Some(why) = batch::unsplittable(sql, backend) {
        return Err(Outcome::failed(USAGE, USAGE_FAILURE, why));
    }
    let statements = batch::split(sql, backend);
    if statements.is_empty() {
        return Err(Outcome::failed(
            USAGE,
            USAGE_FAILURE,
            "the input contains no SQL statements".into(),
        ));
    }
    if matches!(args.mode, Mode::Export(_)) && statements.len() > 1 {
        return Err(Outcome::failed(
            USAGE,
            USAGE_FAILURE,
            "export requires a single statement".into(),
        ));
    }
    if args.mode != Mode::Batch && statements.len() > 1 {
        return Err(Outcome::failed(
            USAGE,
            USAGE_FAILURE,
            format!(
                "{} statements — add --batch to run them in order, or give one",
                statements.len()
            ),
        ));
    }
    if args.mode == Mode::Batch && args.format == Format::Csv {
        return Err(Outcome::failed(
            USAGE,
            USAGE_FAILURE,
            "--batch is JSON only: CSV has no room for several results".into(),
        ));
    }

    Ok(statements)
}

async fn outcome(
    cfg: Option<Config>,
    args: Args,
    stdout: &mut impl Write,
    note: &mut impl FnMut(&str),
    interrupt: Option<&OnceLock<CancellationToken>>,
) -> Outcome {
    // on a blocking thread: stdin may stay open for as long as whoever
    // holds the pipe likes, and a read on this task would hold the runtime
    // with it — the signal that should end adit included
    let source = args.sql.clone();
    let read = tokio::task::spawn_blocking(move || source.read())
        .await
        .unwrap_or_else(|e| Err(format!("reading the statement: {e}")));
    let sql = match read {
        Ok(s) => s,
        Err(e) => return Outcome::failed(USAGE, USAGE_FAILURE, e),
    };
    if sql.trim().is_empty() {
        return Outcome::failed(USAGE, USAGE_FAILURE, "the statement is empty".into());
    }

    let (profile, backend) = if let Some(cfg) = cfg {
        match select_profile(cfg, &args) {
            Ok((cfg, name, backend)) => (Some((cfg, name)), backend),
            Err(e) => return Outcome::failed(USAGE, USAGE_FAILURE, whole(&e)),
        }
    } else {
        (None, Backend::Sqlite)
    };
    let statements = match validate_sql(&args, backend, &sql) {
        Ok(statements) => statements,
        Err(out) => return out,
    };
    let mut notes = Vec::new();
    let opened = if let Some((cfg, name)) = profile {
        notes = cfg.warnings();
        let profile_says = cfg.profiles.get(&name).and_then(|p| p.read_only);
        let mut reg = Registry::new(cfg);
        if args.allow_writes {
            notes.extend(still_read_only(&reg, &name, profile_says));
        } else {
            reg = reg.read_only();
        }
        let key = conn_key(&name, args.database.as_deref());
        reg.acquire(&key).await
    } else {
        crate::demo::open()
            .await
            .map(|(_, db)| std::sync::Arc::new(db))
    };
    let cancel = interrupt
        .filter(|_| opened.is_ok())
        .map_or_else(CancellationToken::new, |active| {
            active.get_or_init(CancellationToken::new).clone()
        });
    let out = match opened {
        Err(e) => Outcome::server(CANNOT_CONNECT, &e, args.format),
        Ok(db) if let Mode::Export(path) = &args.mode => {
            let result = export::run(&db, &sql, path, args.timeout, &cancel).await;
            db.close().await;
            match result {
                Ok(count) => Outcome {
                    code: OK,
                    data: serde_json::json!({"row_count":count}).to_string(),
                    notes: vec![],
                    failure: None,
                },
                Err(e) => Outcome::server(QUERY_FAILED, &e, Format::Json),
            }
        }
        Ok(db) if args.mode == Mode::Batch => {
            notes.drain(..).for_each(|warning| note(&warning));
            let out = run_batch(&db, &statements, args.timeout, &cancel, stdout, note).await;
            db.close().await;
            out
        }
        Ok(db) => {
            let out = run_single(&db, &sql, args.timeout, &cancel).await;
            db.close().await;
            single_outcome(out, args.format, args.mode == Mode::Complete)
        }
    };
    // what the config will not do as written goes first, then the outcome
    notes.extend(out.notes);
    Outcome { notes, ..out }
}

fn single_outcome(
    result: anyhow::Result<QueryResult>,
    format: Format,
    require_complete: bool,
) -> Outcome {
    let rows = match result {
        Ok(rows) => rows,
        Err(e) => return Outcome::server(QUERY_FAILED, &e, format),
    };
    if require_complete {
        let mut reasons = adit::output::caveats(&rows);
        if rows.cancel_error.is_some() {
            reasons.push("cancellation could not be confirmed".into());
        }
        if reasons.is_empty() && (!rows.unreadable.is_empty() || !rows.not_text.is_empty()) {
            reasons.push("some cells could not be decoded".into());
        }
        if !reasons.is_empty() {
            return Outcome::failed(
                QUERY_FAILED,
                "adit:incomplete",
                format!("incomplete result: {}", reasons.join(", ")),
            );
        }
    }
    // CSV reports caveats on stderr. JSON has its own fields for them.
    let mut notes = Vec::new();
    if format == Format::Csv {
        notes = adit::output::caveats(&rows);
        if let Some(null) = adit::output::null_caveat(&rows) {
            notes.push(format!(
                "{null}; use -f json, where it is null, if the difference matters"
            ));
        }
    }
    Outcome {
        failure: None,
        code: OK,
        data: render(&rows, format),
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_results_omit_partial_rows() {
        for result in [
            QueryResult {
                truncated: true,
                ..Default::default()
            },
            QueryResult {
                cancelled: true,
                ..Default::default()
            },
            QueryResult {
                cancel_error: Some("unknown".into()),
                ..Default::default()
            },
            QueryResult {
                truncated_cells: vec![(0, 0)],
                ..Default::default()
            },
            QueryResult {
                unreadable: vec![(0, 0)],
                ..Default::default()
            },
            QueryResult {
                not_text: vec![(0, 0)],
                ..Default::default()
            },
        ] {
            let out = single_outcome(Ok(result), Format::Json, true).finish(Format::Json);
            assert_eq!(out.code, QUERY_FAILED);
            let json: serde_json::Value = serde_json::from_str(&out.data).unwrap();
            assert_eq!(json["error"]["code"], "adit:incomplete");
            assert!(json.get("rows").is_none());
        }
    }

    #[test]
    fn query_timeout_defaults_and_rejects_invalid_values() {
        assert_eq!(ok(&["SELECT 1"]).timeout, QUERY_TIMEOUT);
        assert_eq!(
            ok(&["--batch", "--timeout", "45", "SELECT 1; SELECT 2"]).timeout,
            Duration::from_secs(45)
        );
        for value in ["0", "-1", "1.5", "tomorrow", "2147484"] {
            assert!(
                parse_rest(
                    &["--timeout".into(), value.into(), "SELECT 1".into()],
                    false
                )
                .is_err()
            );
        }
        assert!(parse_rest(&["--timeout".into()], false).is_err());
    }

    #[tokio::test]
    async fn clickhouse_batch_stops_only_after_an_uncertain_failure() -> anyhow::Result<()> {
        use adit::db::{Access, ClickHouseDb, Creds, NotRun};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let db = Db::ClickHouse(Box::new(ClickHouseDb::connect(
            &format!("http://{}", listener.local_addr()?),
            Creds::default(),
            Access::ReadOnly,
        )?));
        for stop in ["SELECT slow", "SELECT disconnect", "SELECT gateway"] {
            let sql = ["SELECT missing", stop, "SELECT 3", "SELECT 4"].map(String::from);
            let mut output = Vec::new();
            let cancel = CancellationToken::new();
            let mut requests = Vec::new();
            let serve = async {
                let mut held = Vec::new();
                loop {
                    let (socket, _) = listener.accept().await?;
                    let mut conn = BufReader::new(socket);
                    let mut length = None;
                    loop {
                        let mut line = String::new();
                        anyhow::ensure!(conn.read_line(&mut line).await? > 0);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = Some(n.trim().parse()?);
                        }
                    }
                    let mut body = vec![0; length.unwrap()];
                    conn.read_exact(&mut body).await?;
                    requests.push(String::from_utf8(body)?);
                    let reply = match requests.last().unwrap().as_str() {
                        "SELECT missing" => "Code: 47. DB::Exception: Unknown identifier",
                        "SELECT slow" => {
                            held.push(conn);
                            continue;
                        }
                        "SELECT disconnect" => continue,
                        "SELECT gateway" => "Code: 502. Bad Gateway",
                        kill if kill.starts_with("KILL QUERY WHERE query_id = 'adit-") => {
                            "Code: 497. DB::Exception: KILL denied"
                        }
                        other => panic!("unexpected request: {other}"),
                    };
                    let response = format!(
                        "HTTP/1.1 500 Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    conn.write_all(response.as_bytes()).await?;
                }
            };
            let mut note = |_: &str| {};
            let outcome = tokio::select! {
                out = run_batch(&db, &sql, Duration::from_secs(1), &cancel, &mut output, &mut note) => out,
                result = serve => return result,
                () = tokio::time::sleep(Duration::from_secs(6)) => panic!("batch hung"),
            };
            assert_eq!(outcome.code, QUERY_FAILED);
            let doc: serde_json::Value = serde_json::from_slice(&output)?;
            assert_eq!(doc["failed"], 4);
            let entries = doc["statements"].as_array().unwrap();
            assert_eq!(entries.len(), sql.len());
            for (entry, statement) in entries.iter().zip(&sql) {
                assert_eq!(entry["sql"], *statement);
            }
            assert_eq!(entries[0]["error"]["code"], "47");
            assert_eq!(requests[..2], sql[..2]);
            assert_eq!(requests.len(), if stop == "SELECT slow" { 3 } else { 2 });
            if stop == "SELECT slow" {
                let why = entries[1]["error"]["message"].as_str().unwrap();
                assert!(entries[1]["error"]["code"].is_null(), "{why}");
                assert!(
                    why.contains("timed out") && why.contains("KILL denied"),
                    "{why}"
                );
            }
            for entry in &entries[2..] {
                assert_eq!(entry["error"]["code"], NotRun::CODE);
                assert!(entry.get("rows").is_none());
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the optional MariaDB fixture; mise run mariadb-check"]
    async fn mariadb_cli_reads_refuses_writes_and_keeps_blocks_together() {
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "maria".into(),
            adit::config::Profile {
                backend: adit::config::Backend::MySql,
                url: "mysql://adit:adit@127.0.0.1:13307/adit_dev?ssl-mode=DISABLED".into(),
                read_only: Some(false),
                ..adit::config::Profile::default()
            },
        );
        cfg.default_access = adit::config::DefaultAccess::ReadWrite;
        let run = |sql: &str, writes: bool| {
            execute(
                cfg.clone(),
                Args {
                    demo: false,
                    profile: Some("maria".into()),
                    database: None,
                    timeout: QUERY_TIMEOUT,
                    format: Format::Json,
                    sql: Source::Literal(sql.to_owned()),
                    allow_writes: writes,
                    mode: Mode::Batch,
                    groups: Vec::new(),
                },
            )
        };
        let setup = run(
            "DROP TABLE IF EXISTS adit_maria_probe; CREATE TABLE adit_maria_probe (a int)",
            true,
        )
        .await;
        assert_eq!(setup.code, OK, "{}", setup.data);
        let show = run("SHOW TABLES", false).await;
        assert_eq!(show.code, QUERY_FAILED, "{}", show.data);
        let data: serde_json::Value = serde_json::from_str(&show.data).unwrap();
        let error = &data["statements"][0]["error"];
        assert_eq!(error["code"], "42000");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("read-only preflight")
        );
        assert!(error["detail"].as_str().unwrap().contains("SHOW TABLES"));
        assert!(
            show.notes
                .iter()
                .any(|note| note.contains("read-only preflight"))
        );
        assert_eq!(run("SHOW TABLES", true).await.code, OK);
        for sql in [
            "INSERT INTO adit_maria_probe VALUES (1)",
            "UPDATE adit_maria_probe SET a = 2",
            "DELETE FROM adit_maria_probe",
            "DROP TABLE adit_maria_probe",
            "BEGIN NOT ATOMIC COMMIT; SET SESSION TRANSACTION READ WRITE; START TRANSACTION; INSERT INTO adit_maria_probe VALUES (3); COMMIT; END",
            "SET STATEMENT tx_read_only=0 FOR INSERT INTO adit_maria_probe VALUES (4)",
        ] {
            let denied = run(sql, false).await;
            assert_eq!(denied.code, QUERY_FAILED, "{sql}: {}", denied.data);
        }
        let read = run("SELECT count(*) FROM adit_maria_probe", false).await;
        assert_eq!(read.code, OK, "{}", read.data);
        let json: serde_json::Value = serde_json::from_str(&read.data).unwrap();
        assert_eq!(json["statements"][0]["rows"][0][0], "0");
        let writes = run("INSERT INTO adit_maria_probe VALUES (1); \
            IF (0) THEN SELECT 1; DELETE FROM adit_maria_probe; END IF; \
            CASE WHEN 0 THEN SELECT 1; DELETE FROM adit_maria_probe; ELSE SELECT 2; END CASE; \
            WHILE 0 DO SELECT 1; DELETE FROM adit_maria_probe; END WHILE; \
            REPEAT IF (0) THEN SELECT 1; DELETE FROM adit_maria_probe; END IF; UNTIL 1 END REPEAT; \
            BEGIN; INSERT INTO adit_maria_probe VALUES (2); ROLLBACK; SELECT count(*) FROM adit_maria_probe", true).await;
        assert_eq!(writes.code, OK, "{}", writes.data);
        let json: serde_json::Value = serde_json::from_str(&writes.data).unwrap();
        assert_eq!(
            json["statements"].as_array().unwrap().last().unwrap()["rows"][0][0],
            "1"
        );
        let ordinary = run(
            "SELECT 9223372036854775807 + a FROM adit_maria_probe",
            false,
        )
        .await;
        assert_eq!(ordinary.code, QUERY_FAILED, "{}", ordinary.data);
        let data: serde_json::Value = serde_json::from_str(&ordinary.data).unwrap();
        let error = &data["statements"][0]["error"];
        assert_eq!(error["code"], "22003");
        assert!(!error["message"].as_str().unwrap().contains("preflight"));
        assert!(error["detail"].is_null());
        let stopped = run("LOOP SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'stop'; DELETE FROM adit_maria_probe; END LOOP; SELECT count(*) FROM adit_maria_probe", true).await;
        assert_eq!(stopped.code, QUERY_FAILED, "{}", stopped.data);
        let json: serde_json::Value = serde_json::from_str(&stopped.data).unwrap();
        assert_eq!(json["failed"], 1);
        assert_eq!(json["statements"][0]["error"]["code"], "45000");
        assert_eq!(json["statements"][1]["rows"][0][0], "1");
        let cleaned = run("DROP TABLE adit_maria_probe", true).await;
        assert_eq!(cleaned.code, OK, "{}", cleaned.data);
    }

    fn argv(rest: &[&str]) -> Vec<String> {
        std::iter::once("adit".to_string())
            .chain(std::iter::once("query".to_string()))
            .chain(rest.iter().map(|s| (*s).to_string()))
            .collect()
    }

    fn ok(rest: &[&str]) -> Args {
        match parse(&argv(rest)) {
            Some(Ok(a)) => a,
            Some(Err(e)) => panic!("it should parse: {e}"),
            None => panic!("`query` was not recognised"),
        }
    }

    fn err(rest: &[&str]) -> String {
        match parse(&argv(rest)) {
            Some(Err(e)) => e,
            Some(Ok(_)) => panic!("it should have refused"),
            None => panic!("`query` was not recognised"),
        }
    }

    #[test]
    fn anything_that_is_not_query_is_left_alone() {
        assert!(parse(&["adit".into()]).is_none());
        assert!(parse(&["adit".into(), "--dump".into()]).is_none());
    }

    #[test]
    fn demo_rejects_profile_selection_and_write_access() {
        for args in [
            &["-p", "demo", "--demo", "SELECT 1"][..],
            &["--demo", "-g", "dev", "SELECT 1"],
            &["--database", "shop", "--demo", "SELECT 1"],
            &["--demo", "--allow-writes", "SELECT 1"],
        ] {
            assert!(err(args).contains("--demo"), "{args:?}");
        }
    }

    #[test]
    fn the_statement_profile_and_format_are_read() {
        let a = ok(&["-p", "pg-dev", "-f", "csv", "SELECT 1"]);
        assert_eq!(a.profile.as_deref(), Some("pg-dev"));
        assert_eq!(a.format, Format::Csv);
        assert_eq!(a.sql, Source::Literal("SELECT 1".into()));
        assert!(!a.allow_writes);
    }

    /// JSON by default: the caller most likely to use this is a program.
    #[test]
    fn the_default_format_is_json_and_the_default_is_read_only() {
        let a = ok(&["SELECT 1"]);
        assert_eq!(a.format, Format::Json);
        assert_eq!(a.database, None);
        assert!(!a.allow_writes, "writes must never be the default");
    }

    #[test]
    fn database_override_requires_a_name() {
        let a = ok(&["--database", "other db", "--batch", "--file", "-"]);
        assert_eq!(a.database.as_deref(), Some("other db"));
        assert!(err(&["SELECT 1", "--database"]).contains("--database needs a name"));
        assert!(err(&["--database", "", "SELECT 1"]).contains("--database needs a name"));
    }

    #[tokio::test]
    async fn database_override_is_refused_for_sqlite() {
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "local".into(),
            adit::config::Profile {
                backend: Backend::Sqlite,
                url: "sqlite::memory:".into(),
                ..adit::config::Profile::default()
            },
        );
        let args = ok(&["-p", "local", "--database", "other", "SELECT 1"]);
        let out = execute(cfg, args).await;
        assert_eq!(out.code, USAGE);
        assert!(out.data.contains("SQLite uses the profile's file"));
    }

    #[test]
    fn writes_need_the_long_flag() {
        assert!(ok(&["--allow-writes", "DELETE FROM t"]).allow_writes);
        // and nothing short enough to be a typo turns them on
        assert!(err(&["-w", "DELETE FROM t"]).contains("unknown option"));
    }

    /// A password on the command line is in the shell history and the
    /// process table. Refusing teaches where it should have gone; ignoring
    /// would leave the caller thinking it worked.
    #[test]
    fn a_password_argument_is_refused_with_the_reason() {
        let why = err(&["--password", "hunter2", "SELECT 1"]);
        assert!(why.contains("shell history"), "{why}");
        assert!(why.contains("password_command"), "{why}");
        assert!(!why.contains("hunter2"), "the refusal echoed the password");
    }

    #[test]
    fn a_statement_can_come_from_a_file_or_stdin() {
        assert_eq!(ok(&["--file", "q.sql"]).sql, Source::File("q.sql".into()));
        assert_eq!(ok(&["--file", "-"]).sql, Source::Stdin);
        for (first, second) in [("a", "b"), ("-", "-"), ("a", "-"), ("-", "b")] {
            assert!(err(&["--file", first, "--file", second]).contains("only once"));
        }
    }

    /// Reading stdin when nobody asked would hang on a terminal, so `-` is
    /// the only way in.
    #[test]
    fn giving_nothing_is_a_usage_error_rather_than_a_wait() {
        assert!(err(&[]).contains("no statement given"));
    }

    #[test]
    fn a_statement_and_a_file_together_are_refused() {
        assert!(err(&["--file", "q.sql", "SELECT 1"]).contains("not both"));
        assert!(err(&["--file", "-", "SELECT 1"]).contains("not both"));
        assert!(err(&["SELECT 1", "SELECT 2"]).contains("one statement"));
    }

    #[test]
    fn an_unknown_format_names_the_ones_there_are() {
        let why = err(&["-f", "yaml", "SELECT 1"]);
        assert!(why.contains("json or csv"), "{why}");
    }

    fn result() -> QueryResult {
        QueryResult {
            columns: vec![
                ("id".into(), "UInt32".into()),
                ("money".into(), "Decimal(38, 18)".into()),
            ],
            rows: vec![vec!["1".into(), "123456789.123456789012345678".into()]],
            ..Default::default()
        }
    }

    /// The claim the project is built on, at the one place it would be
    /// easiest to lose: a JSON number is a double, and this value is not
    /// representable as one.
    #[test]
    fn generated_result_rows_preserve_positions_and_exact_values() -> anyhow::Result<()> {
        use serde_json::{Value, json};

        // Grid text, whether SQL NULL, and the expected CSV field.
        let cells = [
            ("NULL", true, "NULL"),
            ("NULL", false, "NULL"),
            ("", false, ""),
            ("é,🦀", false, "\"é,🦀\""),
            ("\"quote\"", false, "\"\"\"quote\"\"\""),
            ("a\nb", false, "\"a\nb\""),
            ("9223372036854775807", false, "9223372036854775807"),
            (
                "123456789.123456789012345678",
                false,
                "123456789.123456789012345678",
            ),
        ];
        let columns = vec![
            ("same".into(), "text".into()),
            ("same".into(), "decimal".into()),
        ];
        for left in cells {
            for right in cells {
                let nulls = [left, right]
                    .iter()
                    .enumerate()
                    .filter_map(|(i, cell)| cell.1.then_some(i))
                    .collect();
                let r = QueryResult {
                    columns: columns.clone(),
                    rows: vec![vec![left.0.into(), right.0.into()]],
                    nulls: vec![nulls],
                    ..QueryResult::default()
                };
                let value = |(text, null, _)| if null { Value::Null } else { json!(text) };
                let json: Value = serde_json::from_str(&render(&r, Format::Json))?;
                assert_eq!(
                    json["columns"],
                    json!([
                        {"name":"same","type":"text"}, {"name":"same","type":"decimal"}
                    ])
                );
                assert_eq!(
                    json["rows"],
                    json!([[value(left), value(right)]]),
                    "{left:?}, {right:?}"
                );
                assert_eq!(json["row_count"], 1);
                assert_eq!(
                    render(&r, Format::Csv),
                    format!("same,same\n{},{}\n", left.2, right.2)
                );
                assert_eq!(adit::output::null_caveat(&r).is_some(), left.1 || right.1);
            }
        }
        Ok(())
    }

    #[test]
    fn retained_results_keep_loss_metadata_after_serialization() -> anyhow::Result<()> {
        use serde_json::{Value, json};

        for retained in [false, true] {
            for cancelled in [false, true] {
                let mut r = result();
                r.cancelled = cancelled;
                r.cancel_error = cancelled.then(|| "confirmation unavailable".into());
                r.truncated = !cancelled;
                if retained {
                    r.rows[0] = vec!["cut…[truncated]".into(), String::new()];
                    r.truncated_cells = vec![(0, 0)];
                } else {
                    r.rows.clear();
                }
                r.unreadable = vec![(0, 1), (1, 0)];
                let json: Value = serde_json::from_str(&render(&r, Format::Json))?;
                let (rows, truncated_cells, unreadable) = if retained {
                    (
                        json!([["cut…[truncated]", null]]),
                        json!([[0, 0]]),
                        json!([[0, 1]]),
                    )
                } else {
                    (json!([]), json!([]), json!([]))
                };
                assert_eq!(json["rows"], rows);
                assert_eq!(json["row_count"], usize::from(retained));
                assert_eq!(json["truncated_cells"], truncated_cells);
                assert_eq!(json["unreadable_cells"], unreadable);
                assert_eq!(json["truncated"], !cancelled);
                assert_eq!(json["cancelled"], cancelled);
                assert_eq!(json["cancel_error"], json!(r.cancel_error));
                assert_ne!(json["caveats"], json!([]));
                assert_eq!(
                    render(&r, Format::Csv),
                    if retained {
                        "id,money\ncut…[truncated],\n"
                    } else {
                        "id,money\n"
                    }
                );
            }
        }
        Ok(())
    }

    #[test]
    fn json_keeps_a_decimal_exactly_by_keeping_it_a_string() {
        let out = render(&result(), Format::Json);
        assert!(
            out.contains("\"123456789.123456789012345678\""),
            "the decimal was not quoted:\n{out}"
        );
        let back: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            back["rows"][0][1].as_str(),
            Some("123456789.123456789012345678")
        );
    }

    /// An agent handed a truncated result silently is the same lie as a
    /// human handed one, and worse: it will reason over it confidently.
    #[test]
    fn a_capped_result_says_so_in_the_output() {
        let mut r = result();
        r.rows.resize(adit::db::ROW_CAP, r.rows[0].clone());
        r.truncated = true;
        let out = render(&r, Format::Json);
        let v: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(v["truncated"], serde_json::Value::Bool(true));
        let caveats = v["caveats"].as_array().expect("an array");
        assert!(
            caveats
                .iter()
                .any(|c| c.as_str().unwrap_or("").contains("row cap")),
            "{out}"
        );
    }

    /// Present even when empty, so a caller checks one field rather than
    /// knowing which flags imply which warning.
    #[test]
    fn the_caveats_field_is_always_there() {
        let v: serde_json::Value =
            serde_json::from_str(&render(&result(), Format::Json)).expect("valid json");
        assert_eq!(v["caveats"].as_array().map(Vec::len), Some(0));
        assert_eq!(v["row_count"], serde_json::json!(1));
        assert_eq!(v["cancelled"], serde_json::Value::Bool(false));
    }

    /// Callers can branch on the code without seeing raw helper output.
    #[test]
    fn a_blocked_gpg_has_a_code_and_one_line_of_its_own() {
        let said = "secret command failed (exit status: 2)";
        let e = anyhow::Error::new(adit::config::GpgBlocked { said: said.into() })
            .context("resolving profile orders-prod");
        let json = Outcome::server(CANNOT_CONNECT, &e, Format::Json);
        let v: serde_json::Value = serde_json::from_str(&json.data).expect("valid json");
        assert_eq!(v["error"]["code"], "adit:gpg-blocked");
        assert_eq!(v["error"]["message"], adit::config::GpgBlocked::LEAD);
        assert_eq!(v["error"]["detail"], said);
        let first = json.notes[0].lines().next().unwrap_or_default();
        assert!(
            first.starts_with("[adit:gpg-blocked] GPG is blocked: "),
            "{first}"
        );
    }

    /// JSON callers get the failure as data; CSV has nowhere to put one,
    /// so stdout stays empty there. stderr says it either way.
    #[test]
    fn a_failure_is_an_error_object_in_json_and_nothing_in_csv() {
        let e = anyhow::anyhow!(
            "[\"Code: 60. DB::Exception: no table t. (UNKNOWN_TABLE) (version 25)\"]"
        )
        .context("reading result stream");
        let json = Outcome::server(QUERY_FAILED, &e, Format::Json);
        assert_eq!(json.code, QUERY_FAILED);
        let v: serde_json::Value = serde_json::from_str(&json.data).expect("valid json");
        assert_eq!(v["error"]["code"], "60");
        assert_eq!(v["error"]["message"], "no table t. (UNKNOWN_TABLE)");
        assert_eq!(
            json.notes,
            vec!["[60] no table t. (UNKNOWN_TABLE)".to_string()]
        );

        let csv = Outcome::server(QUERY_FAILED, &e, Format::Csv);
        assert!(
            csv.data.is_empty(),
            "CSV printed an error as if it were rows"
        );
        assert_eq!(csv.notes, json.notes);
    }

    /// SQLite is the fourth engine and not in `--query-check`, so the same
    /// three values go through a real SQLite file here.
    #[tokio::test]
    async fn sqlite_keeps_null_apart_from_the_text_null() {
        let dir = std::env::temp_dir().join(format!("adit-null-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("n.db");
        std::fs::File::create(&path).expect("create");
        let db = adit::db::Db::sqlite(&path.to_string_lossy(), adit::db::Access::ReadWrite)
            .await
            .expect("open");
        let r = db
            .query("SELECT NULL AS v UNION ALL SELECT 'NULL' UNION ALL SELECT ''")
            .await
            .expect("query");
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        let v: serde_json::Value = serde_json::from_str(&render(&r, Format::Json)).expect("json");
        let col: Vec<serde_json::Value> = v["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row[0].clone())
            .collect();
        assert_eq!(col, [serde_json::Value::Null, "NULL".into(), "".into()]);
    }

    /// A BLOB is its bytes, as the other engines show theirs. It was
    /// `<2 bytes>`: a size, in the place a value goes.
    #[tokio::test]
    async fn sqlite_shows_a_blob_as_its_bytes() {
        let dir = std::env::temp_dir().join(format!("adit-blob-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("b.db");
        std::fs::File::create(&path).expect("create");
        let db = adit::db::Db::sqlite(&path.to_string_lossy(), adit::db::Access::ReadWrite)
            .await
            .expect("open");
        let r = db.query("SELECT x'dead' AS b").await.expect("query");
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r.rows, [["0xDEAD"]]);
        assert_eq!(r.unreadable, Vec::<(usize, usize)>::new());
    }

    /// A value adit cannot read is null in JSON and its column named in a
    /// caveat — that value only, not the readable ones beside it in the
    /// column — and it is not SQL NULL: `nulls` keeps meaning only that.
    #[test]
    fn an_unreadable_value_is_null_in_json_and_named() {
        let mut r = result();
        r.columns[1].0 = r.columns[0].0.clone();
        r.mark_unreadable(0);
        r.push_row(vec![String::new(), "NULL".into()], vec![1]);
        r.push_row(vec!["3".into(), "3".into()], Vec::new());
        r.truncated_cells.push((2, 0));
        r.mark_unreadable(1); // this row never reached the result
        let v: serde_json::Value = serde_json::from_str(&render(&r, Format::Json)).expect("json");
        assert_eq!(v["rows"][0][0], "1", "{v}");
        assert_eq!(v["rows"][1], serde_json::json!([null, null]), "{v}");
        assert_eq!(v["rows"][2][0], "3", "{v}");
        assert_eq!(v["unreadable_cells"], serde_json::json!([[1, 0]]));
        assert_eq!(v["truncated_cells"], serde_json::json!([[2, 0]]));
        assert_eq!(v["truncated"], false);
        let caveats = v["caveats"].to_string();
        assert!(caveats.contains("1 value of id"), "{caveats}");
        assert!(!r.is_null(1, 0), "an unreadable cell was made SQL NULL");
    }

    /// The empty-result half of `--query-check`'s `empty`, for SQLite: no
    /// rows still names the columns, from a real table so they have types.
    #[tokio::test]
    async fn sqlite_names_the_columns_of_an_empty_result() {
        let dir = std::env::temp_dir().join(format!("adit-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("e.db");
        std::fs::File::create(&path).expect("create");
        let db = adit::db::Db::sqlite(&path.to_string_lossy(), adit::db::Access::ReadWrite)
            .await
            .expect("open");
        db.query("CREATE TABLE t (id INTEGER, name TEXT)")
            .await
            .expect("create table");
        let r = db
            .query("SELECT id, name, id AS id FROM t WHERE 0")
            .await
            .expect("query");
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r.rows.len(), 0);
        let names: Vec<&str> = r.columns.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["id", "name", "id"]);
        assert!(
            r.columns.iter().all(|(_, t)| !t.is_empty()),
            "{:?}",
            r.columns
        );
        assert_eq!(render(&r, Format::Csv).trim_end(), "id,name,id");
    }

    #[test]
    fn csv_is_the_same_encoder_the_export_key_uses() {
        assert_eq!(
            render(&result(), Format::Csv),
            adit::output::encode_csv(&result())
        );
    }

    #[test]
    fn a_cancelled_result_carries_the_reason_it_could_not_be_confirmed() {
        let mut r = result();
        r.cancelled = true;
        r.cancel_error = Some("no privilege to KILL".into());
        let v: serde_json::Value =
            serde_json::from_str(&render(&r, Format::Json)).expect("valid json");
        assert_eq!(v["cancel_error"], serde_json::json!("no privilege to KILL"));
    }

    /// A config with one SQLite profile, `lite`, on a file of its own.
    fn lite(tag: &str, read_only: Option<bool>) -> (Config, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("adit-q-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("l.db");
        std::fs::File::create(&path).expect("create");
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "lite".into(),
            adit::config::Profile {
                backend: adit::config::Backend::Sqlite,
                url: path.to_string_lossy().into_owned(),
                read_only,
                ..adit::config::Profile::default()
            },
        );
        (cfg, dir)
    }

    /// A batch is one connection, so a transaction in it holds. A temp
    /// table is the connection's own: on any other it is not there. Each
    /// statement used to check out a connection of its own, and SQLite's
    /// pool holds four.
    #[tokio::test]
    async fn a_sqlite_batch_runs_on_one_connection() {
        let (cfg, dir) = lite("one-conn", Some(false));
        let sql = "CREATE TEMP TABLE t (a int); INSERT INTO t VALUES (1); \
                   BEGIN; INSERT INTO t VALUES (2); ROLLBACK; SELECT count(*) FROM t";
        let mut a = ok(&["-p", "lite", "--allow-writes", sql]);
        a.mode = Mode::Batch;
        let out = execute(cfg, a).await;
        let _ = std::fs::remove_dir_all(&dir);
        let v: serde_json::Value = serde_json::from_str(&out.data).expect("json");
        assert_eq!(v["failed"], 0, "{}", out.data);
        assert_eq!(v["statements"][5]["rows"][0][0], "1", "{}", out.data);
    }

    fn error_code(out: &Outcome) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(&out.data).ok()?;
        v["error"]["code"].as_str().map(str::to_owned)
    }

    /// Under `-f json` a failure of adit's own is an error object on
    /// stdout, as a server's is. It was stderr only, and stdout was empty.
    #[tokio::test]
    async fn a_usage_failure_is_an_error_object_under_json() {
        let (cfg, dir) = lite("usage", None);
        let unknown_group =
            execute(cfg.clone(), ok(&["-g", "nope", "-p", "lite", "SELECT 1"])).await;
        let two = execute(cfg.clone(), ok(&["-p", "lite", "SELECT 1; SELECT 2"])).await;
        let csv = execute(
            cfg,
            ok(&["-g", "nope", "-p", "lite", "-f", "csv", "SELECT 1"]),
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        for (what, out) in [("unknown group", &unknown_group), ("two statements", &two)] {
            assert_eq!(out.code, USAGE, "{what}");
            assert_eq!(
                error_code(out).as_deref(),
                Some(USAGE_FAILURE),
                "{what}: {}",
                out.data
            );
        }
        assert!(
            csv.data.is_empty(),
            "CSV has no room for an error object: {}",
            csv.data
        );
        assert_eq!(csv.code, USAGE);
    }

    /// A `;` in a SQLite `[…]` name is part of the name: one statement,
    /// with its column named as written, and in a batch the statements
    /// around it are the ones the script has. A plain `SELECT 1; SELECT 2`
    /// is still refused without `--batch`, in the test above.
    #[tokio::test]
    async fn a_semicolon_in_a_bracketed_name_does_not_split() {
        let (cfg, dir) = lite("brackets", None);
        let one = execute(cfg.clone(), ok(&["-p", "lite", "SELECT 1 AS [a;b]"])).await;
        let two = execute(
            cfg,
            ok(&[
                "-p",
                "lite",
                "--batch",
                "SELECT 1 AS [a;b]; SELECT 2 AS normal",
            ]),
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(one.code, OK, "{}", one.data);
        let v: serde_json::Value = serde_json::from_str(&one.data).expect("json");
        assert_eq!(v["columns"][0]["name"], "a;b", "{v}");
        assert_eq!(two.code, OK, "{}", two.data);
        let v: serde_json::Value = serde_json::from_str(&two.data).expect("json");
        let sql: Vec<&str> = v["statements"]
            .as_array()
            .expect("statements")
            .iter()
            .map(|s| s["sql"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(sql, ["SELECT 1 AS [a;b]", "SELECT 2 AS normal"], "{v}");
        assert_eq!(v["failed"], 0, "{v}");
    }

    /// A trigger is one statement: its body runs when the trigger fires,
    /// not when the batch reaches it. Split, the second `INSERT` ran on its
    /// own, and alone the trigger was refused as three statements.
    #[tokio::test]
    async fn a_trigger_body_runs_only_when_it_fires() {
        let (cfg, dir) = lite("trigger", Some(false));
        let batch = execute(
            cfg.clone(),
            ok(&[
                "-p",
                "lite",
                "--batch",
                "--allow-writes",
                "CREATE TABLE a (x); CREATE TABLE log (y); \
                 CREATE TRIGGER t AFTER INSERT ON a BEGIN \
                 INSERT INTO log VALUES (1); INSERT INTO log VALUES (2); END; \
                 SELECT count(*) AS n FROM log; \
                 INSERT INTO a VALUES (1); \
                 SELECT count(*) AS n FROM log",
            ]),
        )
        .await;
        let alone = execute(
            cfg,
            ok(&[
                "-p",
                "lite",
                "--allow-writes",
                "CREATE TRIGGER u AFTER DELETE ON a BEGIN DELETE FROM log; SELECT 1; END",
            ]),
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(batch.code, OK, "{}", batch.data);
        let v: serde_json::Value = serde_json::from_str(&batch.data).expect("json");
        let s = v["statements"].as_array().expect("statements");
        assert_eq!(s.len(), 6, "{v}");
        assert_eq!(s[3]["rows"][0][0], "0", "the body ran before it fired: {v}");
        assert_eq!(s[5]["rows"][0][0], "2", "{v}");
        assert_eq!(alone.code, OK, "{}", alone.data);
    }

    /// A MySQL stored program cut at an inner `;` would run its body as
    /// statements of its own, so one whose body adit cannot match runs not
    /// at all: refused before adit even connects, which the unreachable
    /// port proves. One it can match gets as far as connecting.
    #[tokio::test]
    async fn a_mysql_program_adit_cannot_match_is_refused_before_connecting() {
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "my".into(),
            adit::config::Profile {
                backend: adit::config::Backend::MySql,
                url: "mysql://u:p@127.0.0.1:1/x".into(),
                ..adit::config::Profile::default()
            },
        );
        let unmatched = "CREATE PROCEDURE p() IF (1) THEN SELECT 1; DELETE FROM t; END IF";
        for args in [
            &["-p", "my", "--allow-writes", unmatched][..],
            &["-p", "my", "--allow-writes", "--batch", unmatched][..],
        ] {
            let out = execute(cfg.clone(), ok(args)).await;
            assert_eq!(out.code, USAGE, "{args:?}: {}", out.data);
            assert!(out.data.contains("BEGIN … END"), "{}", out.data);
        }
        let routine = "CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END";
        for args in [
            &["-p", "my", "--allow-writes", routine][..],
            &["-p", "my", "SELECT 1"][..],
        ] {
            let out = execute(cfg.clone(), ok(args)).await;
            assert_eq!(out.code, CANNOT_CONNECT, "{args:?}: {}", out.data);
        }
    }

    /// `adit:config` object on stdout under `-f json`. It used to print to
    /// stderr and return before any output was built.
    #[tokio::test]
    async fn a_config_that_will_not_load_is_an_error_object_under_json() {
        let dir = std::env::temp_dir().join(format!("adit-q-badcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[profiles.x\n").expect("write");
        let out = run_with(
            || Config::load(&path),
            ok(&["-p", "x", "SELECT 1"]),
            &mut std::io::sink(),
            &mut |_| {},
            None,
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.code, CANNOT_CONNECT);
        assert_eq!(
            error_code(&out).as_deref(),
            Some(CONFIG_FAILURE),
            "{}",
            out.data
        );
    }

    /// `--allow-writes` on a profile that stays read-only says why.
    #[tokio::test]
    async fn allow_writes_says_what_kept_it_read_only() {
        for (tag, read_only, why) in [
            ("default", None, "default_access is read-only"),
            ("profile", Some(true), "its profile sets read_only = true"),
        ] {
            let (cfg, dir) = lite(tag, read_only);
            let out = execute(cfg, ok(&["-p", "lite", "--allow-writes", "SELECT 1"])).await;
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(out.code, OK, "{tag}: {:?}", out.notes);
            assert!(
                out.notes
                    .iter()
                    .any(|n| n.contains("stays read-only") && n.contains(why)),
                "{tag}: {:?}",
                out.notes
            );
        }
        // and nothing when it does widen
        let (mut cfg, dir) = lite("widens", Some(false));
        cfg.default_access = adit::config::DefaultAccess::ReadWrite;
        let out = execute(cfg, ok(&["-p", "lite", "--allow-writes", "SELECT 1"])).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !out.notes.iter().any(|n| n.contains("read-only")),
            "{:?}",
            out.notes
        );
    }
}

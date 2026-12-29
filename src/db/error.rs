//! A failure in the words the server used.
//!
//! What reached the user before this was the error's `Display` chain, and
//! every engine pads it differently: sqlx prints a database error and then
//! its source, which is the same message again, and Postgres appends
//! `at line 1449` — a line in the server's own C source. `ClickHouse`
//! arrives as `bad response: [] [] ["Code: 60. DB::Exception: …"]`. None
//! of it carries the SQLSTATE, which is the one part a script can branch
//! on.
//!
//! CLI, terminal and desktop share the same error wording and secret scrubbing.

use std::fmt;

use sqlx::error::DatabaseError;

/// A statement of a [`super::Session`] that was never sent, because one
/// before it left the connection in a state nobody knows. `adit query`
/// reports it as `adit:not-run`, so a caller can tell a statement that
/// failed from one that never ran.
#[derive(Debug)]
pub struct NotRun {
    pub why: String,
}

impl NotRun {
    pub const CODE: &'static str = "adit:not-run";
}

impl fmt::Display for NotRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not run: {}", self.why)
    }
}

impl std::error::Error for NotRun {}

#[derive(Debug)]
pub(super) struct MariaDbReadOnlyPreflight;

impl fmt::Display for MariaDbReadOnlyPreflight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("checking MariaDB's read-only policy")
    }
}

/// Whether the server answered `e` itself — an error it sent, after which
/// the connection is as usable as after any statement. Anything else, a
/// timeout or a broken socket, is not.
pub fn server_answered(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::Database(_))
        ) || matches!(
            c.downcast_ref::<clickhouse::error::Error>(),
            // A proxy can return a numbered HTTP error without a ClickHouse exception.
            Some(clickhouse::error::Error::BadResponse(body))
                if body.contains(". DB::") && clickhouse_exception(body).is_some()
        )
    })
}

/// A failure as the server reported it, or the error chain when no server
/// was involved: a timeout, a refused connection, a bad config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerError {
    /// SQLSTATE on Postgres and MySQL, the numeric code on `ClickHouse`, the
    /// result code on SQLite. `None` when the failure did not come from a
    /// server.
    pub code: Option<String>,
    pub message: String,
    /// Postgres's explanation, where it sent one — which key a unique
    /// violation collided on, for instance
    pub detail: Option<String>,
    pub hint: Option<String>,
}

impl ServerError {
    /// The first server error anywhere in the chain wins: the contexts
    /// above it — `running query`, `submitting query` — name the step, not
    /// the news.
    pub fn from_error(e: &anyhow::Error) -> Self {
        let mut found = Self::unscrubbed(e);
        // the one funnel query-time errors pass through on their way to
        // text, so the one place a resolved secret is cut out of them
        found.message = super::scrub_known(&found.message);
        found.detail = found.detail.map(|d| super::scrub_known(&d));
        found.hint = found.hint.map(|h| super::scrub_known(&h));
        found
    }

    fn unscrubbed(e: &anyhow::Error) -> Self {
        for cause in e.chain() {
            // not a server's error, but one with a code of adit's own,
            // because what it tells an agent to do is different
            if let Some(g) = cause.downcast_ref::<crate::config::GpgBlocked>() {
                return Self {
                    code: Some(crate::config::GpgBlocked::CODE.to_owned()),
                    message: crate::config::GpgBlocked::LEAD.to_owned(),
                    detail: Some(g.said.clone()),
                    hint: None,
                };
            }
            // flattened to keep a secret out, with the server's error kept
            // beside it; without one, the text is the chain, as below
            if let Some(n) = cause.downcast_ref::<NotRun>() {
                return Self {
                    code: Some(NotRun::CODE.to_owned()),
                    message: n.to_string(),
                    ..Self::default()
                };
            }
            if let Some(Scrubbed {
                server: Some(found),
                ..
            }) = cause.downcast_ref::<Scrubbed>()
            {
                return found.clone();
            }
            if let Some(sqlx::Error::Database(d)) = cause.downcast_ref::<sqlx::Error>() {
                let mut found = Self::from_database(d.as_ref());
                if e.is::<MariaDbReadOnlyPreflight>() {
                    found.detail = Some(found.message);
                    found.message =
                        "MariaDB read-only preflight failed. Adit requires the statement to support EXPLAIN."
                            .into();
                    found.hint =
                        Some("Use an explainable SELECT or an Adit catalog command.".into());
                }
                return found;
            }
            if let Some(found) = clickhouse_exception(&cause.to_string()) {
                return found;
            }
        }
        Self {
            message: chain(e),
            ..Self::default()
        }
    }

    fn from_database(d: &dyn DatabaseError) -> Self {
        let pg = d.try_downcast_ref::<sqlx::postgres::PgDatabaseError>();
        Self {
            code: d.code().map(std::borrow::Cow::into_owned),
            message: d.message().to_owned(),
            detail: pg.and_then(|p| p.detail()).map(str::to_owned),
            hint: pg.and_then(|p| p.hint()).map(str::to_owned),
        }
    }

    /// For `adit query -f json`: the same fields, so a caller branches on
    /// `code` rather than on wording.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "detail": self.detail,
                "hint": self.hint,
            }
        })
    }
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(code) => write!(f, "[{code}] {}", self.message)?,
            None => write!(f, "{}", self.message)?,
        }
        if let Some(d) = &self.detail {
            write!(f, "\ndetail: {d}")?;
        }
        if let Some(h) = &self.hint {
            write!(f, "\nhint: {h}")?;
        }
        Ok(())
    }
}

/// An error that held a secret, as its text with the secret cut out.
///
/// The text alone would lose the server's code — a wrong password whose
/// message names a user spelled like the password came out `code: null` —
/// so the server's error is taken first and cut the same way. Nothing of
/// the original is kept: no `source()`, or `{:#}` would print it again.
#[derive(Debug)]
pub struct Scrubbed {
    text: String,
    server: Option<ServerError>,
}

impl Scrubbed {
    pub fn new(e: &anyhow::Error, secrets: &[String]) -> Self {
        let cut = |t: &str| super::scrub(t, secrets);
        let found = ServerError::unscrubbed(e);
        Self {
            text: cut(&chain(e)),
            server: found.code.is_some().then(|| ServerError {
                message: cut(&found.message),
                detail: found.detail.as_deref().map(cut),
                hint: found.hint.as_deref().map(cut),
                ..found
            }),
        }
    }

    /// The text, cut; equal to the chain when there was nothing to cut.
    pub fn text(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for Scrubbed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Scrubbed {}

/// Show the server message and code, falling back to the context chain.
/// Both forms remove resolved secrets.
pub fn reason(e: &anyhow::Error) -> String {
    ServerError::from_error(e).to_string()
}

/// Keep the full context chain while removing resolved secrets.
pub fn whole(e: &anyhow::Error) -> String {
    super::scrub_known(&chain(e))
}

/// The chain, joined, without a cause that only repeats what the error
/// above it already said.
pub fn chain(e: &anyhow::Error) -> String {
    let mut out: Vec<String> = Vec::new();
    for cause in e.chain() {
        let text = cause.to_string();
        if out.last().is_some_and(|prev| prev.contains(&text)) {
            continue;
        }
        out.push(text);
    }
    out.join(": ")
}

/// `Code: 60. DB::Exception: <message>. (UNKNOWN_TABLE) (version 25.8…)`,
/// wherever it sits in the text — the HTTP interface wraps it in the
/// result format's framing, here a JSON string inside an array.
fn clickhouse_exception(text: &str) -> Option<ServerError> {
    let at = text.find("Code: ")?;
    let line = text[at..].lines().next().unwrap_or_default();
    // inside a JSON string the quotes and backslashes are escaped; undo
    // that by reading it back as the string it was
    let line = match line.find("\"]") {
        Some(end) => serde_json::from_str::<String>(&format!("\"{}\"", &line[..end]))
            .unwrap_or_else(|_| line[..end].to_owned()),
        None => line.to_owned(),
    };
    let rest = line.strip_prefix("Code: ")?;
    let (code, rest) = rest.split_once(". ")?;
    if code.is_empty() || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let message = rest.strip_prefix("DB::Exception: ").unwrap_or(rest);
    let message = match message.rfind(" (version ") {
        Some(v) => &message[..v],
        None => message,
    };
    Some(ServerError {
        code: Some(code.to_owned()),
        message: message.trim_end().to_owned(),
        ..ServerError::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error raised long after `open`, from code that never saw the
    /// profile, still has the secret cut out on its way to text.
    #[test]
    fn a_later_error_is_scrubbed_of_a_secret_resolved_earlier() {
        super::super::remember_secrets(&["S3cretResolvedEarlier".into()]);
        let e =
            anyhow::anyhow!("handshake with S3cretResolvedEarlier failed").context("running query");
        let got = ServerError::from_error(&e).to_string();
        assert!(!got.contains("S3cret"), "{got}");
        assert!(got.contains("handshake with … failed"), "{got}");
    }

    #[test]
    fn a_clickhouse_exception_is_read_out_of_its_framing() {
        let raw = "bad response: []\n[]\n[\"Code: 60. DB::Exception: Unknown table \
                   expression identifier 'missing_table' in scope SELECT * FROM \
                   missing_table. (UNKNOWN_TABLE) (version 25.8.33.6 (official build))\"]";
        let e = anyhow::anyhow!(raw.to_owned()).context("reading result stream");
        let got = ServerError::from_error(&e);
        assert_eq!(got.code.as_deref(), Some("60"));
        assert_eq!(
            got.message,
            "Unknown table expression identifier 'missing_table' in scope \
             SELECT * FROM missing_table. (UNKNOWN_TABLE)"
        );
        assert_eq!(
            got.to_string(),
            "[60] Unknown table expression identifier 'missing_table' in scope \
             SELECT * FROM missing_table. (UNKNOWN_TABLE)"
        );
    }

    #[test]
    fn escaped_quotes_in_a_clickhouse_message_come_back_as_quotes() {
        let raw = r#"["Code: 62. DB::Exception: Syntax error near \"FORM\". (SYNTAX_ERROR) (version 25.8)"]"#;
        let got = ServerError::from_error(&anyhow::anyhow!(raw.to_owned()));
        assert_eq!(got.code.as_deref(), Some("62"));
        assert_eq!(got.message, r#"Syntax error near "FORM". (SYNTAX_ERROR)"#);
    }

    /// Not a server error: the whole chain, since the step is all there is.
    #[test]
    fn without_a_server_the_chain_is_the_message() {
        let e = anyhow::anyhow!("connection refused").context("opening pg-dev");
        let got = ServerError::from_error(&e);
        assert_eq!(got.code, None);
        assert_eq!(got.to_string(), "opening pg-dev: connection refused");
    }

    /// sqlx prints a database error and then its source, which is the same
    /// text; the repeat goes.
    #[test]
    fn a_cause_that_repeats_its_parent_is_dropped() {
        #[derive(Debug)]
        struct Inner;
        impl fmt::Display for Inner {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("no such table: t")
            }
        }
        impl std::error::Error for Inner {}
        #[derive(Debug)]
        struct Outer(Inner);
        impl fmt::Display for Outer {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("error returned from database: no such table: t")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let e = anyhow::Error::new(Outer(Inner)).context("running query");
        assert_eq!(
            chain(&e),
            "running query: error returned from database: no such table: t"
        );
    }

    #[test]
    fn url_credentials_are_removed_from_structured_errors() {
        use std::fmt::Write as _;

        for suffix in ["-ASCII", "/punct:@", "/\"quote\"", "/café", "/🦀"] {
            let prefix = "synthetic-password";
            let password = format!("{prefix}{suffix}");
            let mut encoded = String::new();
            for byte in password.bytes() {
                write!(encoded, "%{byte:02X}").unwrap();
            }
            let url = format!("postgres://reader:{encoded}@example.invalid/shop?password={prefix}");
            let secrets = crate::db::url_secrets(&url);
            let original = anyhow::anyhow!(
                "Code: 62. DB::Exception: login failed for {password}, also {encoded} and {prefix}. (SYNTAX_ERROR)"
            );
            let scrubbed = Scrubbed::new(&original, &secrets);
            let rendered = ServerError::from_error(&anyhow::Error::new(scrubbed));
            let json = rendered.to_json();
            assert_eq!(json["error"]["code"], "62");
            let expected = "login failed for …, also … and …. (SYNTAX_ERROR)";
            assert_eq!(json["error"]["message"], expected);
            assert_eq!(rendered.to_string(), format!("[62] {expected}"));
        }
    }

    #[test]
    fn detail_and_hint_get_a_line_each() {
        let e = ServerError {
            code: Some("23505".into()),
            message: "duplicate key value violates unique constraint \"u_pkey\"".into(),
            detail: Some("Key (id)=(1) already exists.".into()),
            hint: None,
        };
        assert_eq!(
            e.to_string(),
            "[23505] duplicate key value violates unique constraint \"u_pkey\"\n\
             detail: Key (id)=(1) already exists."
        );
        let j = e.to_json();
        assert_eq!(j["error"]["code"], "23505");
        assert_eq!(j["error"]["hint"], serde_json::Value::Null);
    }

    /// The real thing, not a stand-in: SQLite is in-process, so a server
    /// error is one bad statement away.
    #[tokio::test]
    async fn a_real_sqlite_error_has_its_code_and_no_padding() {
        let dir = std::env::temp_dir().join(format!("adit-error-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("empty.db");
        std::fs::File::create(&path).expect("create");
        let db = crate::db::Db::sqlite(&path.to_string_lossy(), crate::db::Access::ReadWrite)
            .await
            .expect("open");
        let e = db
            .query("SELECT * FROM missing_table")
            .await
            .expect_err("fails");
        let got = ServerError::from_error(&e);
        assert_eq!(got.code.as_deref(), Some("1"));
        assert_eq!(got.message, "no such table: missing_table");
        assert_eq!(got.to_string(), "[1] no such table: missing_table");
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

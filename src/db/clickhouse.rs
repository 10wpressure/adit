//! `ClickHouse` over HTTP. Results arrive as a text byte stream, not typed
//! rows, so every value is rendered to `String` here.

use super::access::{Access, CLICKHOUSE_READONLY};
use super::{QUERY_TIMEOUT, QueryResult, ROW_CAP, Relation, render_cell};
use anyhow::{Context, Result, bail};
use clickhouse::{Client, Compression};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct ClickHouseDb {
    client: Client,
    #[cfg(feature = "gui")]
    pub(super) target: String,
    access: Access,
}

const EXCEPTION_SETTING: &str = "http_write_exception_in_output_format";
const RESULT_FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";

#[derive(Debug)]
pub(super) struct UnsupportedFormat(String);

impl std::fmt::Display for UnsupportedFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsupportedFormat {}

async fn check_output_format(client: &Client, sql: &str) -> Result<()> {
    if !sql
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| {
            word.eq_ignore_ascii_case("FORMAT") || word.eq_ignore_ascii_case(EXCEPTION_SETTING)
        })
    {
        return Ok(());
    }
    let formatted = client
        .query("SELECT formatQuery(?)")
        .bind(sql)
        .fetch_all::<String>()
        .await
        .context("checking the ClickHouse output format")?;
    let [formatted] = formatted.as_slice() else {
        bail!("ClickHouse formatQuery returned an unexpected result");
    };
    // shortcut: relies on formatQuery's layout, check response headers when the driver exposes them.
    if let Some(format) = formatted
        .lines()
        .filter_map(|line| line.strip_prefix("FORMAT "))
        .find(|format| !format.trim_matches('`').eq_ignore_ascii_case(RESULT_FORMAT))
    {
        return Err(UnsupportedFormat(format!(
            "ClickHouse output FORMAT {format} is incompatible with Adit. Remove the FORMAT clause or use {RESULT_FORMAT}"
        )).into());
    }
    if formatted
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("SETTINGS "))
        .any(|settings| {
            settings.split(", ").any(|pair| {
                pair.split_once(" = ")
                    .is_some_and(|(key, _)| key == EXCEPTION_SETTING)
            })
        })
    {
        return Err(UnsupportedFormat(format!(
            "ClickHouse {EXCEPTION_SETTING} is managed by Adit. Remove it from SETTINGS"
        ))
        .into());
    }
    Ok(())
}

/// Longer than `QUERY_TIMEOUT` so the client normally kills first; this only
/// matters when nothing client-side is left running, such as after a crash.
const MAX_EXECUTION_TIME: &str = "60";

/// How long esc waits for the server to confirm a kill. A kill normally
/// lands in a few milliseconds; past this, the cancel says it could not
/// confirm one rather than holding the screen until the query's deadline.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// An explicit config field beats what the connection string carried; an
/// empty one means "whatever the DSN said".
fn pick<'a>(configured: &'a str, from_dsn: Option<&'a str>) -> &'a str {
    if configured.is_empty() {
        from_dsn.unwrap_or("")
    } else {
        configured
    }
}

impl ClickHouseDb {
    /// `url` may use the `clickhouse://` scheme other tools write; see
    /// `dsn::clickhouse_url` for why the port is not rewritten with it.
    pub fn connect(url: &str, creds: super::Creds<'_>, access: Access) -> Result<Self> {
        let target = super::dsn::clickhouse_target(url).map_err(|e| anyhow::anyhow!(e))?;
        // config wins where it says something; otherwise take what the DSN
        // carried, which for a stored connection string is everything
        let user = pick(creds.user, target.user.as_deref());
        let password = pick(creds.password, target.password.as_deref());
        let database = pick(creds.database, target.database.as_deref());
        let mut client = Client::default()
            .with_url(&target.url)
            .with_user(user)
            .with_password(password)
            // text formats are not LZ4 framed; compression breaks fetch_bytes
            .with_compression(Compression::None)
            // Keep late exceptions outside JSON so a log message is always data.
            .with_setting(EXCEPTION_SETTING, "0")
            // without these, Decimal arrives as a JSON number and loses
            // precision through f64
            .with_setting("output_format_json_quote_decimals", "1")
            .with_setting("output_format_json_quote_64bit_integers", "1")
            .with_setting("max_execution_time", MAX_EXECUTION_TIME);
        if !database.is_empty() {
            client = client.with_database(database);
        }
        // on the client, not per query, so the catalog, the kill path and
        // anything added later inherit it without remembering to
        if access.is_read_only() {
            client = client.with_setting(CLICKHOUSE_READONLY.0, CLICKHOUSE_READONLY.1);
        }
        Ok(Self {
            client,
            access,
            #[cfg(feature = "gui")]
            target: super::target_id(&[
                b"clickhouse",
                target.url.as_bytes(),
                user.as_bytes(),
                database.as_bytes(),
            ]),
        })
    }

    pub fn access(&self) -> Access {
        self.access
    }

    pub fn database(&self) -> Option<&str> {
        self.client.database()
    }

    /// Read back the setting the server applied to a request of ours. The
    /// value cannot be lowered by the SQL we go on to send, so seeing `2`
    /// here is enough.
    pub async fn verify_read_only(&self) -> Result<()> {
        let r = self
            .query("SELECT value FROM system.settings WHERE name = 'readonly'")
            .await
            .context("asking the server which readonly level it applied")?;
        let got = r
            .rows
            .first()
            .and_then(|c| c.first())
            .map_or("", String::as_str);
        anyhow::ensure!(
            got == CLICKHOUSE_READONLY.1,
            "server applied readonly={got:?}, expected {:?}; refusing to open a read-only connection",
            CLICKHOUSE_READONLY.1
        );
        Ok(())
    }

    /// One round trip, so a connection that will not answer fails while it
    /// is being opened, where the error says so.
    pub async fn ping(&self) -> Result<()> {
        self.query("SELECT 1")
            .await
            .map(|_| ())
            .context("connecting to ClickHouse")
    }

    /// the crate reads `?` as a bind placeholder; we never bind, so escape it
    pub(crate) fn escape(sql: &str) -> String {
        sql.replace('?', "??")
    }

    pub async fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_cancellable(sql, "", &CancellationToken::new(), QUERY_TIMEOUT)
            .await
    }

    /// Cancelling stops us reading; the server keeps working until `kill`
    /// targets `query_id`, which is why the id is explicit.
    /// `deadline` bounds the whole exchange including connect, because a
    /// black-holed endpoint otherwise waits forever.
    pub async fn query_cancellable(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        tokio::time::timeout(deadline, self.run(sql, query_id, cancel, None))
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {}s", deadline.as_secs()))?
    }

    pub(super) async fn query_with_statement_timeout(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<QueryResult> {
        let server_timeout = (deadline != QUERY_TIMEOUT).then_some(deadline);
        let Ok(result) =
            tokio::time::timeout(deadline, self.run(sql, query_id, cancel, server_timeout)).await
        else {
            let why = self.confirm_kill(query_id).await;
            let detail = why.map_or_else(String::new, |why| format!("; {why}"));
            bail!("timed out after {}s{detail}", deadline.as_secs());
        };
        result
    }

    async fn submit(
        &self,
        sql: &str,
        query_id: &str,
        server_timeout: Option<Duration>,
    ) -> Result<clickhouse::query::BytesCursor> {
        let mut client = self.client.clone();
        if !query_id.is_empty() {
            client = client.with_setting("query_id", query_id);
        }
        if let Some(server_timeout) = server_timeout {
            client =
                client.with_setting("max_execution_time", server_timeout.as_secs().to_string());
        }
        check_output_format(&client, sql).await?;
        client
            .query(&Self::escape(sql))
            .fetch_bytes(RESULT_FORMAT)
            .context("submitting query")
    }

    async fn run(
        &self,
        sql: &str,
        query_id: &str,
        cancel: &CancellationToken,
        server_timeout: Option<Duration>,
    ) -> Result<QueryResult> {
        let mut cursor = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(QueryResult {
                cancelled: true,
                cancel_error: self.confirm_kill(query_id).await,
                ..Default::default()
            }),
            r = self.submit(sql, query_id, server_timeout) => r?,
        };

        let mut out = QueryResult::default();
        let mut budget = super::Budget::default();
        let mut pending = LineBuf::default();
        let mut header = 0usize;
        let mut exception = false;

        loop {
            let chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    // Dropping the read does not stop the server, and
                    // this is the path `esc` takes. Postgres and MySQL
                    // kill from inside their own cancel arm; ClickHouse
                    // did not, so pressing esc stopped the rows arriving
                    // and left the query running — measured 1 before,
                    // 1 after. The kill itself waits until the response
                    // is closed; see below.
                    out.cancelled = true;
                    break;
                }
                c = cursor.next() => c.context("reading result stream")?,
            };
            // A clean HTTP end also terminates the last JSON record.
            for record in pending.lines(chunk.as_deref().unwrap_or(b"\n")) {
                let (line, lossy) = record?;
                let line = line.trim_end();
                if line.is_empty() {
                    continue;
                }
                // The driver detects a whole exception in one chunk. In 25.8
                // the marker and the error line can arrive in separate reads.
                if exception {
                    if line.starts_with("Code: ") && line.contains(". DB::") {
                        return Err(clickhouse::error::Error::BadResponse(line.to_owned()).into());
                    }
                    bail!("invalid ClickHouse exception frame");
                }
                if line == "__exception__" {
                    exception = true;
                    continue;
                }
                match header {
                    0 => {
                        let names: Vec<String> = serde_json::from_str(line)
                            .map_err(|_| anyhow::anyhow!("invalid ClickHouse column names"))?;
                        out.columns = names.into_iter().map(|n| (n, String::new())).collect();
                        header = 1;
                    }
                    1 => {
                        let types: Vec<String> = serde_json::from_str(line)
                            .map_err(|_| anyhow::anyhow!("invalid ClickHouse column types"))?;
                        if types.len() != out.columns.len() {
                            bail!(
                                "ClickHouse header: expected {} types, got {}",
                                out.columns.len(),
                                types.len()
                            );
                        }
                        for (column, ty) in out.columns.iter_mut().zip(types) {
                            column.1 = ty;
                        }
                        header = 2;
                    }
                    _ => {
                        decode_row(line, lossy, &mut out, &mut budget)?;
                        if out.truncated {
                            break;
                        }
                    }
                }
            }
            if out.truncated || chunk.is_none() {
                break;
            }
        }

        if out.cancelled {
            // Closed before the kill, not after. Left open and unread, it
            // fills the socket, the server blocks writing to it, and a
            // query blocked in a write never sees `KILL … SYNC`, which
            // waits for it: esc then hung to the deadline. Measured: the
            // first chunk read, the kill started, and nothing for 30s.
            drop(cursor);
            out.cancel_error = self.confirm_kill(query_id).await;
            return Ok(out);
        }

        if header == 1 {
            bail!("incomplete ClickHouse response: missing column types");
        }

        if exception {
            bail!("incomplete ClickHouse exception frame");
        }

        Ok(out)
    }

    /// Kill, and say why if it could not.
    ///
    /// `None` means the server accepted it. Anything else is the reason,
    /// and the caller must show it rather than report a clean cancel:
    /// an identity without `KILL QUERY` gets a refusal here, and
    /// "cancelled" would be a lie that leaves a query running.
    async fn confirm_kill(&self, query_id: &str) -> Option<String> {
        if query_id.is_empty() {
            return Some("no query id, so the server cannot be told which".into());
        }
        // boxed because `kill` issues its own query through this same
        // path, which is a recursive async fn without it. Bounded by
        // itself rather than by the query's deadline: a kill the server
        // will not confirm is reported, not waited out with esc pressed.
        match tokio::time::timeout(KILL_GRACE, Box::pin(self.kill(query_id))).await {
            Ok(Ok(())) => None,
            // A KILL exception belongs to cancellation, not the original query.
            Ok(Err(e)) => Some(super::ServerError::from_error(&e).to_string()),
            Err(_) => Some(format!(
                "the server did not confirm the kill within {}s; the query may still be running",
                KILL_GRACE.as_secs()
            )),
        }
    }

    /// Stop the query server-side. Dropping the read future does not.
    pub async fn kill(&self, query_id: &str) -> Result<()> {
        let sql = format!(
            "KILL QUERY WHERE query_id = '{}' SYNC",
            query_id.replace('\'', "''")
        );
        self.query(&sql).await.map(|_| ())
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        let r = self
            .query("SELECT name FROM system.databases ORDER BY name")
            .await?;
        r.database_names(0)
    }

    /// Columns, types, nullability and key membership.
    ///
    /// `ClickHouse` carries nullability inside the type — `Nullable(String)` —
    /// so it is derived here rather than read from a column, to keep the
    /// shape identical across the three engines and out of the UI.
    pub async fn structure(&self, database: &str, table: &str) -> Result<QueryResult> {
        let sql = format!(
            "SELECT name AS `name`, type AS `type`, \
             if(startsWith(type, 'Nullable('), 'YES', 'NO') AS `nullable`, \
             if(is_in_primary_key, 'PK', '') AS `key`, \
             default_expression AS `default` \
             FROM system.columns WHERE database = '{}' AND table = '{}' \
             ORDER BY position",
            database.replace('\'', "''"),
            table.replace('\'', "''")
        );
        self.query(&sql).await
    }

    pub async fn tables(&self, database: &str) -> Result<(Vec<Relation>, bool)> {
        let sql = format!(
            "SELECT name, {KIND} FROM system.tables \
             WHERE database = '{}' AND {NOT_INNER} ORDER BY name",
            database.replace('\'', "''")
        );
        let r = self.query(&sql).await?;
        Ok(super::relations(r))
    }

    /// What `ClickHouse` has instead of indexes.
    ///
    /// It has no secondary index in the sense the other engines mean. It
    /// has a sorting key, usually a partition key, and optionally
    /// data-skipping indexes — none of which is "an index on a column",
    /// and all of which decide whether a query is fast. Reporting them
    /// under their own names is the same discipline the structure view
    /// already follows: say what this engine says, rather than normalise
    /// it into a shape that would be a lie.
    ///
    /// An empty pane here would read as "no indexes", which is both false
    /// and the opposite of useful.
    pub async fn indexes(&self, database: &str, table: &str) -> Result<QueryResult> {
        let (d, t) = (database.replace('\'', "''"), table.replace('\'', "''"));
        // The filter is in a WITH rather than beside the projection: alias
        // `name` to a literal in the same SELECT and ClickHouse resolves
        // `WHERE name = 'orders'` against the *alias*, so the condition is
        // always false and the pane is silently empty. Filtering first
        // leaves nothing to shadow.
        let sql = format!(
            "WITH t AS ( \
               SELECT sorting_key, partition_key FROM system.tables \
               WHERE database = '{d}' AND name = '{t}' \
             ) \
             SELECT name, columns, unique, kind, '' AS `where` FROM ( \
               SELECT 1 AS ord, '(sorting key)' AS name, sorting_key AS columns, \
                      '' AS unique, 'how rows are ordered on disk' AS kind \
               FROM t WHERE sorting_key != '' \
               UNION ALL \
               SELECT 2, '(partition key)', partition_key, '', \
                      'which parts a query can skip whole' \
               FROM t WHERE partition_key != '' \
               UNION ALL \
               SELECT 3, name, expr, '', concat(type, ' skip index') \
               FROM system.data_skipping_indices \
               WHERE database = '{d}' AND table = '{t}' \
             ) ORDER BY ord"
        );
        self.query(&sql).await
    }

    /// Every table on the server, for the picker.
    ///
    /// One query instead of one per database, because a picker that only
    /// knows the databases you already expanded is a picker over what you
    /// already found.
    pub async fn all_tables(&self) -> Result<(Vec<(String, Relation)>, bool)> {
        let sql = format!(
            "SELECT database, name, {KIND} FROM system.tables \
             WHERE database NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema') \
               AND {NOT_INNER} \
             ORDER BY database, name"
        );
        let r = self.query(&sql).await?;
        Ok(super::qualified(r))
    }
}

/// A relation's kind in the spelling `db::Kind::parse` reads.
const KIND: &str =
    "multiIf(engine = 'View', 'view', engine = 'MaterializedView', 'mview', 'table')";

/// A materialized view without `TO` stores its rows in a hidden
/// `.inner_id.<uuid>` table, which `system.tables` lists beside it. It is
/// the view's storage, not something anyone named, so it is not offered.
const NOT_INNER: &str = "NOT startsWith(name, '.inner')";

fn decode_row(
    line: &str,
    lossy: bool,
    out: &mut QueryResult,
    budget: &mut super::Budget,
) -> Result<()> {
    if out.rows.len() >= ROW_CAP {
        out.truncated = true;
        return Ok(());
    }
    let vals: Vec<serde_json::Value> = serde_json::from_str(line)
        .map_err(|_| anyhow::anyhow!("invalid ClickHouse row {}", out.rows.len() + 1))?;
    if vals.len() != out.columns.len() {
        bail!(
            "ClickHouse row {}: expected {} cells, got {}",
            out.rows.len() + 1,
            out.columns.len(),
            vals.len()
        );
    }
    let mut cells: Vec<String> = vals.iter().map(render_cell).collect();
    if !budget.accept(&mut cells, out) {
        out.truncated = true;
        return Ok(());
    }
    if lossy {
        for (i, v) in vals.iter().enumerate() {
            if v.to_string().contains('\u{FFFD}') {
                out.mark_not_text(i);
            }
        }
    }
    let nulls = (0..vals.len()).filter(|&i| vals[i].is_null()).collect();
    out.push_row(cells, nulls);
    Ok(())
}

// Independent of the text retained after decoding and truncating cells.
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct LineBuf {
    bytes: Vec<u8>,
}

impl LineBuf {
    /// Scan only new bytes. Decode after framing since a chunk may end
    /// inside a UTF-8 character and `ClickHouse` strings can hold arbitrary bytes.
    fn lines(&mut self, chunk: &[u8]) -> impl Iterator<Item = Result<(String, bool)>> {
        chunk.split_inclusive(|&b| b == b'\n').filter_map(|part| {
            let complete = part.ends_with(b"\n");
            if self.bytes.len() + part.len() > MAX_RECORD_BYTES + usize::from(complete) {
                return Some(Err(anyhow::anyhow!("ClickHouse record exceeds 16 MiB")));
            }
            self.bytes.extend_from_slice(part);
            if !complete {
                return None;
            }
            let text = String::from_utf8_lossy(&self.bytes);
            let lossy = matches!(text, std::borrow::Cow::Owned(_));
            let line = text.into_owned();
            self.bytes.clear();
            Some(Ok((line, lossy)))
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "dev")]
    #[test]
    #[ignore = "measure one synthetic ClickHouse record in a fresh process"]
    fn wide_record_probe() -> Result<()> {
        let size = std::env::var("ADIT_PROBE_CHUNK")
            .unwrap_or_else(|_| "4096".into())
            .parse::<usize>()?;
        let unfinished = std::env::var_os("ADIT_PROBE_UNFINISHED").is_some();
        let mut row = format!("[\"{}", "泰".repeat(87_381));
        if !unfinished {
            row.push_str("\"]\n");
        }
        let mut pending = LineBuf::default();
        let mut out = QueryResult {
            columns: vec![("v".into(), "String".into())],
            ..Default::default()
        };
        let mut budget = crate::db::Budget::default();
        let start = std::time::Instant::now();
        for chunk in row.as_bytes().chunks(size) {
            for record in pending.lines(chunk) {
                let (line, lossy) = record?;
                decode_row(&line, lossy, &mut out, &mut budget)?;
            }
        }
        eprintln!(
            "chunk={size} unfinished={unfinished} elapsed={:?}",
            start.elapsed()
        );
        assert!(!out.truncated);
        if unfinished {
            assert_eq!(out.rows.len(), 0);
            assert_eq!(pending.bytes.len(), row.len());
        } else {
            assert_eq!(out.rows.len(), 1);
            assert_eq!(out.truncated_cells, [(0, 0)]);
            assert!(out.rows[0][0].starts_with(&"泰".repeat(crate::db::CELL_CAP / 3)));
        }
        Ok(())
    }

    #[cfg(feature = "dev")]
    #[test]
    #[ignore = "opt-in ClickHouse line framing fuzz test"]
    fn fuzz_clickhouse_line_framing() {
        use rand::RngExt as _;

        let corpus: &[&[u8]] = &[
            b"",
            "[\"é\",\"🦀\"]\n[\"泰\"]\n".as_bytes(),
            b"[\"\\n\",\"a\xffb\"]\n[\"partial",
            b"\n[]\n\n",
        ];
        let tokens: &[&[u8]] = &[b"\n", b"\\n", b"\"", b"[", b"]", b"\xff", "🦀".as_bytes()];
        crate::fuzz_tests::cases(|seed, rng| {
            let bytes = crate::fuzz_tests::mutate(rng, corpus, tokens);
            let expected: Vec<_> = bytes
                .split_inclusive(|&byte| byte == b'\n')
                .filter(|line| line.ends_with(b"\n"))
                .map(|line| {
                    (
                        String::from_utf8_lossy(line).into_owned(),
                        std::str::from_utf8(line).is_err(),
                    )
                })
                .collect();
            let mut buffer = LineBuf::default();
            let mut got = Vec::new();
            let mut remaining = bytes.as_slice();
            while !remaining.is_empty() {
                let width = rng.random_range(1..=remaining.len().min(12));
                let (chunk, rest) = remaining.split_at(width);
                remaining = rest;
                for line in buffer.lines(chunk) {
                    got.push(line.unwrap());
                    assert!(got.len() <= expected.len(), "seed={seed}, input={bytes:?}");
                }
            }
            assert_eq!(got, expected, "seed={seed}, input={bytes:?}");
        });
    }

    /// A line cut at every byte offset, multibyte characters included,
    /// reads back whole: the cut is the network's, never the text's.
    #[test]
    fn a_character_cut_between_chunks_reads_back_whole() {
        let text = "[\"й€😀\",\"ж\"]\n[\"x\"]\n";
        let bytes = text.as_bytes();
        for cut in 0..=bytes.len() {
            let mut buf = LineBuf::default();
            let mut got = String::new();
            for chunk in [&bytes[..cut], &bytes[cut..]] {
                for record in buf.lines(chunk) {
                    let (line, lossy) = record.unwrap();
                    assert!(
                        !lossy,
                        "cut at byte {cut} was taken for bytes that are not text"
                    );
                    got.push_str(&line);
                }
            }
            assert_eq!(got, text, "cut at byte {cut}");
        }
        // A character can span more than two chunks.
        let mut buf = LineBuf::default();
        let mut got = String::new();
        for b in bytes {
            for record in buf.lines(std::slice::from_ref(b)) {
                got.push_str(&record.unwrap().0);
            }
        }
        assert_eq!(got, text, "one byte at a time");
    }

    /// Bytes that are not UTF-8 however they are cut are replaced, as
    /// before, rather than failing the whole result.
    #[test]
    fn bytes_that_are_not_text_are_replaced_not_fatal() {
        let mut buf = LineBuf::default();
        let mut lines = buf.lines(b"[\"a\xffb\"]\n");
        assert_eq!(
            lines.next().unwrap().unwrap(),
            ("[\"a\u{FFFD}b\"]\n".to_owned(), true)
        );
        assert!(lines.next().is_none());
    }

    #[test]
    fn record_limit_excludes_newline_and_applies_before_decoding() {
        let mut buf = LineBuf::default();
        let full = vec![b'x'; MAX_RECORD_BYTES];
        assert!(buf.lines(&full).next().is_none());
        for extra in [b"x".as_slice(), b"x\n"] {
            assert!(buf.lines(extra).next().unwrap().is_err());
            assert_eq!(buf.bytes.len(), MAX_RECORD_BYTES);
        }
        let mut lines = buf.lines(b"\nnext\n");
        assert_eq!(lines.next().unwrap().unwrap().0.len(), MAX_RECORD_BYTES + 1);
        assert_eq!(lines.next().unwrap().unwrap().0, "next\n");
    }
    use super::*;

    /// The clickhouse crate parses `?` as a bind placeholder and rejects
    /// arbitrary SQL containing one. We never bind, so every `?` is literal.
    #[test]
    fn question_marks_are_escaped() {
        assert_eq!(ClickHouseDb::escape("SELECT 1"), "SELECT 1");
        assert_eq!(ClickHouseDb::escape("SELECT 'what?'"), "SELECT 'what??'");
        assert_eq!(ClickHouseDb::escape("SELECT 'huh??'"), "SELECT 'huh????'");
    }

    #[test]
    fn cells_render_null_and_strings_without_quotes() {
        assert_eq!(render_cell(&serde_json::Value::Null), "NULL");
        assert_eq!(render_cell(&serde_json::json!("a")), "a");
        assert_eq!(render_cell(&serde_json::json!(1)), "1");
        // decimals arrive as strings and must survive byte-for-byte
        assert_eq!(
            render_cell(&serde_json::json!("123456789.123456789012345678")),
            "123456789.123456789012345678"
        );
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn result_defaults_are_not_truncated_or_cancelled() {
        let r = QueryResult::default();
        assert!(!r.truncated);
        assert!(!r.cancelled);
        assert!(r.rows.is_empty(), "a zero-row result carried {:?}", r.rows);
    }
}

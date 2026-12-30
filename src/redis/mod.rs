//! Standalone Redis inspection. One authenticated socket per operation.
mod wire;

use crate::query::{self, Format, Outcome};
use adit::config::{Backend, Config, GpgBlocked};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::time::Duration;
use wire::Connection;

const HELP: &str = "\
adit redis inspect -p PROFILE --db N KEY [--offset N | --cursor N] [--count N]
adit redis scan -p PROFILE --db N --match PATTERN [--cursor N] [--count N]

Read-only JSON for standalone Redis over plain TCP. Use loopback or a tunnel.
Specify -p/--profile and --db explicitly.
Repeat -g/--group to restrict profiles. --timeout SECONDS covers the whole run (default 30).
Use --key-base64 DATA instead of KEY for binary names, or -- before a dash.
Strings return at most 4096 bytes. Resume at next_offset. Hashes use HSCAN
NOVALUES (Redis 7.4+) and return names and byte lengths only.
Scan requires redis_allow_scan = true. MATCH and --db do not isolate data.
Use a restricted ACL. COUNT (1..64, default 64) is a hint. Resume with the
returned cursor even after an empty page. Only cursor 0 ends a scan.
On overflow retry the input cursor with a smaller count. Names may repeat.";

#[derive(Debug, PartialEq, Eq)]
enum Error {
    Usage,
    Config,
    Gpg,
    Refused,
    Auth,
    Connection,
    Protocol,
    Syntax,
    Changed,
    Limit,
    Timeout,
}
type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn outcome(&self, args: &Args) -> Outcome {
        let (status, code, message) = match self {
            Self::Usage => (
                query::USAGE,
                query::USAGE_FAILURE,
                "check the Redis profile, group and options with adit redis --help",
            ),
            Self::Config => (
                query::CANNOT_CONNECT,
                query::CONFIG_FAILURE,
                "check Redis config, address and credential sources",
            ),
            Self::Gpg => (query::CANNOT_CONNECT, GpgBlocked::CODE, GpgBlocked::LEAD),
            Self::Auth => (
                query::CANNOT_CONNECT,
                "redis:auth",
                "Redis authentication failed",
            ),
            Self::Connection => (
                query::CANNOT_CONNECT,
                "redis:connection",
                "Redis connection failed or closed",
            ),
            Self::Protocol => (
                query::QUERY_FAILED,
                "redis:protocol",
                "invalid Redis response",
            ),
            Self::Limit => (
                query::QUERY_FAILED,
                "redis:limit",
                "Redis result exceeds budget, retry the same cursor with a smaller count",
            ),
            Self::Timeout => (
                query::QUERY_FAILED,
                "adit:timeout",
                "Redis deadline exceeded",
            ),
            Self::Refused | Self::Syntax | Self::Changed => (
                query::QUERY_FAILED,
                "redis:refused",
                "Redis operation refused, check profile permissions, ACL and database",
            ),
        };
        let mut out = Outcome::failed(status, code, message.into());
        if *self == Self::Limit {
            out.data = json!({
                "error": {"code": code, "message": message, "detail": null, "hint": null},
                "complete": false,
                "truncated": true,
                "cursor": args.cursor,
                "next_cursor": args.cursor,
                "count_hint": (args.count / 2).max(1)
            })
            .to_string();
        }
        out.finish(Format::Json)
    }
}

enum Operation {
    Inspect(Vec<u8>),
    Scan(String),
}

struct Args {
    op: Operation,
    profile: String,
    groups: Vec<String>,
    db: u32,
    cursor: String,
    count: u8,
    offset: u64,
    timeout: Duration,
}

fn parse(argv: &[String]) -> Option<Args> {
    let (verb, rest) = argv.split_first()?;
    let mut it = rest.iter();
    let (mut profile, mut db, mut pattern, mut key) = (None, None, None, None);
    let (mut offset, mut cursor, mut count, mut timeout) = (None, None, None, None);
    let mut groups = vec![];
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-p" | "--profile" if profile.is_none() => profile = Some(it.next()?.clone()),
            "-g" | "--group" => groups.push(it.next()?.clone()),
            "--db" if db.is_none() => db = Some(it.next()?.parse().ok()?),
            "--match" if pattern.is_none() => pattern = Some(it.next()?.clone()),
            "--offset" if offset.is_none() => offset = Some(it.next()?.parse::<u64>().ok()?),
            "--cursor" if cursor.is_none() => {
                cursor = Some(it.next()?.parse::<u64>().ok()?.to_string());
            }
            "--count" if count.is_none() => count = Some(it.next()?.parse::<u8>().ok()?),
            "--timeout" if timeout.is_none() => {
                timeout = Some(query::parse_timeout(it.next().map(String::as_str)).ok()?);
            }
            "--key-base64" if key.is_none() => key = Some(STANDARD.decode(it.next()?).ok()?),
            "--" if key.is_none() => {
                key = Some(it.next()?.as_bytes().to_vec());
                if it.next().is_some() {
                    return None;
                }
            }
            s if !s.starts_with('-') && key.is_none() => key = Some(s.as_bytes().to_vec()),
            _ => return None,
        }
    }
    let op = match (verb.as_str(), key, pattern) {
        ("inspect", Some(k), None) if offset.is_none() || (cursor.is_none() && count.is_none()) => {
            Operation::Inspect(k)
        }
        ("scan", None, Some(p)) if offset.is_none() => Operation::Scan(p),
        _ => return None,
    };
    let count = count.unwrap_or(64);
    let offset = offset.unwrap_or_default();
    if !(1..=64).contains(&count) || offset > i64::MAX as u64 - 4095 {
        return None;
    }
    Some(Args {
        op,
        profile: profile?,
        groups,
        db: db?,
        cursor: cursor.unwrap_or_else(|| "0".into()),
        count,
        offset,
        timeout: timeout.unwrap_or(adit::db::QUERY_TIMEOUT),
    })
}

fn data(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => json!(text),
        _ => json!({"base64":STANDARD.encode(bytes)}),
    }
}

async fn contents(conn: &mut Connection, key: &[u8], kind: &str, args: &Args) -> Result<Value> {
    let command: &[u8] = match kind {
        "string" => b"STRLEN",
        "hash" => b"HLEN",
        "list" => b"LLEN",
        "set" => b"SCARD",
        "zset" => b"ZCARD",
        "stream" => b"XLEN",
        _ => return Ok(json!({"length":null,"truncated":true,"unsupported":true})),
    };
    let len = u64::try_from(conn.integer(&[command, key]).await?).map_err(|_| Error::Protocol)?;
    let mut result = json!({"length":len,"truncated":false});
    match kind {
        "string" => {
            let bytes = conn.range(key, args.offset).await?;
            let next = args.offset + bytes.len() as u64;
            if next < len && bytes.is_empty() {
                return Err(Error::Changed);
            }
            result["preview"] = data(&bytes);
            result["offset"] = json!(args.offset);
            result["truncated"] = json!(next < len);
            result["next_offset"] = json!((next < len).then_some(next));
        }
        "hash" => {
            let page = conn
                .page(&[
                    b"HSCAN",
                    key,
                    args.cursor.as_bytes(),
                    b"COUNT",
                    args.count.to_string().as_bytes(),
                    b"NOVALUES",
                ])
                .await;
            if matches!(page, Err(Error::Syntax)) {
                result["fields_available"] = json!(false);
                result["truncated"] = json!(true);
                return Ok(result);
            }
            let (cursor, names) = page?;
            let mut fields = Vec::new();
            for name in names {
                let size = conn.integer(&[b"HSTRLEN", key, &name]).await?;
                if size < 0 {
                    return Err(Error::Protocol);
                }
                fields.push(json!({"name":data(&name),"length":size}));
            }
            result["fields_available"] = json!(true);
            result["fields"] = Value::Array(fields);
            result["truncated"] = json!(cursor != "0");
            result["next_cursor"] = json!(cursor);
            result["possibly_duplicate"] = json!(true);
        }
        _ => {}
    }
    Ok(result)
}

async fn inspect(conn: &mut Connection, key: &[u8], args: &Args) -> Result<Value> {
    let kind = conn.kind(key).await?;
    if kind == "none" {
        return Ok(
            json!({"state":"missing","type":null,"pttl_ms":-2,"length":null,"truncated":false}),
        );
    }
    if (args.offset != 0 && kind != "string") || (args.cursor != "0" && kind != "hash") {
        return Err(Error::Usage);
    }
    let expired =
        json!({"state":"expired","type":kind,"pttl_ms":-2,"length":null,"truncated":true});
    match conn.integer(&[b"PTTL", key]).await? {
        -2 => return Ok(expired),
        ..-2 => return Err(Error::Protocol),
        _ => {}
    }
    let observed = contents(conn, key, &kind, args).await;
    if !matches!(&observed, Ok(_) | Err(Error::Changed)) {
        return observed;
    }
    let after = conn.kind(key).await?;
    let ttl = conn.integer(&[b"PTTL", key]).await?;
    if ttl < -2 {
        return Err(Error::Protocol);
    }
    if ttl == -2 || after == "none" {
        return Ok(expired);
    }
    if kind != after || observed.is_err() {
        return Ok(
            json!({"state":"changed","type":after,"initial_type":kind,"pttl_ms":ttl,"length":null,"truncated":true}),
        );
    }
    let mut result = observed?;
    result["state"] = json!("present");
    result["type"] = json!(kind);
    result["pttl_ms"] = json!(ttl);
    Ok(result)
}

fn credentials(args: &Args) -> Result<adit::config::Resolved> {
    let cfg = Config::load_with_redis(&Config::path()).map_err(|_| Error::Config)?;
    let (cfg, _) = cfg
        .scoped(&args.groups, Some(&args.profile))
        .map_err(|_| Error::Usage)?;
    let (_, profile) = cfg.select(Some(&args.profile)).map_err(|_| Error::Usage)?;
    if profile.backend != Backend::Redis {
        return Err(Error::Usage);
    }
    if !profile.database.is_empty() {
        return Err(Error::Config);
    }
    if matches!(args.op, Operation::Scan(_)) && !profile.redis_allow_scan {
        return Err(Error::Refused);
    }
    profile.resolve().map_err(|e| {
        if e.is::<GpgBlocked>() {
            Error::Gpg
        } else {
            Error::Config
        }
    })
}

fn render(result: &Value) -> Result<String> {
    // Reserve one byte for Outcome::print's newline.
    let mut buffer = vec![0; 128 * 1024 - 1];
    let mut writer = &mut buffer[..];
    serde_json::to_writer(&mut writer, result).map_err(|_| Error::Limit)?;
    let left = writer.len();
    buffer.truncate(buffer.len() - left);
    String::from_utf8(buffer).map_err(|_| Error::Protocol)
}

async fn execute(args: std::sync::Arc<Args>) -> Result<String> {
    let request = args.clone();
    let auth = tokio::task::spawn_blocking(move || credentials(&request))
        .await
        .map_err(|_| Error::Config)??;
    let mut conn = Connection::open(&auth, args.db).await?;
    let mut result = match &args.op {
        Operation::Inspect(key) => inspect(&mut conn, key, &args).await?,
        Operation::Scan(pattern) => {
            let (cursor, keys) = conn
                .page(&[
                    b"SCAN",
                    args.cursor.as_bytes(),
                    b"MATCH",
                    pattern.as_bytes(),
                    b"COUNT",
                    args.count.to_string().as_bytes(),
                ])
                .await?;
            json!({
                "keys": keys.iter().map(|k| data(k)).collect::<Vec<_>>(),
                "cursor": cursor,
                "complete": cursor == "0",
                "truncated": false,
                "possibly_duplicate": true
            })
        }
    };
    result["profile"] = json!(args.profile);
    result["db"] = json!(args.db);
    render(&result)
}

pub(super) async fn run(input: &[String]) -> i32 {
    if matches!(input, [h] | [_, h] if h == "--help" || h == "-h") {
        println!("{HELP}");
        return query::OK;
    }
    let Some(args) = parse(input) else {
        eprintln!("adit: invalid Redis arguments\n{HELP}");
        return query::USAGE;
    };
    let args = std::sync::Arc::new(args);
    let result = tokio::time::timeout(args.timeout, execute(args.clone()))
        .await
        .unwrap_or_else(|_| {
            adit::config::end_secret_helpers();
            Err(Error::Timeout)
        });
    let out = match result {
        Ok(data) => Outcome {
            code: query::OK,
            data,
            notes: vec![],
            failure: None,
        },
        Err(e) => e.outcome(&args),
    };
    out.print(Format::Json)
}

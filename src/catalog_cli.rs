//! `adit profiles`, `adit tables`, `adit describe`: the catalog, headless.
//!
//! What `adit query` left to `psql`. An agent that wanted a profile's name,
//! a schema's tables or a table's columns had to read `config.toml` or
//! write `information_schema` queries by hand — differently for each
//! engine, which is exactly what adit's one interface over four engines is
//! supposed to spare it.
//!
//! Three small commands over code the TUI already runs, so they cannot
//! drift from it: the same listing queries the tree uses, and `describe`
//! is `s` and `S` — `Db::structure` and `Db::indexes` — called the same
//! way. The same `-g`/`-p` rules, formats and exit codes as `adit query`,
//! and always read-only: nothing here writes, so nothing here asks to.

use crate::query::{
    self, CANNOT_CONNECT, CONFIG_FAILURE, Format, NOT_FOUND, OK, Outcome, QUERY_FAILED, USAGE,
    USAGE_FAILURE,
};
use adit::config::{Backend, Config};
use adit::conn::{Registry, conn_key};
use adit::db::{Access, Db, KeyTable, Kind, QueryResult, Relation, error::whole};
use serde_json::{Value, json};
use std::sync::Arc;

pub const HELP: &str = "\
adit profiles, tables, describe — the catalog without a terminal

    adit profiles [-g GROUP]... [-f json|csv]
    adit tables   [-g GROUP]... -p PROFILE [--database D] [--schema S] [-f json|csv]
    adit describe [-g GROUP]... -p PROFILE [--database D] [--schema S] TABLE [-f json|csv]
    adit describe [-g GROUP]... -p PROFILE [--database D] [--schema S] TABLE --foreign-keys

profiles lists names, group, engine, read-only and production for SQL and
Redis. It omits URLs, users and secrets. tables lists names, kinds and read
access. tables omits entries whose names or qualifiers cannot be
read intact. Partial lists exit 0 with a warning on stderr in both formats
and truncated=true in JSON.
describe is the tree's s and S: columns, then indexes (JSON
only; CSV has room for the columns alone). TABLE may be schema.table.
--foreign-keys lists outgoing declared keys as JSON except on ClickHouse.
--database opens that database on the profile's server. For SQLite it
selects a qualifier within the profile's file. SQLite describe defaults
to main if neither the command nor the profile supplies a qualifier.
On MySQL, MariaDB and ClickHouse, describe can use the database in the
profile's connection string.

Always read-only. Exit codes as adit query: 0 ok, 1 failed, 2 could not
connect, 3 usage.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Profiles,
    Tables,
    Describe(String),
    ForeignKeys(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub command: Command,
    pub profile: Option<String>,
    pub groups: Vec<String>,
    pub database: Option<String>,
    pub schema: Option<String>,
    pub format: Format,
}

/// `(database, qualifier, relation)` rows, and whether any were omitted.
type Listing = (Vec<(String, String, Relation)>, bool);

/// `None` when the first word is not one of the three.
pub fn parse(args: &[String]) -> Option<Result<Args, String>> {
    let command = args.get(1).map(String::as_str)?;
    if !matches!(command, "profiles" | "tables" | "describe") {
        return None;
    }
    Some(parse_rest(command, &args[2..]))
}

fn parse_rest(command: &str, rest: &[String]) -> Result<Args, String> {
    let (mut profile, mut database, mut schema, mut table) = (None, None, None, None);
    let mut groups = Vec::new();
    let mut format = Format::Json;
    let mut foreign_keys = false;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or(format!("{a} needs {what}"));
        match a.as_str() {
            "-p" | "--profile" if command != "profiles" => profile = Some(value("a name")?),
            "-g" | "--group" => groups.push(value("a name")?),
            "--database" if command != "profiles" => {
                let name = value("a name")?;
                if name.is_empty() {
                    return Err("--database needs a name".into());
                }
                database = Some(name);
            }
            "--schema" if command != "profiles" => schema = Some(value("a name")?),
            "--foreign-keys" if command == "describe" => foreign_keys = true,
            "-f" | "--format" => {
                format = match value("json or csv")?.as_str() {
                    "json" => Format::Json,
                    "csv" => Format::Csv,
                    other => return Err(format!("unknown format {other:?}; json or csv")),
                };
            }
            "-h" | "--help" => return Err(HELP.to_string()),
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(crate::query::unknown_option(other, HELP));
            }
            other if command == "describe" && table.is_none() => table = Some(other.to_string()),
            other => return Err(format!("unexpected {other:?}\n\n{HELP}")),
        }
    }
    if foreign_keys && format != Format::Json {
        return Err("--foreign-keys requires JSON output".into());
    }
    let command = match command {
        "profiles" => Command::Profiles,
        "tables" => Command::Tables,
        _ => {
            let table = table.ok_or(format!("describe needs a table\n\n{HELP}"))?;
            if foreign_keys {
                Command::ForeignKeys(table)
            } else {
                Command::Describe(table)
            }
        }
    };
    if command != Command::Profiles && profile.is_none() {
        return Err(format!("give -p: which profile\n\n{HELP}"));
    }
    Ok(Args {
        command,
        profile,
        groups,
        database,
        schema,
        format,
    })
}

/// Against the user's config, printing as `adit query` does.
pub async fn run(args: Args) -> i32 {
    let format = args.format;
    let out = run_at(&Config::path(), args).await;
    out.print(format)
}

/// The same, against a config the caller supplies — for the checks.
/// The run against the config at `path`, or the `adit:config` failure
/// when it will not load — apart from `run` so a test can give it a
/// broken file and see what stdout would carry.
pub(crate) async fn run_at(path: &std::path::Path, args: Args) -> Outcome {
    let config = if args.command == Command::Profiles {
        Config::load_with_redis(path)
    } else {
        Config::load(path)
    };
    match config {
        Ok(cfg) => execute(cfg, args).await,
        Err(e) => Outcome::failed(CANNOT_CONNECT, CONFIG_FAILURE, whole(&e)).finish(args.format),
    }
}

pub async fn execute(cfg: Config, args: Args) -> Outcome {
    let format = args.format;
    outcome(cfg, args).await.finish(format)
}

async fn outcome(cfg: Config, args: Args) -> Outcome {
    let (cfg, _) = match cfg.scoped(&args.groups, args.profile.as_deref()) {
        Ok(x) => x,
        Err(e) => return Outcome::failed(USAGE, USAGE_FAILURE, whole(&e)),
    };
    if args.command == Command::Profiles {
        return profiles(&cfg, args.format);
    }
    let (name, profile) = match cfg.select(args.profile.as_deref()) {
        Ok(selected) => selected,
        Err(e) => return Outcome::failed(USAGE, USAGE_FAILURE, whole(&e)),
    };
    if matches!(args.command, Command::ForeignKeys(_)) && profile.backend == Backend::ClickHouse {
        return Outcome::failed(
            QUERY_FAILED,
            "adit:unsupported",
            "--foreign-keys is unavailable on ClickHouse".into(),
        );
    }
    let home_database = profile.database.clone();
    // For SQLite this flag is a catalog qualifier within the profile's file.
    let database = if profile.backend == Backend::Sqlite {
        None
    } else {
        args.database.as_deref()
    };
    let key = conn_key(name, database);
    // reading the catalog never needs to write, whatever the profile says
    let mut reg = Registry::new(cfg).read_only();
    if !args.groups.is_empty() {
        reg = reg.scope(args.groups.clone());
    }
    let db = match reg.acquire(&key).await {
        Ok(db) => db,
        Err(e) => return Outcome::server(CANNOT_CONNECT, &e, args.format),
    };
    let out = match &args.command {
        Command::Tables => tables(&db, &args).await,
        Command::Describe(table) | Command::ForeignKeys(table) => {
            describe(&db, &args, table, &home_database).await
        }
        Command::Profiles => unreachable!("answered above without a connection"),
    };
    db.close().await;
    out
}

/// Names and what they are, from the config alone: nothing connects, and
/// nothing that locates or unlocks a database is printed.
fn profiles(cfg: &Config, format: Format) -> Outcome {
    let reg = Registry::new(cfg.clone());
    let rows: Vec<Vec<Value>> = cfg
        .profiles
        .iter()
        .map(|(name, p)| {
            vec![
                json!(name),
                json!(p.group),
                json!(adit::config_edit::backend_name(p.backend)),
                json!(p.backend == Backend::Redis || reg.access_for(name) == Access::ReadOnly),
                json!(reg.is_production(name)),
            ]
        })
        .collect();
    let keys = ["name", "group", "backend", "read_only", "production"];
    Outcome {
        failure: None,
        code: OK,
        data: render_records("profiles", &keys, &rows, format, json!({})),
        notes: Vec::new(),
    }
}

async fn tables(db: &Arc<Db>, args: &Args) -> Outcome {
    let has_schemas = db.capabilities().has_schemas;
    if args.schema.is_some() && !has_schemas {
        return Outcome::failed(
            USAGE,
            USAGE_FAILURE,
            "this engine has no schemas; --database names where the tables are".into(),
        );
    }
    let listed: anyhow::Result<Listing> = match (&args.schema, &args.database) {
        // one level, the way the tree lists it
        (Some(schema), _) => db.tables_with_truncation(schema).await.map(|(rows, cut)| {
            (
                rows.into_iter()
                    .map(|r| (database_of(db, args), schema.clone(), r))
                    .collect(),
                cut,
            )
        }),
        (None, Some(d)) if !has_schemas => db.tables_with_truncation(d).await.map(|(rows, cut)| {
            (
                rows.into_iter()
                    .map(|r| (d.clone(), d.clone(), r))
                    .collect(),
                cut,
            )
        }),
        // everything this connection can see, the way the picker lists it
        _ => db.all_tables().await,
    };
    let (rows, truncated) = match listed {
        Ok(x) => x,
        Err(e) => return Outcome::server(QUERY_FAILED, &e, args.format),
    };
    let records: Vec<Vec<Value>> = rows
        .into_iter()
        .map(|(database, qualifier, r)| {
            let (kind, parts) = kind_of(r.kind);
            vec![
                json!(database),
                // the schema where there is one; on the two-level engines
                // the qualifier is the database again, which says nothing
                if has_schemas {
                    json!(qualifier)
                } else {
                    Value::Null
                },
                json!(r.name),
                json!(kind),
                json!(parts),
                json!(r.readable),
            ]
        })
        .collect();
    let keys = [
        "database",
        "schema",
        "name",
        "kind",
        "partitions",
        "readable",
    ];
    let mut notes = Vec::new();
    if truncated {
        notes.push("the table list is incomplete (size limit or unreadable identifier)".into());
    }
    Outcome {
        failure: None,
        code: OK,
        data: render_records(
            "tables",
            &keys,
            &records,
            args.format,
            json!({ "truncated": truncated }),
        ),
        notes,
    }
}

/// `s` and `S`: the very calls the tree makes, so this is what the TUI
/// shows, as data.
async fn describe(db: &Arc<Db>, args: &Args, table: &str, home_database: &str) -> Outcome {
    let has_schemas = db.capabilities().has_schemas;
    // `schema.table`, unless --schema said it already
    let (qualifier, table) = match (args.schema.as_deref(), table.split_once('.')) {
        (Some(s), _) => (s.to_owned(), table.to_owned()),
        (None, Some((q, t))) => (q.to_owned(), t.to_owned()),
        (None, None) if has_schemas => ("public".to_owned(), table.to_owned()),
        (None, None) => match args
            .database
            .as_deref()
            .filter(|d| !d.is_empty())
            .or(Some(home_database).filter(|d| !d.is_empty()))
            .map(str::to_owned)
            .or_else(|| match db.as_ref() {
                Db::MySql(mysql) => mysql.database(),
                Db::ClickHouse(clickhouse) => clickhouse.database().map(str::to_owned),
                Db::Sqlite(_) => Some("main".into()),
                Db::Postgres(_) => None,
            }) {
            Some(d) => (d, table.to_owned()),
            None => {
                return Outcome::failed(
                    USAGE,
                    USAGE_FAILURE,
                    "which database? give --database, or database.table".into(),
                );
            }
        },
    };
    if matches!(args.command, Command::ForeignKeys(_)) {
        return match describe_foreign_keys(db, &qualifier, &table).await {
            Ok(data) => Outcome {
                failure: None,
                code: OK,
                data,
                notes: Vec::new(),
            },
            Err(e) => Outcome::server(QUERY_FAILED, &e, args.format),
        };
    }
    let columns = match db.structure(&qualifier, &table).await {
        Ok(r) => r,
        Err(e) => return Outcome::server(QUERY_FAILED, &e, args.format),
    };
    if let Err(e) = columns.check_metadata("column") {
        return Outcome::server(QUERY_FAILED, &e, args.format);
    }
    if columns.rows.is_empty() {
        return Outcome::failed(
            QUERY_FAILED,
            NOT_FOUND,
            format!("no table {table} in {qualifier}"),
        );
    }
    if args.format == Format::Csv {
        return Outcome {
            failure: None,
            code: OK,
            data: query::render(&columns, Format::Csv),
            notes: vec!["CSV holds the columns only; -f json has the indexes too".into()],
        };
    }
    let indexes = match db.indexes(&qualifier, &table).await {
        Ok(r) => r,
        Err(e) => return Outcome::server(QUERY_FAILED, &e, args.format),
    };
    if let Err(e) = indexes.check_metadata("index") {
        return Outcome::server(QUERY_FAILED, &e, args.format);
    }
    Outcome {
        failure: None,
        code: OK,
        data: serde_json::to_string_pretty(&json!({
            "table": table,
            "qualifier": qualifier,
            "columns": objects(&columns),
            "indexes": objects(&indexes),
        }))
        .unwrap_or_default(),
        notes: Vec::new(),
    }
}

async fn describe_foreign_keys(db: &Db, qualifier: &str, table: &str) -> anyhow::Result<String> {
    let relation = |r: KeyTable| {
        let mut value = json!({"database": r.database, "table": r.table});
        if let Some(schema) = r.schema {
            value["schema"] = Value::String(schema);
        }
        value
    };
    let keys = db.foreign_keys(qualifier, table).await?;
    let foreign_keys: Vec<_> =
        keys.into_iter()
            .map(|key| {
                let columns: Vec<_> = key.columns.into_iter().map(|(source, referenced)| {
                json!({ "source": source, "referenced": referenced })
            }).collect();
                json!({
                    "name": key.name,
                    "source": relation(key.source),
                    "referenced": relation(key.referenced),
                    "columns": columns,
                })
            })
            .collect();
    Ok(serde_json::to_string_pretty(&json!({
        "qualifier": qualifier,
        "table": table,
        "foreign_keys": foreign_keys,
    }))?)
}

/// A result as one object per row, keyed by its column names, with SQL
/// NULL as JSON null.
fn objects(r: &QueryResult) -> Vec<Value> {
    query::json_rows(r)
        .into_iter()
        .map(|row| {
            Value::Object(
                r.columns
                    .iter()
                    .map(|(name, _)| name.clone())
                    .zip(row)
                    .collect(),
            )
        })
        .collect()
}

fn database_of(db: &Db, args: &Args) -> String {
    db.connected_database()
        .map(str::to_owned)
        .or_else(|| args.database.clone())
        .unwrap_or_default()
}

/// The spelling for callers: a word, and the partition count apart from
/// it rather than folded into a label.
fn kind_of(k: Kind) -> (&'static str, Option<u32>) {
    match k {
        Kind::Table => ("table", None),
        Kind::View => ("view", None),
        Kind::MaterializedView => ("materialized view", None),
        Kind::Foreign => ("foreign", None),
        Kind::Partitioned { parts } => ("partitioned", Some(parts)),
    }
}

/// Records as JSON objects under `key`, beside `extra`, or as CSV with a
/// header. Values are already JSON; CSV writes null as an empty field.
fn render_records(
    key: &str,
    keys: &[&str],
    rows: &[Vec<Value>],
    format: Format,
    extra: Value,
) -> String {
    match format {
        Format::Json => {
            let mut body = extra;
            body[key] = Value::Array(
                rows.iter()
                    .map(|r| {
                        Value::Object(
                            keys.iter()
                                .map(|k| (*k).to_string())
                                .zip(r.iter().cloned())
                                .collect(),
                        )
                    })
                    .collect(),
            );
            serde_json::to_string_pretty(&body).unwrap_or_default()
        }
        Format::Csv => {
            let text = |v: &Value| match v {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let as_result = QueryResult {
                columns: keys
                    .iter()
                    .map(|k| ((*k).to_string(), String::new()))
                    .collect(),
                rows: rows.iter().map(|r| r.iter().map(text).collect()).collect(),
                ..QueryResult::default()
            };
            query::render(&as_result, Format::Csv)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(rest: &[&str]) -> Vec<String> {
        std::iter::once("adit".to_string())
            .chain(rest.iter().map(|s| (*s).to_string()))
            .collect()
    }

    #[test]
    fn the_three_commands_parse_and_nothing_else_is_taken() {
        assert!(parse(&argv(&["query", "SELECT 1"])).is_none());
        let a = parse(&argv(&[
            "describe",
            "-p",
            "pg",
            "-g",
            "dev",
            "audit.events",
            "-f",
            "csv",
        ]))
        .expect("describe")
        .expect("valid");
        assert_eq!(a.command, Command::Describe("audit.events".into()));
        assert_eq!(
            (a.profile.as_deref(), a.groups.as_slice(), a.format),
            (Some("pg"), &["dev".to_string()][..], Format::Csv)
        );
        assert!(
            parse(&argv(&["tables"])).expect("tables").is_err(),
            "tables without -p"
        );
        assert!(
            parse(&argv(&["tables", "-p", "pg", "--database", ""]))
                .unwrap()
                .is_err()
        );
        assert!(
            parse(&argv(&["profiles"])).expect("profiles").is_ok(),
            "profiles needs no -p"
        );
    }

    #[test]
    fn profiles_accepts_only_groups_and_format() {
        for flag in ["-p", "--profile", "--database", "--schema"] {
            assert!(parse_rest("profiles", &[flag.into(), "missing".into()]).is_err());
        }
        let args = run_args(&["profiles", "-g", "a", "--group", "b", "-f", "csv"]);
        assert_eq!(args.groups, ["a", "b"]);
        assert_eq!(args.format, Format::Csv);
    }

    #[test]
    fn foreign_keys_are_an_explicit_json_describe_mode() {
        let a = run_args(&["describe", "-p", "mysql", "--foreign-keys", "db.child"]);
        assert_eq!(a.command, Command::ForeignKeys("db.child".into()));
        for args in [
            &[
                "describe",
                "-p",
                "mysql",
                "child",
                "--foreign-keys",
                "-f",
                "csv",
            ][..],
            &["tables", "-p", "mysql", "--foreign-keys"][..],
        ] {
            assert!(parse(&argv(args)).unwrap().is_err());
        }
    }

    /// Names, never what locates or unlocks a database.
    #[test]
    fn profiles_print_no_url_user_or_secret() {
        let cfg: Config = toml::from_str(
            r#"
            [profiles.live]
            backend = "postgres"
            url = "postgres://reader:hunter2@db.internal:5432/app"
            user = "reader"
            password_command = "pass show db/live"
            group = "prod"
            "#,
        )
        .expect("parse");
        let out = profiles(&cfg, Format::Json);
        for leak in ["hunter2", "reader", "db.internal", "pass show", "5432"] {
            assert!(
                !out.data.contains(leak),
                "{leak} reached the output:\n{}",
                out.data
            );
        }
        let v: Value = serde_json::from_str(&out.data).expect("json");
        assert_eq!(v["profiles"][0]["name"], "live");
        assert_eq!(v["profiles"][0]["group"], "prod");
        assert_eq!(v["profiles"][0]["backend"], "postgres");
    }

    /// SQLite is the fourth engine and not in `--query-check`, so all three
    /// commands run against a real file here.
    #[tokio::test]
    async fn sqlite_through_all_three() {
        let dir = std::env::temp_dir().join(format!("adit-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("c.db");
        std::fs::File::create(&path).expect("create");
        {
            let db = Db::sqlite(&path.to_string_lossy(), Access::ReadWrite)
                .await
                .expect("open");
            for s in [
                "CREATE TABLE orders (id INTEGER PRIMARY KEY, \
                 is_large INTEGER GENERATED ALWAYS AS (id >= 10) VIRTUAL, \
                 note TEXT, note_length INTEGER GENERATED ALWAYS AS (length(note)) STORED)",
                "CREATE VIEW recent AS SELECT id FROM orders",
                "CREATE INDEX orders_note ON orders (note)",
            ] {
                db.query(s).await.expect("setup");
            }
            db.close().await;
        }
        let cfg: Config = toml::from_str(&format!(
            "[profiles.lite]\nbackend = \"sqlite\"\nurl = \"{}\"\n",
            path.display()
        ))
        .expect("parse");
        let run = |cmd: Command, database: Option<&str>| {
            execute(
                cfg.clone(),
                Args {
                    command: cmd,
                    profile: Some("lite".into()),
                    groups: Vec::new(),
                    database: database.map(str::to_owned),
                    schema: None,
                    format: Format::Json,
                },
            )
        };

        let out = run(Command::Tables, Some("main")).await;
        assert_eq!(out.code, OK, "{:?}", out.notes);
        let v: Value = serde_json::from_str(&out.data).expect("json");
        let kinds: Vec<(String, String)> = v["tables"]
            .as_array()
            .expect("tables")
            .iter()
            .map(|t| {
                (
                    t["name"].as_str().unwrap_or("").into(),
                    t["kind"].as_str().unwrap_or("").into(),
                )
            })
            .collect();
        assert!(
            kinds.contains(&("orders".into(), "table".into())),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&("recent".into(), "view".into())),
            "{kinds:?}"
        );

        for (table, database) in [
            ("orders", None),
            ("orders", Some("main")),
            ("main.orders", None),
        ] {
            let out = run(Command::Describe(table.into()), database).await;
            assert_eq!(out.code, OK, "{:?}", out.notes);
            let v: Value = serde_json::from_str(&out.data).expect("json");
            assert_eq!(v["qualifier"], "main");
            let column_names: Vec<_> = v["columns"]
                .as_array()
                .expect("columns")
                .iter()
                .map(|c| c["name"].as_str().expect("column name"))
                .collect();
            assert_eq!(column_names, ["id", "is_large", "note", "note_length"]);
            assert!(
                v["indexes"]
                    .as_array()
                    .is_some_and(|i| i.iter().any(|x| x["name"] == "orders_note")),
                "{}",
                v["indexes"]
            );
        }

        let out = run(Command::Describe("missing".into()), None).await;
        assert_eq!(
            out.code, QUERY_FAILED,
            "a missing table must fail, not print nothing"
        );
        assert_eq!(error_code(&out).as_deref(), Some(NOT_FOUND));
        let out = run(Command::ForeignKeys("orders".into()), None).await;
        assert_eq!(out.code, OK);
        assert_eq!(
            serde_json::from_str::<Value>(&out.data).unwrap()["foreign_keys"],
            json!([])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn run_args(rest: &[&str]) -> Args {
        parse(&argv(rest))
            .expect("a catalog command")
            .expect("valid")
    }

    fn error_code(out: &Outcome) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(&out.data).ok()?;
        v["error"]["code"].as_str().map(str::to_owned)
    }

    /// A SQLite profile, `lite`, on a file with one table.
    async fn lite(tag: &str) -> (Config, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("adit-cat-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("l.db");
        std::fs::File::create(&path).expect("create");
        let db = adit::db::Db::sqlite(&path.to_string_lossy(), adit::db::Access::ReadWrite)
            .await
            .expect("open");
        db.query("CREATE TABLE t (a INTEGER)")
            .await
            .expect("create table");
        db.close().await;
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "lite".into(),
            adit::config::Profile {
                backend: adit::config::Backend::Sqlite,
                url: path.to_string_lossy().into_owned(),
                ..adit::config::Profile::default()
            },
        );
        (cfg, dir)
    }

    #[tokio::test]
    async fn sqlite_foreign_keys_keep_identity_and_resolve_implicit_pairs() -> anyhow::Result<()> {
        let (mut cfg, dir) = lite("fk").await;
        let db = Db::sqlite(&dir.join("l.db").to_string_lossy(), Access::ReadWrite).await?;
        for ddl in [
            "CREATE TABLE p (a UNIQUE, z UNIQUE, PRIMARY KEY (z, a))",
            "CREATE TABLE [kid's] (b REFERENCES p(a), c REFERENCES p(z), d PRIMARY KEY, e REFERENCES [kid's](d), FOREIGN KEY(c, b) REFERENCES p)",
            "CREATE TABLE broken (x REFERENCES p)",
        ] {
            db.query(ddl).await?;
        }
        db.close().await;
        let fk = |table| run_args(&["describe", "-p", "lite", "--foreign-keys", table]);
        let out = execute(cfg.clone(), fk("kid's")).await;
        assert_eq!(out.code, OK, "{:?}", out.notes);
        let doc: Value = serde_json::from_str(&out.data)?;
        let keys = doc["foreign_keys"].as_array().unwrap();
        assert_eq!(keys.len(), 4);
        for key in keys {
            assert_eq!(key["source"], json!({"database": "main", "table": "kid's"}));
            assert!(key["name"].as_str().unwrap().starts_with("sqlite:"));
        }
        assert!(keys.iter().any(|k| k["columns"]
            == json!([
                {"source":"c","referenced":"z"}, {"source":"b","referenced":"a"}
            ])));
        assert!(keys.iter().any(|k| k["referenced"] == k["source"]));
        let broken = execute(cfg.clone(), fk("broken")).await;
        assert_eq!(broken.code, QUERY_FAILED);
        assert!(broken.notes.join(" ").contains("incomplete"));
        cfg.profiles.get_mut("lite").unwrap().backend = Backend::ClickHouse;
        let out = execute(cfg, fk("t")).await;
        assert_eq!(error_code(&out).as_deref(), Some("adit:unsupported"));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn describe_refuses_only_incomplete_fields_it_would_emit() -> anyhow::Result<()> {
        use adit::db::{CELL_CAP, ELIDED};
        let (cfg, dir) = lite("metadata").await;
        let db = Db::sqlite(&dir.join("l.db").to_string_lossy(), Access::ReadWrite).await?;
        let exact = "a".repeat(CELL_CAP - 2);
        db.query(&format!(
            "CREATE TABLE fits (a TEXT DEFAULT '{exact}', b TEXT DEFAULT '{ELIDED}')"
        ))
        .await?;
        db.query(&format!("CREATE TABLE big (a TEXT DEFAULT '{exact}a')"))
            .await?;
        db.query(&format!("CREATE INDEX partial ON t(a) WHERE a = '{exact}'"))
            .await?;
        db.close().await;
        for format in ["json", "csv"] {
            for table in ["fits", "big", "t"] {
                let args = run_args(&["describe", "-p", "lite", "-f", format, table]);
                let out = execute(cfg.clone(), args).await;
                if table == "big" || (table == "t" && format == "json") {
                    assert_eq!(out.code, QUERY_FAILED);
                    assert!(out.notes.join(" ").contains("metadata is incomplete"));
                    assert!(!out.data.contains(&exact));
                } else {
                    assert_eq!(out.code, OK);
                    if table == "fits" {
                        assert!(out.data.contains(&exact) && out.data.contains(ELIDED));
                    }
                }
            }
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_catalog_omits_damaged_names_in_both_formats() -> anyhow::Result<()> {
        use adit::db::{CELL_CAP, ELIDED};

        let (cfg, dir) = lite("names").await;
        let db = Db::sqlite(&dir.join("l.db").to_string_lossy(), Access::ReadWrite).await?;
        let exact = "x".repeat(CELL_CAP);
        for name in [
            exact.clone(),
            ELIDED.to_owned(),
            format!("{exact}xA"),
            format!("{exact}xB"),
        ] {
            db.query(&format!("CREATE VIEW \"{name}\" AS SELECT 42"))
                .await?;
        }
        db.close().await;
        for database in [None, Some("main".into())] {
            let mut args = run_args(&["tables", "-p", "lite"]);
            args.database = database;
            let json = execute(cfg.clone(), args.clone()).await;
            args.format = Format::Csv;
            let csv = execute(cfg.clone(), args).await;
            assert_eq!((json.code, csv.code), (OK, OK));
            let data: Value = serde_json::from_str(&json.data)?;
            assert_eq!(data["truncated"], true);
            let names: Vec<_> = data["tables"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, ["t", &exact, ELIDED]);
            assert_eq!(csv.data.lines().count(), 4);
            assert!(csv.data.contains(&format!(",{exact},")));
            assert!(csv.data.contains(&format!(",{ELIDED},")));
            assert_eq!(csv.notes, json.notes);
            assert!(json.notes.join(" ").contains("incomplete"));
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_catalog_marks_only_lists_with_omitted_rows() -> anyhow::Result<()> {
        use adit::db::ROW_CAP;
        use sqlx::sqlite::SqliteConnectOptions;
        use sqlx::{AssertSqlSafe, ConnectOptions, Connection};
        use std::fmt::Write;

        let (cfg, dir) = lite("cap").await;
        let mut conn = SqliteConnectOptions::new()
            .filename(dir.join("l.db"))
            .connect()
            .await?;
        let checked = async {
            let mut ddl = String::from("BEGIN;\n");
            for i in 1..ROW_CAP {
                writeln!(&mut ddl, "CREATE VIEW v_{i} AS SELECT 1;")?;
            }
            ddl.push_str("COMMIT;");
            sqlx::raw_sql(AssertSqlSafe(ddl)).execute(&mut conn).await?;

            for cut in [false, true] {
                if cut {
                    sqlx::raw_sql("CREATE VIEW z_extra AS SELECT 1")
                        .execute(&mut conn)
                        .await?;
                }
                for database in [None, Some("main".into())] {
                    let mut args = run_args(&["tables", "-p", "lite"]);
                    args.database = database;
                    let json = execute(cfg.clone(), args.clone()).await;
                    args.format = Format::Csv;
                    let csv = execute(cfg.clone(), args).await;
                    let data: Value = serde_json::from_str(&json.data)?;
                    assert_eq!((json.code, csv.code), (OK, OK));
                    assert_eq!(data["tables"].as_array().map(Vec::len), Some(ROW_CAP));
                    assert_eq!(data["truncated"], cut);
                    assert_eq!(csv.data.lines().count(), ROW_CAP + 1);
                    assert_eq!(csv.notes, json.notes);
                    assert_eq!(
                        csv.notes.iter().any(|note| note.contains("incomplete")),
                        cut
                    );
                }
            }
            anyhow::Ok(())
        }
        .await;
        conn.close().await?;
        std::fs::remove_dir_all(dir)?;
        checked
    }

    /// The catalog commands write the error object too: `describe` of a
    /// table that is not there, and a group that does not exist.
    #[tokio::test]
    async fn a_catalog_failure_is_an_error_object_under_json() {
        let (cfg, dir) = lite("fail").await;
        let missing = execute(
            cfg.clone(),
            run_args(&["describe", "-p", "lite", "main.nope"]),
        )
        .await;
        let there = execute(cfg.clone(), run_args(&["describe", "-p", "lite", "main.t"])).await;
        let group = execute(cfg, run_args(&["tables", "-g", "nope", "-p", "lite"])).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(there.code, OK, "the control table: {:?}", there.notes);
        assert_eq!(missing.code, QUERY_FAILED, "{:?}", missing.notes);
        assert_eq!(
            error_code(&missing).as_deref(),
            Some(NOT_FOUND),
            "{}",
            missing.data
        );
        assert_eq!(group.code, USAGE, "{:?}", group.notes);
        assert_eq!(
            error_code(&group).as_deref(),
            Some(USAGE_FAILURE),
            "{}",
            group.data
        );
    }

    /// And a config that will not load, through the real path.
    #[tokio::test]
    async fn a_broken_config_is_an_error_object_under_json() {
        let dir = std::env::temp_dir().join(format!("adit-cat-badcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[profiles.x\n").expect("write");
        let out = run_at(&path, run_args(&["profiles"])).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.code, CANNOT_CONNECT);
        assert_eq!(
            error_code(&out).as_deref(),
            Some(CONFIG_FAILURE),
            "{}",
            out.data
        );
    }
}

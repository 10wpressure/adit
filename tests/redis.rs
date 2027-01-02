//! Process-level wire tests use loopback and synthetic credentials only.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use serde_json::{Value, json};
use std::{
    fs,
    io::{Read as _, Write as _},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    fn new(port: u16) -> Self {
        let dir = common::fixture(&format!("redis-{:?}", std::thread::current().id())).unwrap();
        fs::write(
            dir.join("adit/config.toml"),
            format!(
                r#"
default_access = "read-write"
[profiles.cache]
backend = "redis"
group = "demo"
url = "redis://127.0.0.1:{port}"
user = "reader"
password_command = "printf secret-fixture"
redis_allow_scan = true
[profiles.limited]
backend = "redis"
user = "reader"
url = "redis://127.0.0.1:{port}"
password_command = "touch called; printf secret-fixture"
"#
            ),
        )
        .unwrap();
        Self(dir)
    }
}

fn check(output: &Output, code: i32) -> Value {
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "{err}");
    assert!(output.stdout.len() <= 128 * 1024);
    for secret in [
        "secret-fixture",
        "private-key",
        "private-value",
        "127.0.0.1",
    ] {
        assert!(!err.contains(secret));
        if code != 0 {
            assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
        }
    }
    serde_json::from_slice(&output.stdout).unwrap()
}

const INSPECT: &[&str] = &["inspect", "private-key"];
const SCAN: &[&str] = &["scan", "--match", "*", "--cursor", "42"];
const TYPE: &str = "TYPE private-key";
const TTL: &str = "PTTL private-key";

fn exchange(args: &[&str], steps: &[(&str, &[u8])], code: i32) -> Value {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(listener.local_addr().unwrap().port());
    let mut child = Command::new(env!("CARGO_BIN_EXE_adit"))
        .env("XDG_CONFIG_HOME", &fixture.0)
        .arg("redis")
        .args(args)
        .args(["-p", "cache", "-g", "demo", "--db", "1", "--timeout", "2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(6);
    let mut socket = loop {
        if let Ok((stream, _)) = listener.accept() {
            break stream;
        }
        assert!(
            Instant::now() < until && child.try_wait().unwrap().is_none(),
            "CLI did not connect: {args:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let handshake = [
        ("AUTH reader secret-fixture", b"+OK\r\n".as_slice()),
        ("SELECT 1", b"+OK\r\n"),
    ];
    for &(command, reply) in handshake.iter().chain(steps) {
        let words = command.split_whitespace();
        let mut wire = format!("*{}\r\n", words.clone().count()).into_bytes();
        for word in words {
            wire.push(b'$');
            wire.extend_from_slice(format!("{}\r\n{word}\r\n", word.len()).as_bytes());
        }
        let mut request = vec![0; wire.len()];
        socket.read_exact(&mut request).unwrap();
        assert_eq!(request, wire);
        socket.write_all(reply).unwrap();
    }
    if code == 130 {
        use rustix::process::{Pid, Signal, kill_process};
        kill_process(
            Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap(),
            Signal::INT,
        )
        .unwrap();
    }
    // No fallback, extra reads or reconnect after cancellation or overflow.
    assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    let out = child.wait_with_output().unwrap();
    assert!(listener.accept().is_err());
    if code == 130 {
        assert_eq!(out.status.code(), Some(130));
        assert_eq!(out.stdout, b"");
        return Value::Null;
    }
    check(&out, code)
}

#[test]
fn scope_and_permissions_are_checked_before_credentials() {
    let f = Fixture::new(1);
    let result = check(&common::run(&f.0, &["profiles", "-g", "demo"]).unwrap(), 0);
    assert_eq!(result["profiles"][0]["backend"], "redis");
    let sql = adit::config::Config::load(&f.0.join("adit/config.toml")).unwrap();
    assert!(sql.profiles.is_empty(), "Redis appeared as an SQL target");
    assert_eq!(result["profiles"][0]["read_only"], true);
    for (args, status) in [
        (
            &[
                "redis", "scan", "-p", "limited", "--db", "0", "--match", "*",
            ][..],
            1,
        ),
        (
            &[
                "redis",
                "inspect",
                "-p",
                "limited",
                "--db",
                "0",
                "-g",
                "demo",
                "private-key",
            ],
            3,
        ),
        (&["query", "-p", "limited", "select 1"], 3),
    ] {
        check(&common::run(&f.0, args).unwrap(), status);
    }
    for args in [
        &["redis", "inspect", "-p", "limited", "private-key"][..],
        &[
            "redis",
            "SET",
            "-p",
            "limited",
            "--db",
            "0",
            "private-key",
            "v",
        ],
        &[
            "redis",
            "inspect",
            "-p",
            "limited",
            "--db",
            "0",
            "--allow-writes",
            "private-key",
        ],
    ] {
        let out = common::run(&f.0, args).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-key"));
    }
    assert!(!f.0.join("called").exists());
}

#[test]
fn races_discard_the_preview() {
    let mut steps: Vec<(&str, &[u8])> = vec![
        (TYPE, b"+string\r\n"),
        (TTL, b":1\r\n"),
        ("STRLEN private-key", b":13\r\n"),
        ("GETRANGE private-key 0 4095", b"$13\r\nprivate-value\r\n"),
        (TYPE, b"+none\r\n"),
        (TTL, b":-2\r\n"),
    ];
    let expired = exchange(INSPECT, &steps, 0);
    assert_eq!(expired["state"], "expired");
    assert!(expired.get("preview").is_none());
    steps[4].1 = b"+hash\r\n";
    steps[5].1 = b":-1\r\n";
    for reply in [
        b"$13\r\nprivate-value\r\n".as_slice(),
        b"-WRONGTYPE private-key\r\n",
    ] {
        steps[3].1 = reply;
        let changed = exchange(INSPECT, &steps, 0);
        assert_eq!(changed["state"], "changed");
        assert!(changed.get("preview").is_none());
    }
}

#[test]
fn scan_preserves_the_cursor_and_never_fetches_values() {
    let command = "SCAN 42 MATCH * COUNT 64";
    let empty = exchange(
        SCAN,
        &[(command, b"*2\r\n$20\r\n18446744073709551615\r\n*0\r\n")],
        0,
    );
    assert_eq!(empty["cursor"], u64::MAX.to_string());
    assert_eq!(empty["complete"], false);
    let escaped = format!(
        "*2\r\n$1\r\n0\r\n*1\r\n$30000\r\n{}\r\n",
        "\u{1}".repeat(30000)
    );
    // Each bulk is legal on its own. The aggregate exhausts the wire budget.
    let combined = format!(
        "*2\r\n$1\r\n0\r\n*2\r\n$33000\r\n{}\r\n$33000\r\n",
        "x".repeat(33_000)
    )
    .into_bytes();
    for reply in [
        b"*2\r\n$1\r\n0\r\n*1\r\n$900000000\r\n".as_slice(),
        b"*2\r\n$1\r\n0\r\n*900000000\r\n",
        escaped.as_bytes(),
        &combined,
    ] {
        let limited = exchange(SCAN, &[(command, reply)], 1);
        assert_eq!(limited["cursor"], "42");
        assert_eq!(limited["count_hint"], 32);
        assert_eq!(limited["complete"], false);
        assert!(limited.get("keys").is_none());
    }
    let done = exchange(
        &["scan", "--cursor", "42", "--match", "*", "--count", "32"],
        &[(
            "SCAN 42 MATCH * COUNT 32",
            b"*2\r\n$1\r\n0\r\n*3\r\n$1\r\na\r\n$1\r\na\r\n$1\r\n\xff\r\n",
        )],
        0,
    );
    assert_eq!(done["keys"], json!(["a",{"base64":"/w=="}]));
    assert_eq!(done["complete"], true);
    assert_eq!(done["possibly_duplicate"], true);
}

#[test]
fn no_unbounded_hash_fallback() {
    let observed = exchange(
        INSPECT,
        &[
            (TYPE, b"+hash\r\n"),
            (TTL, b":-1\r\n"),
            ("HLEN private-key", b":1\r\n"),
            (
                "HSCAN private-key 0 COUNT 64 NOVALUES",
                b"-ERR syntax error\r\n",
            ),
            (TYPE, b"+hash\r\n"),
            (TTL, b":-1\r\n"),
        ],
        0,
    );
    assert_eq!(observed["fields_available"], false);
    assert_eq!(observed["length"], 1);
    assert_eq!(observed["truncated"], true);
}

#[test]
fn deadline_interrupt_and_errors_close_the_socket() {
    exchange(INSPECT, &[(TYPE, b"")], 130);
    assert_eq!(
        exchange(INSPECT, &[(TYPE, b"")], 1)["error"]["code"],
        "adit:timeout"
    );
    exchange(
        INSPECT,
        &[(
            TYPE,
            b"-NOPERM private-key secret-fixture private-value\r\n",
        )],
        1,
    );
    exchange(INSPECT, &[(TYPE, b"*1\r\n")], 1);
    exchange(
        INSPECT,
        &[
            (TYPE, b"+string\r\n"),
            (TTL, b":-1\r\n"),
            ("STRLEN private-key", b":0\r\n"),
            ("GETRANGE private-key 0 4095", b"$4097\r\n"),
        ],
        1,
    );
}

struct Server(String);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
    }
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

impl Server {
    fn cli(&self, reader: bool, args: &[&str]) -> String {
        let (auth, user) = if reader {
            ("REDISCLI_AUTH=secret-fixture", "reader")
        } else {
            ("REDISCLI_AUTH=fixture-owner", "default")
        };
        docker(
            &[
                &[
                    "exec",
                    "-e",
                    auth,
                    &self.0,
                    "redis-cli",
                    "--raw",
                    "--user",
                    user,
                ][..],
                args,
            ]
            .concat(),
        )
    }
    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ping = Command::new("docker")
                .args([
                    "exec",
                    "-e",
                    "REDISCLI_AUTH=fixture-owner",
                    &self.0,
                    "redis-cli",
                    "-t",
                    "1",
                    "PING",
                ])
                .output()
                .unwrap();
            if ping.status.success() && ping.stdout.starts_with(b"PONG") {
                break;
            }
            assert!(Instant::now() < deadline, "Redis did not become ready");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    fn prepare(&self) {
        let owner = |args: &[&str]| self.cli(false, args);
        assert_eq!(
            owner(&[
                "ACL",
                "SETUSER",
                "reader",
                "reset",
                "on",
                ">secret-fixture",
                "~prefix:*",
                "+select",
                "+type",
                "+pttl",
                "+strlen",
                "+getrange",
                "+hlen",
                "+hscan",
                "+hstrlen",
                "+scan"
            ]),
            "OK"
        );
        assert_eq!(
            owner(&[
                "MSET",
                "prefix:empty",
                "",
                "prefix:greeting",
                "hello",
                "outside",
                "private-value"
            ]),
            "OK"
        );
        assert_eq!(owner(&["HSET", "prefix:hash", "a", "hello", "b", ""]), "2");
        assert_eq!(
            owner(&["SETRANGE", "prefix:large", "1048575", "x"]),
            "1048576"
        );
        assert_eq!(owner(&["-n", "1", "SET", "prefix:greeting", "other"]), "OK");
        for denied in [
            &["GET", "prefix:greeting"][..],
            &["SET", "prefix:greeting", "bad"],
            &["GETRANGE", "outside", "0", "4"],
            &["KEYS", "*"],
            &["HGET", "prefix:hash", "a"],
        ] {
            assert!(self.cli(true, denied).contains("NOPERM"));
        }
        assert_eq!(owner(&["GET", "prefix:greeting"]), "hello");
        // Key ACLs cannot protect names in SCAN.
        assert!(
            self.cli(true, &["SCAN", "0", "COUNT", "64"])
                .contains("outside")
        );
    }
}

#[test]
#[ignore = "starts a disposable loopback-only Docker container"]
fn standalone_redis_acl() {
    let server = Server(docker(&[
        "run",
        "--rm",
        "-d",
        "-p",
        "127.0.0.1::6379",
        "redis:7.4-alpine",
        "redis-server",
        "--databases",
        "2",
        "--requirepass",
        "fixture-owner",
        "--save",
        "",
    ]));
    let address = docker(&["port", &server.0, "6379/tcp"]);
    let fixture = Fixture::new(address.strip_prefix("127.0.0.1:").unwrap().parse().unwrap());
    server.wait_ready();
    server.prepare();
    let run = |args: &[&str], status| {
        check(
            &common::run(
                &fixture.0,
                &[&["redis"][..], args, &["-p", "cache"]].concat(),
            )
            .unwrap(),
            status,
        )
    };
    let inspect = |key: &str| run(&["inspect", "--db", "0", key], 0);
    assert_eq!(inspect("prefix:absent")["state"], "missing");
    let empty = inspect("prefix:empty");
    assert_eq!(empty["preview"], "");
    assert_eq!(empty["pttl_ms"], -1);
    assert_eq!(inspect("prefix:greeting")["preview"], "hello");
    assert_eq!(
        run(&["inspect", "--db", "1", "prefix:greeting"], 0)["preview"],
        "other"
    );
    let large = inspect("prefix:large");
    assert_eq!(large["length"], 1_048_576);
    assert_eq!(large["next_offset"], 4096);
    assert_eq!(large["truncated"], true);
    assert_eq!(
        run(
            &[
                "inspect",
                "--db",
                "0",
                "--key-base64",
                "cHJlZml4OmdyZWV0aW5n"
            ],
            0
        )["preview"],
        "hello"
    );
    assert_eq!(
        run(
            &[
                "inspect",
                "--db",
                "0",
                "--offset",
                "1048575",
                "prefix:large"
            ],
            0
        )["preview"],
        "x"
    );
    let hash = inspect("prefix:hash");
    assert_eq!(hash["fields"].as_array().unwrap().len(), 2);
    assert!(
        hash["fields"]
            .as_array()
            .unwrap()
            .contains(&json!({"name":"a","length":5}))
    );
    let page = run(
        &["scan", "--db", "0", "--match", "prefix:*", "--cursor", "0"],
        0,
    );
    assert_eq!(page["keys"].as_array().unwrap().len(), 4);
    assert_eq!(page["cursor"], "0");
    run(&["inspect", "--db", "2", "prefix:greeting"], 1);
    run(&["inspect", "--db", "0", "outside"], 1);
    assert_eq!(
        server.cli(false, &["ACL", "SETUSER", "reader", "off"]),
        "OK"
    );
    assert_eq!(
        run(&["inspect", "--db", "0", "prefix:empty"], 2)["error"]["code"],
        "redis:auth"
    );
}

#[test]
fn binary_preview_and_hash_field_are_lossless() {
    let binary = exchange(
        INSPECT,
        &[
            (TYPE, b"+string\r\n"),
            (TTL, b":1000\r\n"),
            ("STRLEN private-key", b":4\r\n"),
            ("GETRANGE private-key 0 4095", b"$4\r\na\0\xffb\r\n"),
            (TYPE, b"+string\r\n"),
            (TTL, b":950\r\n"),
        ],
        0,
    );
    assert_eq!(binary["preview"], json!({"base64":"YQD/Yg=="}));
    assert_eq!(binary["pttl_ms"], 950);
    let hash = exchange(
        INSPECT,
        &[
            (TYPE, b"+hash\r\n"),
            (TTL, b":-1\r\n"),
            ("HLEN private-key", b":2\r\n"),
            (
                "HSCAN private-key 0 COUNT 64 NOVALUES",
                b"*2\r\n$1\r\n7\r\n*1\r\n$2\r\na\0\r\n",
            ),
            ("HSTRLEN private-key a\0", b":1048576\r\n"),
            (TYPE, b"+hash\r\n"),
            (TTL, b":-1\r\n"),
        ],
        0,
    );
    assert_eq!(
        hash["fields"],
        json!([{"name":{"base64":"YQA="},"length":1_048_576}])
    );
    assert_eq!(hash["next_cursor"], "7");
    assert_eq!(hash["truncated"], true);
}

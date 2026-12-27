//! An interrupted adit takes its secret helper with it: `adit query`, and
//! the TUI while it opens its first connection, before the terminal is raw.
//!
//! The helper runs in a process group of its own, so the deadline can end
//! everything it started; the terminal's `^C` reaches adit's group and not
//! that one. If adit died there, a helper hanging on a prompt nobody would
//! answer ran on alone until it gave up by itself.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, test_kill_process_group};

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A config with one profile whose password helper writes its process
/// group to `marker` and then hangs.
fn config_in(dir: &Path, marker: &Path) {
    let conf = dir.join("adit");
    std::fs::create_dir_all(&conf).expect("config dir");
    let path = conf.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "[profiles.hang]\n\
             backend = \"postgres\"\n\
             url = \"postgres://adit@127.0.0.1:1/adit_dev\"\n\
             password_command = \"echo $$ > {}; sleep 300\"\n",
            marker.display()
        ),
    )
    .expect("config");

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("mode");
}

#[test]
fn an_interrupted_adit_ends_its_secret_helper() {
    let runs: [&[&str]; 2] = [&["query", "-p", "hang", "SELECT 1"], &["-p", "hang"]];
    for (args, signal) in runs
        .into_iter()
        .flat_map(|a| [Signal::INT, Signal::TERM, Signal::HUP].map(|s| (a, s)))
    {
        let dir = std::env::temp_dir().join(format!(
            "adit-interrupt-{}-{}-{}",
            std::process::id(),
            args.len(),
            signal.as_raw()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let marker = dir.join("helper.pgid");
        config_in(&dir, &marker);

        let mut adit = Command::new(env!("CARGO_BIN_EXE_adit"))
            .args(args)
            .env("XDG_CONFIG_HOME", &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("adit");

        wait_for("the helper to start", || {
            std::fs::read_to_string(&marker).is_ok_and(|s| s.ends_with('\n'))
        });
        let pgid: i32 = std::fs::read_to_string(&marker)
            .expect("marker")
            .trim()
            .parse()
            .expect("a pid");
        let group = Pid::from_raw(pgid).expect("not zero");

        let adit_pid = Pid::from_raw(i32::try_from(adit.id()).expect("a pid")).expect("not zero");
        kill_process(adit_pid, signal).expect("signal adit");
        let status = adit.wait().expect("adit exits");
        // and says which signal, as a shell would
        assert_eq!(
            status.code(),
            Some(128 + signal.as_raw()),
            "{args:?} {signal:?}"
        );

        // gone, or what is left is the zombie of a shell nobody reaped yet:
        // either way nothing in the group is still running
        let ended = Instant::now() + Duration::from_secs(5);
        let mut alive = test_kill_process_group(group).is_ok();
        while alive && Instant::now() < ended {
            std::thread::sleep(Duration::from_millis(20));
            alive = test_kill_process_group(group).is_ok() && running_in(pgid);
        }
        if alive {
            let _ = rustix::process::kill_process_group(group, Signal::KILL);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !alive,
            "{args:?} {signal:?}: adit exited ({status}) and left its helper's group {pgid} running"
        );
    }
}

/// Whether any process in group `pgid` is still running rather than a
/// zombie waiting for a parent.
fn running_in(pgid: i32) -> bool {
    let out = Command::new("ps")
        .args(["-A", "-o", "pgid=,stat="])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout).lines().any(|l| {
        let mut f = l.split_whitespace();
        f.next().and_then(|p| p.parse::<i32>().ok()) == Some(pgid)
            && f.next().is_some_and(|s| !s.starts_with('Z'))
    })
}

/// Wait up to five seconds for `child` to exit; kill it and fail if it
/// does not, so a test of an exit cannot hang the suite.
fn exits(child: &mut std::process::Child, what: &str) -> std::process::ExitStatus {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().expect("wait") {
            return status;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what}: adit was still running five seconds after the signal");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `--file -` read stdin on the task that also waited for the signal, so
/// while the pipe stayed open, `^C` ended nothing.
#[test]
fn a_query_waiting_on_stdin_still_ends_on_a_signal() {
    use std::io::Write;

    let dir = std::env::temp_dir().join(format!("adit-stdin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    config_in(&dir, &dir.join("unused"));

    // Only the child reads. Once the byte is gone it has entered read_to_string
    // with signal handling installed. Keep the writer open so it still needs EOF.
    let (reader, mut writer) = std::io::pipe().expect("stdin pipe");
    writer.write_all(b" ").expect("stdin marker");
    let mut adit = Command::new(env!("CARGO_BIN_EXE_adit"))
        .args(["query", "-p", "hang", "--file", "-"])
        .env("XDG_CONFIG_HOME", &dir)
        .stdin(reader.try_clone().expect("child stdin"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("adit");
    let until = Instant::now() + Duration::from_secs(10);
    let signal = loop {
        match rustix::io::ioctl_fionread(&reader) {
            Ok(0) => {
                let pid =
                    Pid::from_raw(i32::try_from(adit.id()).expect("a pid")).expect("not zero");
                break kill_process(pid, Signal::INT).map_err(std::io::Error::from);
            }
            Ok(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            Ok(_) => break Err(std::io::Error::other("timed out waiting for stdin read")),
            Err(err) => break Err(err.into()),
        }
    };
    if let Err(err) = signal {
        let _ = adit.kill();
        let status = adit.wait();
        let _ = std::fs::remove_dir_all(&dir);
        panic!("could not signal child waiting on stdin: {err}, {status:?}");
    }
    let status = exits(&mut adit, "stdin held open");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status.code(), Some(130), "{status:?}");
}

/// The signal used to be watched only while the first connection opened,
/// and tokio keeps a signal once it has taken it: everything after that,
/// `--dump` and the checks among them, ignored `^C` for the rest of the
/// run. A server that accepts and never answers holds `--dump` past its
/// start.
#[test]
fn work_after_the_first_connection_still_ends_on_a_signal() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("addr").port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    // the first request is the ping that opening sends, and is answered,
    // so adit gets past its start; every one after is held unanswered
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for mut conn in listener.incoming().flatten() {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                answer_select_1(&mut conn);
            } else {
                held.push(conn);
            }
        }
    });

    let dir = std::env::temp_dir().join(format!("adit-silent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let conf = dir.join("adit");
    std::fs::create_dir_all(&conf).expect("config dir");
    let path = conf.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "[profiles.silent]\n\
             backend = \"clickhouse\"\n\
             url = \"http://127.0.0.1:{port}\"\n\
             user = \"adit\"\n\
             password_command = \"printf adit\"\n\
             read_only = false\n"
        ),
    )
    .expect("config");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("mode");

    let mut adit = Command::new(env!("CARGO_BIN_EXE_adit"))
        .args(["--dump", "-p", "silent"])
        .env("XDG_CONFIG_HOME", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("adit");
    wait_for("adit to get past its start", || {
        accepted.load(Ordering::SeqCst) > 1
    });
    std::thread::sleep(Duration::from_millis(300));

    let pid = Pid::from_raw(i32::try_from(adit.id()).expect("a pid")).expect("not zero");
    kill_process(pid, Signal::INT).expect("signal adit");
    let status = exits(&mut adit, "--dump on a silent server");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status.code(), Some(130));
}

/// Read one HTTP request and answer it as `ClickHouse` answers `SELECT 1`
/// in the format adit asks for, then close.
fn answer_select_1(conn: &mut std::net::TcpStream) {
    use std::io::{Read, Write};
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    // the headers, then as much body as they announce
    let body_at = loop {
        let n = conn.read(&mut buf).unwrap_or(0);
        if n == 0 {
            return;
        }
        got.extend_from_slice(&buf[..n]);
        if let Some(at) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&got[..body_at]).to_ascii_lowercase();
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    while got.len() < body_at + length {
        let n = conn.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    let body = "[\"1\"]\n[\"UInt8\"]\n[1]\n";
    let _ = write!(
        conn,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

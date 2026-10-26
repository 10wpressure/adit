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

//! `caff` integration tests that need no root: real binary and real IOKit for kinds, Details,
//! on-behalf-of, backstops, banners, exit codes and the parent runtime under a pty, plus the
//! `--help` and `--version` snapshots. Tests that create assertions are `#[ignore]` (CI `live`
//! job). The command caff runs is the probe (`tests/probe/main.rs`), found with
//! `caffeinate2_test_support::locate`.
//!
//! The parent runtime is also covered without assertions, through `-e` and a DEV helper, in
//! `tests/cli_lid_closed.rs`.

use std::fs::{self};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use caffeinate2_sys::clock;
use caffeinate2_test_support::locate;
use caffeinate2_test_support::pty::{Stdout, on_ctty};
use caffeinate2_test_support::wait::{ms, wait_until};
use libcaff::AssertionInfo;

const CAFF: &str = env!("CARGO_BIN_EXE_caff");

fn golden(name: &str) -> String {
    let path = format!(
        "{}/tests/golden/caff_text/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn caff(args: &[&str]) -> Output {
    Command::new(CAFF)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn help_and_version_snapshots() {
    for flag in ["-h", "--help"] {
        let out = caff(&[flag]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(text(&out.stdout), golden("help.txt"));
        assert_eq!(text(&out.stderr), "");
    }
    for flag in ["-V", "--version"] {
        let out = caff(&[flag]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            text(&out.stdout),
            format!("caff {}\n", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(text(&out.stderr), "");
    }
}

#[test]
fn help_and_version_with_stdout_closed_exit_0() {
    // Write errors on fds 1 and 2 are ignored.
    for flag in ["--help", "-V"] {
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec \"$0\" \"$1\" >&-")
            .args([CAFF, flag])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(0), "{flag}");
    }
}

#[test]
fn usage_errors_exit_2_on_stderr_only() {
    let cases: [(&[&str], &str); 7] = [
        (&["-x"], "error: unexpected argument '-x' found\n"),
        (
            &["until", "5"],
            "error: 'until 5' is not a time; use a time such as until 17:30 or until 5:30pm\n",
        ),
        (
            &["-w", "1", "make"],
            "error: -w cannot be used with a command (caff already waits for the command)\n",
        ),
        (&["2h", "1h"], "error: the duration gives hours twice: "),
        (
            &["--idle=1"],
            "error: unexpected value '1' for '--idle' found; no more were expected\n",
        ),
        (
            &["-t", "1", "hour"],
            "error: -t takes one value, so 'hour' after '-t 1' is ambiguous",
        ),
        (
            &["status", "extra"],
            "error: unexpected argument 'extra' found\n",
        ),
    ];
    for (args, first) in cases {
        let out = caff(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = text(&out.stderr);
        assert!(err.starts_with(first), "{args:?}: {err}");
        assert!(
            err.ends_with("For more information, try '--help'.\n"),
            "{err}"
        );
        assert_eq!(text(&out.stdout), "");
    }
}

#[test]
fn every_subcommand_has_help() {
    for args in [
        &["status", "--help"][..],
        &["start", "--help"],
        &["stop", "--help"],
        &["list", "--help"],
        &["config", "--help"],
        &["config", "set", "--help"],
        &["helper", "--help"],
        &["helper", "install", "--help"],
        &["menu-bar", "--help"],
        &["menu-bar", "start", "--help"],
    ] {
        let out = caff(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        assert!(text(&out.stdout).contains("Usage: caff "), "{args:?}");
        assert_eq!(text(&out.stderr), "");
    }
}

/// A pid that existed and is gone.
fn dead_pid() -> i32 {
    let mut c = Command::new("/usr/bin/true").spawn().unwrap();
    let pid = i32::try_from(c.id()).unwrap();
    c.wait().unwrap();
    pid
}

#[test]
fn e_110_wait_pid_that_does_not_exist() {
    let pid = dead_pid();
    let out = caff(&["-w", &pid.to_string()]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!("caff: no process with ID {pid}\n")
    );
}

/// A probe run's log file.
struct Log(PathBuf);

impl Log {
    fn new(tag: &str) -> Log {
        let p = std::env::temp_dir().join(format!("c2cli-{}-{tag}.log", std::process::id()));
        let _ = fs::remove_file(&p);
        Log(p)
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.0).unwrap_or_default()
    }

    /// `probe log=… STEPS…`.
    fn probe(&self, steps: &[&str]) -> Vec<String> {
        let mut v = vec![
            locate::test_exe("probe").display().to_string(),
            "probe".to_owned(),
            format!("log={}", self.0.display()),
        ];
        v.extend(steps.iter().map(|s| (*s).to_owned()));
        v
    }

    /// The probe's pid from its `report` line.
    fn pid(&self) -> Option<i32> {
        let t = self.text();
        t.split_whitespace()
            .find_map(|w| w.strip_prefix("pid="))
            .and_then(|p| p.parse().ok())
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn probe_name() -> String {
    locate::test_exe("probe")
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn spawn(args: &[String]) -> Child {
    Command::new(CAFF)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn argv(head: &[&str], tail: &[String]) -> Vec<String> {
    head.iter()
        .map(|s| (*s).to_owned())
        .chain(tail.iter().cloned())
        .collect()
}

/// The assertions process `pid` holds now.
fn held_by(pid: u32) -> Vec<AssertionInfo> {
    let pid = i32::try_from(pid).unwrap();
    libcaff::snapshot()
        .unwrap()
        .into_iter()
        .filter(|a| a.pid == pid)
        .collect()
}

fn finish(child: Child) -> (ExitStatus, String) {
    let out = child.wait_with_output().unwrap();
    (
        out.status,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn kinds_details_and_on_behalf_for_a_command() {
    let log = Log::new("kinds");
    let child = spawn(&argv(
        &["-d", "-m", "--"],
        &log.probe(&["report", "sleep=1500"]),
    ));
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    std::thread::sleep(ms(200));
    let mut held = held_by(child.id());
    held.sort_by(|a, b| a.type_name.cmp(&b.type_name));
    let types: Vec<&str> = held.iter().map(|a| a.type_name.as_str()).collect();
    assert_eq!(types, ["PreventDiskIdle", "PreventUserIdleDisplaySleep"]);
    for a in &held {
        assert_eq!(a.name, "caffeinate2");
        assert_eq!(
            a.details.as_deref(),
            Some(format!("caff: while '{}' runs", probe_name()).as_str())
        );
        assert_eq!(a.on_behalf_of_pid, log.pid());
        assert_eq!(a.timeout_seconds, None);
        assert_eq!(a.human_readable_reason, None);
    }
    let (status, err) = finish(child);
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
}

// `-u` declares the user active: it wakes the display, so it is live-only like the rest.
#[test]
#[ignore = "live: creates IOKit assertions and turns the display on"]
fn user_active_holds_user_is_active_for_a_command() {
    let log = Log::new("useractive");
    let child = spawn(&argv(&["-u", "--"], &log.probe(&["report", "sleep=1500"])));
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    std::thread::sleep(ms(200));
    let held = held_by(child.id());
    let types: Vec<&str> = held.iter().map(|a| a.type_name.as_str()).collect();
    assert_eq!(types, ["UserIsActive"]);
    assert_eq!(held[0].on_behalf_of_pid, log.pid());
    let pid = child.id();
    let (status, err) = finish(child);
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
    assert_eq!(held_by(pid).len(), 0, "released at exit");
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn default_kind_is_idle_system_sleep() {
    let log = Log::new("default");
    let child = spawn(&argv(&["--"], &log.probe(&["report", "sleep=1000"])));
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    std::thread::sleep(ms(200));
    let types: Vec<String> = held_by(child.id())
        .into_iter()
        .map(|a| a.type_name)
        .collect();
    assert_eq!(types, ["PreventUserIdleSystemSleep"]);
    assert_eq!(finish(child).0.code(), Some(0));
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn du_08_09_13_through_the_binary_with_the_timeout_backstop() {
    let cases: [(&[&str], f64, &str); 3] = [
        (&["-d", "1", "hour", "30", "minutes"], 5400.0, "1h30m"),
        (&["-d", "5"], 5.0, "5s"),
        (&["-d", "-t1h"], 3600.0, "1h"),
    ];
    for (head, timeout, shown) in cases {
        let log = Log::new("du");
        let child = spawn(&argv(head, &log.probe(&["report", "sleep=800"])));
        assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
        std::thread::sleep(ms(100));
        let held = held_by(child.id());
        assert_eq!(held.len(), 1, "{head:?}");
        assert_eq!(held[0].timeout_seconds, Some(timeout));
        assert_eq!(
            held[0].details.as_deref(),
            Some(format!("caff: while '{}' runs, for at most {shown}", probe_name()).as_str())
        );
        assert_eq!(finish(child).0.code(), Some(0));
    }
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn when_with_a_command_releases_at_when_and_waits_silently() {
    let log = Log::new("when");
    let started = clock::monotonic();
    let child = spawn(&argv(
        &["-d", "1", "--"],
        &log.probe(&["sleep=2500", "exit=3"]),
    ));
    std::thread::sleep(ms(500));
    assert_eq!(held_by(child.id()).len(), 1);
    std::thread::sleep(ms(1_100));
    assert_eq!(held_by(child.id()).len(), 0, "released at 1 s");
    let (status, err) = finish(child);
    assert!(clock::monotonic().saturating_sub(started) >= ms(2_400));
    assert_eq!(status.code(), Some(3), "the command's status");
    assert_eq!(err, "", "N-01 only on a tty");
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn wait_pid_is_on_behalf_and_ends_mode_n() {
    let mut sleeper = Command::new("/bin/sleep").arg("1").spawn().unwrap();
    let pid = i32::try_from(sleeper.id()).unwrap();
    let child = spawn(&["-d".into(), "-w".into(), pid.to_string()]);
    std::thread::sleep(ms(300));
    let held = held_by(child.id());
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].on_behalf_of_pid, Some(pid));
    assert_eq!(
        held[0].details.as_deref(),
        Some(format!("caff: until process {pid} exits").as_str())
    );
    sleeper.wait().unwrap();
    let (status, err) = finish(child);
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn exit_codes() {
    let o = caff(&["-d", "--", "sh", "-c", "exit 7"]);
    assert_eq!(o.status.code(), Some(7));
    let o = caff(&["-d", "1"]);
    assert_eq!(o.status.code(), Some(0));
    let o = caff(&["-d", "--", "/etc/hosts"]);
    assert_eq!(o.status.code(), Some(126));
    assert_eq!(text(&o.stderr), "caff: /etc/hosts: Permission denied\n");
    let o = caff(&["-d", "caff-no-such-command"]);
    assert_eq!(o.status.code(), Some(127));
    assert_eq!(
        text(&o.stderr),
        "caff: caff-no-such-command: command not found\n"
    );
    let o = caff(&["-d", "1hr30", "make"]);
    assert_eq!(o.status.code(), Some(127));
    assert_eq!(
        text(&o.stderr),
        "caff: 1hr30: command not found\ncaff: if '1hr30' was meant as a duration, durations \
         look like 90, 10m or 1h30m\n"
    );
    let o = caff(&["-d", "--", "sh", "-c", "kill -USR1 $$"]);
    assert_eq!(o.status.signal(), Some(libc::SIGUSR1));
    assert_eq!(text(&o.stdout), "", "stdout is never written in run mode");
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn mktime_adapter_resolves_until_in_the_given_zone() {
    // Two minutes ahead in New York, from `date`, not from the code under test.
    let out = Command::new("/bin/date")
        .env("TZ", "America/New_York")
        .args(["-v+2M", "+%H:%M"])
        .output()
        .unwrap();
    let at = text(&out.stdout).trim().to_owned();
    let log = Log::new("tz");
    let child = Command::new(CAFF)
        .env("TZ", "America/New_York")
        .args(argv(
            &["-d", "until", &at, "--"],
            &log.probe(&["report", "sleep=800"]),
        ))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    let held = held_by(child.id());
    let t = held[0].timeout_seconds.unwrap();
    assert!((61.0..=120.0).contains(&t), "{t} for until {at}");
    assert_eq!(finish(child).0.code(), Some(0));
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn t_sig_08_dispositions_reach_the_command_as_inherited() {
    let cases = [
        ("", "INT=dfl QUIT=dfl PIPE=dfl HUP=dfl CHLD=dfl"),
        (
            "trap '' PIPE; ",
            "INT=dfl QUIT=dfl PIPE=ign HUP=dfl CHLD=dfl",
        ),
        (
            "trap '' HUP; ",
            "INT=dfl QUIT=dfl PIPE=dfl HUP=ign CHLD=dfl",
        ),
    ];
    for (pre, want) in cases {
        let log = Log::new("sig08");
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{pre}exec \"$0\" \"$@\""))
            .arg(CAFF)
            .args(argv(&["-d", "--"], &log.probe(&["report"])))
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(0));
        assert!(log.text().contains(want), "{pre}: {}", log.text());
    }
}

// Fds 3-5 that caff inherited reach the command, and none of caff's own: the command sees the
// fds the probe sees when the same shell runs it directly. The runner may leave fds of its own
// open (GitHub's does), which both then inherit. cli_lid_closed.rs runs the same check under
// `-e` on every `cargo test`, with every other fd closed first.
#[test]
#[ignore = "live: creates IOKit assertions"]
fn t_fd_02_command_sees_the_callers_fds() {
    let fds = |tag: &str, through_caff: bool| {
        let log = Log::new(tag);
        let probe = log.probe(&["report"]);
        let mut sh = Command::new("/bin/sh");
        sh.arg("-c")
            .arg("exec \"$0\" \"$@\" 3</dev/null 4</dev/null 5</dev/null");
        if through_caff {
            sh.arg(CAFF).args(argv(&["-d", "--"], &probe));
        } else {
            sh.args(&probe);
        }
        assert_eq!(sh.status().unwrap().code(), Some(0), "{tag}");
        let text = log.text();
        text.rsplit_once(" fds=")
            .map_or_else(|| text.clone(), |(_, f)| f.to_owned())
    };
    let direct = fds("fd02-direct", false);
    assert!(direct.starts_with("0,1,2,3,4,5"), "{direct}");
    assert_eq!(fds("fd02", true), direct);
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn without_a_tty_int_and_term_are_forwarded_once() {
    let log = Log::new("int");
    let child = spawn(&argv(
        &["-d", "--"],
        &log.probe(&["trap=INT:300:5", "report", "sleep=5000"]),
    ));
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    caffeinate2_sys::proc::signal(i32::try_from(child.id()).unwrap(), libc::SIGINT).unwrap();
    assert_eq!(finish(child).0.code(), Some(5));
    assert!(log.text().ends_with("\ngot INT\n"), "{}", log.text());

    let log = Log::new("term");
    let child = spawn(&argv(&["-d", "--"], &log.probe(&["report", "sleep=5000"])));
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    caffeinate2_sys::proc::signal(i32::try_from(child.id()).unwrap(), libc::SIGTERM).unwrap();
    assert_eq!(finish(child).0.signal(), Some(libc::SIGTERM));
}

fn wait_exit(child: &mut Child, limit: Duration) -> ExitStatus {
    let mut status = None;
    assert!(
        wait_until(limit, || {
            status = child.try_wait().unwrap();
            status.is_some()
        }),
        "no exit"
    );
    status.unwrap()
}

#[test]
fn pty_harness_delivers_ctrl_c_to_the_foreground_group() {
    // The harness itself, on the probe alone: no caff, no assertion.
    let log = Log::new("harness");
    let mut cmd = Command::new(locate::test_exe("probe"));
    cmd.args(&log.probe(&["report", "sleep=5000"])[1..]);
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Pty);
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    pty.typed(b"\x03");
    assert_eq!(
        wait_exit(&mut child, Duration::from_secs(5)).signal(),
        Some(libc::SIGINT)
    );
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn on_a_tty_ctrl_c_kills_the_command_and_caff_dies_the_same_way() {
    let log = Log::new("ctrlc");
    let mut cmd = Command::new(CAFF);
    cmd.args(argv(&["-d", "--"], &log.probe(&["report", "sleep=5000"])));
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Pty);
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    pty.typed(b"\x03");
    assert_eq!(
        wait_exit(&mut child, Duration::from_secs(5)).signal(),
        Some(libc::SIGINT)
    );

    let log = Log::new("ctrlc5");
    let mut cmd = Command::new(CAFF);
    cmd.args(argv(
        &["-d", "--"],
        &log.probe(&["trap=INT:1000:5", "report", "sleep=5000"]),
    ));
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Pty);
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    let typed = clock::monotonic();
    pty.typed(b"\x03");
    assert_eq!(
        wait_exit(&mut child, Duration::from_secs(5)).code(),
        Some(5)
    );
    assert!(clock::monotonic().saturating_sub(typed) >= ms(900));
    assert!(
        log.text().ends_with("\ngot INT\n"),
        "INT once: {}",
        log.text()
    );
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn on_a_tty_banner_and_ctrl_c_in_a_script_stops_the_script() {
    let mut cmd = Command::new(CAFF);
    cmd.args(["-d", "1"]);
    let (mut child, pty) = on_ctty(cmd, Stdout::Pty);
    assert_eq!(
        wait_exit(&mut child, Duration::from_secs(5)).code(),
        Some(0)
    );
    std::thread::sleep(ms(100));
    assert_eq!(
        pty.seen(),
        "caff: keeping this Mac awake (display on) for 1s. Press Ctrl-C to stop.\n"
    );

    let log = Log::new("script");
    let probe = log.probe(&["report", "sleep=3000"]).join(" ");
    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c")
        .arg(format!("\"$0\" -d -- {probe}; echo continued"))
        .arg(CAFF);
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Pty);
    assert!(wait_until(Duration::from_secs(5), || log.pid().is_some()));
    std::thread::sleep(ms(500));
    pty.typed(b"\x03");
    wait_exit(&mut child, Duration::from_secs(5));
    std::thread::sleep(ms(100));
    assert!(!pty.seen().contains("continued"), "{}", pty.seen());
}

#[test]
#[ignore = "live: creates IOKit assertions"]
fn on_a_tty_a_stopped_command_gives_the_shell_its_prompt_back() {
    let log = Log::new("jobs");
    let mut cmd = Command::new("/bin/bash");
    cmd.args(["--norc", "--noprofile", "-i"])
        .env("PS1", "PROMPT> ");
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Pty);
    assert!(wait_until(Duration::from_secs(5), || pty
        .seen()
        .contains("PROMPT> ")));
    let probe = log.probe(&["kill=TSTP", "sleep=1000", "exit=0"]).join(" ");
    pty.typed(format!("{CAFF} -d -- {probe}\n").as_bytes());
    assert!(
        wait_until(Duration::from_secs(1), || pty.seen().contains("Stopped")),
        "{}",
        pty.seen()
    );
    pty.typed(b"fg\n");
    pty.typed(b"echo rc=$?\n");
    assert!(
        wait_until(Duration::from_secs(5), || pty.seen().contains("rc=0")),
        "{}",
        pty.seen()
    );
    pty.typed(b"exit\n");
    wait_exit(&mut child, Duration::from_secs(5));
}

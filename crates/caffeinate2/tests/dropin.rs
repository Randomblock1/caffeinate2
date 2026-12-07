//! The `caffeinate2` drop-in's own options, run as the real binary, creating no power assertion:
//! `--help`, `--version`, the 0.9.0 action flags, usage errors, `--dry-run`, `--shell`,
//! `--drop-root` without root, and Lid-Closed Mode (`-e`) against a DEV helper this test starts
//! (`ROLE=daemon`, with `FakePlatform` over the test's directory, found by the drop-in through
//! `CAFF_INSTANCE_DIR`). `-e` alone takes no IOKit assertion, so these runs leave the real setting
//! and the real helper alone. What `/usr/bin/caffeinate` also accepts is compared with it in
//! `tests/differential.rs`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use caffeinate2::dropin::parse::{HELP, VERSION};
use caffeinate2_helper::daemon::{self, Config};
use caffeinate2_ipc::client;
use caffeinate2_ipc::proto::StatusHold;
use caffeinate2_sys::paths::{INSTANCE_DIR_ENV, Instance};
use caffeinate2_test_support::wait::{ms, wait_until};
use caffeinate2_test_support::{FakePlatform, locate};

const OURS: &str = env!("CARGO_BIN_EXE_caffeinate2");
const ROLE: &str = "CAFFEINATE2_DROPIN_ROLE";
const DIR: &str = "CAFFEINATE2_DROPIN_DIR";

fn run(args: &[&str]) -> Output {
    Command::new(OURS)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn help_and_version_go_to_stdout_and_exit_0() {
    for flag in ["-h", "--help"] {
        let out = run(&[flag]);
        assert_eq!(out.status.code(), Some(0), "{flag}");
        assert_eq!(text(&out.stdout), HELP, "{flag}");
        assert_eq!(text(&out.stderr), "", "{flag}");
    }
    for flag in ["-V", "--version"] {
        let out = run(&[flag]);
        assert_eq!(out.status.code(), Some(0), "{flag}");
        assert_eq!(
            text(&out.stdout),
            format!("caffeinate2 {}\n", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(VERSION, text(&out.stdout));
    }
    assert!(HELP.contains("does not read config.toml"));
}

#[test]
fn action_flags_of_0_9_point_at_caff_and_exit_64() {
    for (flag, caff) in [
        ("--status", "caff status"),
        ("--install-helper", "caff helper install"),
        ("--uninstall-helper", "caff helper uninstall"),
    ] {
        let out = run(&[flag]);
        assert_eq!(out.status.code(), Some(64), "{flag}");
        assert_eq!(text(&out.stdout), "");
        assert_eq!(
            text(&out.stderr),
            format!("caffeinate2: {flag} is now '{caff}'\n")
        );
    }
}

#[test]
fn usage_errors_exit_1_with_one_line_and_a_hint() {
    for (args, line) in [
        (&["-x"][..], "unknown option '-x'"),
        (
            &["-t", "010"],
            "'010' has a leading zero, which caffeinate reads as octal; write the seconds in decimal",
        ),
        (
            &["-t", "0x10"],
            "'0x10' is not a timeout: give seconds (90) or a duration (10m, 1h30m)",
        ),
        (&["-w", "-1"], "'-1' is not a process ID"),
        (
            &["--battery-floor", "20"],
            "--battery-floor only applies to Lid-Closed Mode (-e)",
        ),
        (&["--display=yes"], "option '--display' takes no value"),
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(text(&out.stdout), "", "{args:?}");
        assert_eq!(
            text(&out.stderr),
            format!("caffeinate2: {line}\nTry 'caffeinate2 --help'.\n"),
            "{args:?}"
        );
    }
}

#[test]
fn dry_run_runs_the_command_and_says_what_it_would_hold() {
    let out = run(&[
        "--dry-run",
        "-v",
        "-d",
        "--timeout=90",
        "/bin/sh",
        "-c",
        "exit 7",
    ]);
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(
        text(&out.stderr),
        "caffeinate2: would hold PreventUserIdleDisplaySleep for 90 s\n"
    );
}

#[test]
fn dry_run_without_a_command_waits_for_the_timeout() {
    let started = caffeinate2_sys::clock::monotonic();
    let out = run(&["--dry-run", "--verbose", "-t", "1s"]);
    let took = caffeinate2_sys::clock::monotonic().saturating_sub(started);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stderr),
        "caffeinate2: would hold PreventUserIdleSystemSleep for 1 s\n"
    );
    assert!(took >= ms(900) && took < ms(3_000), "{took:?}");
}

#[test]
fn shell_joins_the_words_into_one_script() {
    let out = run(&["--dry-run", "--shell", "echo", "$((2 + 3));", "exit", "5"]);
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "5\n");
}

#[test]
fn drop_root_without_root_warns_and_runs_the_command() {
    let out = run(&["--dry-run", "--drop-root", "/bin/sh", "-c", "id -u; exit 4"]);
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(
        text(&out.stderr),
        "caffeinate2: --drop-root: not running as root, nothing to drop\n"
    );
    assert_eq!(
        text(&out.stdout),
        format!("{}\n", caffeinate2_sys::user::uid())
    );
}

#[test]
fn a_missing_command_is_127_and_a_directory_126() {
    let out = run(&["--dry-run", "/nonexistent/caffeinate2-test"]);
    assert_eq!(out.status.code(), Some(127));
    let out = run(&["--dry-run", "/"]);
    assert_eq!(out.status.code(), Some(126));
}

// ---------- Lid-Closed Mode against a DEV helper ----------

/// Short daemon times, so limits show within a second.
fn config() -> Config {
    Config {
        grace: ms(2_000),
        retry: ms(500),
        idle_exit: ms(10_000),
        setting_poll: ms(200),
        power_poll: ms(200),
        min_pause: ms(300),
        dev_tick: ms(100),
        ..Config::default()
    }
}

/// The re-executed daemon. In a normal run no role is set and this does nothing.
#[test]
#[expect(clippy::exit, reason = "the child's status is the daemon's")]
fn child_role() {
    if std::env::var_os(ROLE).is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
    let platform = FakePlatform::new(&dir.join("fake"));
    std::process::exit(i32::from(daemon::run(
        &Instance::dev(&dir),
        config(),
        platform,
    )));
}

/// One test's DEV instance and fake files, and the daemon when started.
struct Env {
    dir: PathBuf,
    inst: Instance,
    daemon: Option<Child>,
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Env {
    fn new(tag: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("c2d-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("fake")).unwrap();
        let inst = Instance::dev(&dir);
        assert!(inst.socket_path_fits(), "{}", inst.socket.display());
        Env {
            dir,
            inst,
            daemon: None,
        }
    }

    fn put(&self, name: &str, text: &str) {
        let tmp = self.dir.join("fake").join(format!(".{name}.test"));
        fs::write(&tmp, text).unwrap();
        fs::rename(&tmp, self.dir.join("fake").join(name)).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("fake/log")).unwrap_or_default()
    }

    fn setting(&self) -> bool {
        fs::read(self.dir.join("fake/SleepDisabled")).is_ok_and(|b| b == b"1\n")
    }

    fn start_daemon(&mut self) {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_role", "--nocapture", "--test-threads=1"])
            .env(ROLE, "daemon")
            .env(DIR, &self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(self.dir.join("daemon.stderr")).unwrap())
            .spawn()
            .unwrap();
        self.daemon = Some(child);
        assert!(
            wait_until(Duration::from_secs(10), || self.log().contains("started ")
                && self.inst.socket.exists()),
            "the daemon did not start: {}",
            self.log()
        );
    }

    fn probe_log(&self) -> PathBuf {
        self.dir.join("probe.log")
    }

    fn probe_said(&self) -> String {
        fs::read_to_string(self.probe_log()).unwrap_or_default()
    }

    /// `caffeinate2 ARGS… [probe log=… STEPS…]` on this instance, stderr into a file.
    fn start(&self, args: &[&str], probe: Option<&[&str]>) -> Run {
        let nanos = caffeinate2_sys::clock::monotonic().as_nanos();
        let stderr = self.dir.join(format!("run-{nanos}.stderr"));
        let mut cmd = Command::new(OURS);
        cmd.args(args);
        if let Some(steps) = probe {
            cmd.arg(locate::test_exe("probe"))
                .arg("probe")
                .arg(format!("log={}", self.probe_log().display()))
                .args(steps);
        }
        let child = cmd
            .env(INSTANCE_DIR_ENV, &self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        Run { child, stderr }
    }

    /// The daemon's only hold, once it lists one.
    fn hold(&self) -> StatusHold {
        let mut hold = None;
        assert!(
            wait_until(Duration::from_secs(5), || {
                hold = client::status(&self.inst)
                    .ok()
                    .and_then(|s| s.status.holds.into_iter().next());
                hold.is_some()
            }),
            "no hold: {}",
            self.log()
        );
        hold.unwrap()
    }
}

struct Run {
    child: Child,
    stderr: PathBuf,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Run {
    fn pid(&self) -> i32 {
        i32::try_from(self.child.id()).unwrap()
    }

    fn finish(mut self) -> (ExitStatus, String) {
        let pid = self.pid();
        assert!(
            wait_until(Duration::from_secs(40), || matches!(
                self.child.try_wait(),
                Ok(Some(_))
            )),
            "caffeinate2 {pid} did not exit"
        );
        let status = self.child.wait().unwrap();
        (status, fs::read_to_string(&self.stderr).unwrap_or_default())
    }
}

fn assertions_of(pid: i32) -> usize {
    libcaff::snapshot()
        .unwrap_or_default()
        .iter()
        .filter(|a| a.pid == pid)
        .count()
}

#[test]
fn e_without_the_helper_is_1_and_the_command_never_starts() {
    let env = Env::new("nohelper");
    let (status, err) = env.start(&["-e"], Some(&["report"])).finish();
    assert_eq!(status.code(), Some(1));
    assert_eq!(
        err,
        "caffeinate2: Lid-Closed Mode (-e) needs the caffeinate2 helper, which is not \
         installed.\ncaffeinate2: install it once with: caff helper install\n"
    );
    assert_eq!(env.probe_said(), "", "the command never starts");
    let (status, _) = env.start(&["--lid-closed", "-t", "5"], None).finish();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn e_with_a_command_holds_for_it_and_keeps_its_status() {
    let mut env = Env::new("cmd");
    env.start_daemon();
    let run = env.start(&["-e", "-v"], Some(&["report", "sleep=1500", "exit=6"]));
    let hold = env.hold();
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    assert_eq!(hold.pid, Some(run.pid()), "on behalf of the launched pid");
    assert!(hold.name.starts_with("caffeinate2: "), "{}", hold.name);
    assert_eq!((hold.floor, hold.thermal, hold.resume), (15, true, true));
    assert_eq!(hold.deadline, None);
    assert_eq!(
        assertions_of(hold.client_pid),
        0,
        "-e alone takes no assertion"
    );
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(6));
    assert_eq!(
        err,
        "caffeinate2: holding Lid-Closed Mode (battery floor 15%, thermal limit on, resume)\n"
    );
    assert!(env.probe_said().starts_with("pid="));
    assert!(wait_until(Duration::from_secs(5), || client::status(
        &env.inst
    )
    .is_ok_and(|s| s.status.holds.is_empty())));
}

#[test]
fn e_limits_come_from_the_command_line() {
    let mut env = Env::new("limits");
    env.put("power", "source=battery percent=14\n");
    env.start_daemon();
    let run = env.start(
        &[
            "-e",
            "--battery-floor=off",
            "--no-thermal-limit",
            "--resume",
            "-t",
            "1m",
        ],
        None,
    );
    let hold = env.hold();
    assert_eq!((hold.floor, hold.thermal, hold.resume), (0, false, true));
    assert!(hold.deadline.is_some());
    assert_eq!(hold.pid, None);
    drop(run);

    let (status, err) = env
        .start(
            &["-e", "--battery-floor", "30", "--no-resume"],
            Some(&["report"]),
        )
        .finish();
    assert_eq!(status.code(), Some(1));
    assert_eq!(
        err,
        "caffeinate2: Lid-Closed Mode cannot start: the battery is at or below 30% and not \
         charging.\n"
    );
    assert_eq!(env.probe_said(), "", "the command never starts");
}

#[test]
fn e_with_waitfor_holds_on_behalf_of_that_pid() {
    let mut env = Env::new("waitfor");
    env.start_daemon();
    let mut waited = Command::new("/bin/sh")
        .args(["-c", "sleep 1"])
        .spawn()
        .unwrap();
    let pid = i32::try_from(waited.id()).unwrap();
    let run = env.start(&["-e", "-w", &pid.to_string()], None);
    let hold = env.hold();
    assert_eq!(hold.pid, Some(pid));
    assert_eq!(hold.name, format!("caffeinate2: -w {pid}"));
    waited.wait().unwrap();
    let (status, err) = run.finish();
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
}

#[test]
fn e_hold_ended_early_without_a_command_exits_3() {
    let mut env = Env::new("ended");
    env.put("power", "source=ac percent=80\n");
    env.start_daemon();
    let run = env.start(&["-e", "--no-resume", "-t", "30"], None);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    env.put("power", "source=battery percent=14\n");
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(3));
    assert_eq!(
        err,
        "caffeinate2: Lid-Closed Mode stopped: the battery reached 15%.\n"
    );
}

#[test]
fn e_hold_ended_early_with_a_command_keeps_its_status() {
    let mut env = Env::new("endedcmd");
    env.put("power", "source=ac percent=80\n");
    env.start_daemon();
    let run = env.start(&["-e", "--no-resume"], Some(&["sleep=1500", "exit=6"]));
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    env.put("power", "source=battery percent=14\n");
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(6));
    assert_eq!(
        err,
        "caffeinate2: Lid-Closed Mode stopped: the battery reached 15%.\n"
    );
}

#[test]
fn e_timeout_ends_the_run_with_0() {
    let mut env = Env::new("timeout");
    env.start_daemon();
    let (status, err) = env.start(&["-e", "-t", "1"], None).finish();
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
}

#[test]
fn e_dry_run_asks_no_helper() {
    let env = Env::new("dry");
    let (status, err) = env
        .start(&["-e", "--dry-run", "-v"], Some(&["report", "exit=2"]))
        .finish();
    assert_eq!(status.code(), Some(2));
    assert_eq!(
        err,
        "caffeinate2: would hold Lid-Closed Mode (battery floor 15%, thermal limit on, resume)\n"
    );
    assert!(env.probe_said().starts_with("pid="));
    assert!(!Path::new(&env.inst.socket).exists());
}

//! `caff -e` integration tests against a DEV helper the test starts and against scripted fake
//! servers. Debug builds only: a release bin carries PROD.
//!
//! The `caff` binary always takes `$D` under the real home, so these tests inject the `Instance`
//! instead: this test binary re-executes itself as caff (`ROLE=caff`), which runs `parse_caff` and
//! `run::run` with a `Context` on the test's own temp directory, exactly what `src/bin/caff.rs`
//! does after its own start-up; and as the DEV daemon (`ROLE=daemon`) with `FakePlatform` over
//! that directory's fake files. `-e` alone takes no IOKit assertion, so these runs create none,
//! and nothing here touches the real setting, `$HOME` or `$D`. They also cover the parent runtime
//! (exit status, signals, stops, ^C and job control on a pty, inherited signal dispositions)
//! without assertions. The role starts as std does, not as a `no_main` caff: it closes the fds the
//! test asks for again and puts SIGPIPE back to `SIG_DFL` (`CLOSE`, `PIPE_IGN`).

#![cfg(debug_assertions)]
#![allow(
    unsafe_code,
    reason = "signal masks, signal dispositions and close in the harness"
)]

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use caffeinate2::caff::cli::StopArgs;
use caffeinate2::caff::parse::{Action, Parsed, parse_caff};
use caffeinate2::caff::{run, session_cmd};
use caffeinate2_core::context::Context;
use caffeinate2_core::login_item::LoginItem;
use caffeinate2_core::sessions;
use caffeinate2_helper::daemon::{self, Config};
use caffeinate2_ipc::client;
use caffeinate2_ipc::proto::{End, Greeting, Message, PROTO, Refusal, frame};
use caffeinate2_sys::paths::{Instance, UserPaths};
use caffeinate2_sys::{clock, proc, user};
use caffeinate2_test_support::pty::{Stdout, on_ctty, openpty};
use caffeinate2_test_support::wait::{ms, wait_until};
use caffeinate2_test_support::{FakePlatform, locate, procfd};

const ROLE: &str = "CAFF_E_ROLE";
const DIR: &str = "CAFF_E_DIR";
const ARGS: &str = "CAFF_E_ARGS";
const BLOCK_INT: &str = "CAFF_E_BLOCK_INT";
/// Comma-separated fds of 0-2 the caff role closes before it runs, as `caff … 2>&-` starts.
const CLOSE: &str = "CAFF_E_CLOSE";
/// Set: the caff role keeps SIGPIPE ignored, as if caff had inherited it ignored.
const PIPE_IGN: &str = "CAFF_E_PIPE_IGN";
const SEP: char = '\u{1f}';
/// The fds above 2 a test hands the caff role on purpose, comma-separated.
const KEEP_FDS: &str = "C2E_KEEP_FDS";

/// Short daemon times, so limits, polls and resumes show within a second.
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

/// The re-executed roles. In a normal run no role is set and this does nothing.
#[test]
#[expect(clippy::exit, reason = "the child's status is caff's or the daemon's")]
fn child_role() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
    if role == "daemon" {
        let inst = Instance::dev(&dir);
        let platform = FakePlatform::new(&dir.join("fake"));
        std::process::exit(i32::from(daemon::run(&inst, config(), platform)));
    }
    if std::env::var_os(BLOCK_INT).is_some() {
        block_int();
    }
    // std's start-up set SIGPIPE to ignored, which a `no_main` caff never does: put back what a
    // shell normally gives caff.
    if std::env::var_os(PIPE_IGN).is_none() {
        // SAFETY:
        // Operation: `signal(SIGPIPE, SIG_DFL)` (signal(3)). Contract: the handler must be
        // `SIG_DFL`, `SIG_IGN` or async-signal-safe. Evidence: it is `SIG_DFL`.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    for fd in std::env::var(CLOSE).unwrap_or_default().split(',') {
        let Ok(fd) = fd.parse::<i32>() else { continue };
        assert!((0..=2).contains(&fd));
        // std's start-up reopened a closed fd 0-2 on /dev/null, which a `no_main` caff never
        // does; close it again to run as `caff … 2>&-` does.
        // SAFETY:
        // Operation: `close(fd)` (close(2)). Contract: none on memory; closing an fd another
        // owner still uses is an I/O-safety bug. Evidence: fds 0-2 here are std's /dev/null
        // or what the parent passed, owned by no Rust value (std's stdio handles do not own
        // them).
        unsafe { libc::close(fd) };
    }
    // cargo hands its jobserver pipes down to the harness, and a sibling test's pty can leak
    // into this process while it is spawned; a shell gives caff only the fds its redirections
    // name. Keep just the ones the test passed (KEEP_FDS).
    let keep: Vec<i32> = std::env::var(KEEP_FDS)
        .unwrap_or_default()
        .split(',')
        .filter_map(|fd| fd.parse().ok())
        .collect();
    for fd in (3..256).filter(|fd| !keep.contains(fd)) {
        // SAFETY:
        // Operation: `close(fd)` (close(2)); EBADF for a closed one is ignored. Contract: none on
        // memory; closing an fd another owner still uses is an I/O-safety bug. Evidence: this
        // role's process runs one test that opens nothing before this point, so fds above 2
        // are only ones its parent passed or leaked, owned by no Rust value.
        unsafe { libc::close(fd) };
    }
    let joined = std::env::var(ARGS).unwrap();
    let mut argv = vec![OsString::from("caff")];
    argv.extend(
        joined
            .split(SEP)
            .filter(|a| !a.is_empty())
            .map(OsString::from),
    );
    let ctx = context(&dir);
    match parse_caff(&argv) {
        Ok(Parsed {
            action: Action::Run(plan),
            ..
        }) => std::process::exit(run::run(&plan, Some(&ctx))),
        Ok(Parsed {
            action: Action::Session(plan),
            ..
        }) => std::process::exit(session_cmd::session(&plan, &ctx)),
        _ => panic!("neither a run nor a session: {argv:?}"),
    }
}

fn context(dir: &Path) -> Context {
    Context {
        instance: Instance::dev(dir),
        user: UserPaths::dev(dir),
        login_item: LoginItem::dev(dir, user::uid()),
        home: user::home_dir(),
    }
}

/// Blocks SIGINT in this thread, the one that runs caff and spawns the command.
fn block_int() {
    let mut set: libc::sigset_t = 0;
    // SAFETY:
    // Operation: `sigemptyset`, then `sigaddset`. Contract: `set` writable for one `sigset_t`.
    // Evidence: `set` is a local, exclusively borrowed for each call.
    unsafe { libc::sigemptyset(&raw mut set) };
    // SAFETY: as above.
    unsafe { libc::sigaddset(&raw mut set, libc::SIGINT) };
    // SAFETY:
    // Operation: `pthread_sigmask(SIG_BLOCK, set, NULL)`. Contract: `set` readable; a null
    // `oset` is not written. Evidence: `set` is the local above.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
}

/// One test's directory: the DEV instance, its fake files and the settings file.
struct Env {
    dir: PathBuf,
    inst: Instance,
    daemon: Option<Child>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop_daemon();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const ROLE_ARGS: [&str; 4] = ["--exact", "child_role", "--nocapture", "--test-threads=1"];

fn spawn_role(role: &str, dir: &Path) -> Command {
    spawn_role_from(&std::env::current_exe().unwrap(), role, dir)
}

fn spawn_role_from(exe: &Path, role: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(ROLE_ARGS)
        .env(ROLE, role)
        .env(DIR, dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    cmd
}

impl Env {
    fn new(tag: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("c2e-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("fake")).unwrap();
        fs::create_dir_all(dir.join("tray")).unwrap();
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

    fn settings(&self, text: &str) {
        fs::write(self.dir.join("tray/config.toml"), text).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("fake/log")).unwrap_or_default()
    }

    fn setting(&self) -> bool {
        fs::read(self.dir.join("fake/SleepDisabled")).is_ok_and(|b| b == b"1\n")
    }

    fn start_daemon(&mut self) {
        let before = self.log().matches("started ").count();
        let stderr = File::create(self.dir.join("daemon.stderr")).unwrap();
        let child = spawn_role("daemon", &self.dir)
            .stderr(stderr)
            .spawn()
            .unwrap();
        self.daemon = Some(child);
        assert!(
            wait_until(Duration::from_secs(10), || {
                self.log().matches("started ").count() > before && self.inst.socket.exists()
            }),
            "the daemon did not start: {}",
            self.log()
        );
    }

    fn stop_daemon(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
    }

    fn probe_log(&self) -> PathBuf {
        self.dir.join("probe.log")
    }

    fn probe_said(&self) -> String {
        fs::read_to_string(self.probe_log()).unwrap_or_default()
    }

    /// `caff ARGS…` on this directory, with stderr into a file.
    fn caff(&self, args: &[&str]) -> Run {
        self.caff_with(args, |_| {})
    }

    fn caff_with(&self, args: &[&str], tweak: impl FnOnce(&mut Command)) -> Run {
        let path = self
            .dir
            .join(format!("caff-{}.stderr", clock::monotonic().as_nanos()));
        let mut cmd = spawn_role("caff", &self.dir);
        cmd.env(ARGS, args.join(&SEP.to_string()))
            .stderr(File::create(&path).unwrap());
        tweak(&mut cmd);
        Run {
            child: cmd.spawn().unwrap(),
            stderr: Output::File(path),
        }
    }

    /// `caff ARGS…` with stderr on a pty, for the notices that only a tty gets.
    fn caff_tty(&self, args: &[&str]) -> Run {
        self.caff_tty_from(&std::env::current_exe().unwrap(), args)
    }

    fn caff_tty_from(&self, exe: &Path, args: &[&str]) -> Run {
        let (master, slave) = openpty();
        let mut cmd = spawn_role_from(exe, "caff", &self.dir);
        cmd.env(ARGS, args.join(&SEP.to_string()))
            .stderr(Stdio::from(slave));
        let child = cmd.spawn().unwrap();
        drop(cmd);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let reader = std::thread::spawn(move || {
            let mut f = File::from(master);
            let mut buf = [0u8; 512];
            // The read ends with EIO once every slave fd is closed.
            while let Ok(n @ 1..) = f.read(&mut buf) {
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Run {
            child,
            stderr: Output::Pty(seen, Some(reader)),
        }
    }

    /// `probe log=… STEPS…` as the command.
    fn probe(&self, steps: &[&str]) -> Vec<String> {
        let mut v = vec![
            locate::test_exe("probe").display().to_string(),
            "probe".to_owned(),
            format!("log={}", self.probe_log().display()),
        ];
        v.extend(steps.iter().map(|s| (*s).to_owned()));
        v
    }

    /// The single hold the daemon lists, if any.
    fn floor(&self) -> Option<u8> {
        let s = client::status(&self.inst).ok()?;
        s.status.holds.first().map(|h| h.floor)
    }
}

/// `-e … -- probe STEPS` as a flat argument list.
fn with(head: &[&str], cmd: &[String]) -> Vec<String> {
    head.iter()
        .map(|s| (*s).to_owned())
        .chain(cmd.iter().cloned())
        .collect()
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

enum Output {
    File(PathBuf),
    Pty(Arc<Mutex<Vec<u8>>>, Option<JoinHandle<()>>),
}

struct Run {
    child: Child,
    stderr: Output,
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

    /// Waits for the exit (at most 40 s) and returns the status and stderr.
    fn finish(self) -> (ExitStatus, String) {
        self.finish_within(Duration::from_secs(40))
    }

    fn finish_within(mut self, limit: Duration) -> (ExitStatus, String) {
        let pid = self.pid();
        assert!(
            wait_until(limit, || matches!(self.child.try_wait(), Ok(Some(_)))),
            "caff {pid} did not exit"
        );
        let status = self.child.wait().unwrap();
        (status, self.stderr_now())
    }

    fn stderr_now(&mut self) -> String {
        match &mut self.stderr {
            Output::File(p) => fs::read_to_string(p).unwrap_or_default(),
            Output::Pty(seen, h) => {
                if let Some(h) = h.take() {
                    h.join().unwrap();
                }
                String::from_utf8_lossy(&seen.lock().unwrap()).replace('\r', "")
            }
        }
    }

    /// The pty's output so far, without waiting for the end.
    fn seen(&self) -> String {
        match &self.stderr {
            Output::Pty(seen, _) => {
                String::from_utf8_lossy(&seen.lock().unwrap()).replace('\r', "")
            }
            Output::File(p) => fs::read_to_string(p).unwrap_or_default(),
        }
    }

    fn signal(&self, sig: i32) {
        proc::signal(self.pid(), sig).unwrap();
    }
}

const E_130: &str = "caff: Lid-Closed Mode (-e) needs the caffeinate2 helper, which is not \
                     installed.\ncaff: install it once with: caff helper install\n";

#[test]
fn t_e_no_socket_is_e_130_and_the_command_never_starts() {
    let env = Env::new("nosock");
    let cmd = env.probe(&["report"]);
    let (status, err) = env.caff(&strs(&with(&["-e", "--"], &cmd))).finish();
    assert_eq!(status.code(), Some(1));
    assert_eq!(err, E_130);
    assert_eq!(env.probe_said(), "");
}

#[test]
fn t_e_socket_mode_0000_is_e_132() {
    let env = Env::new("mode0");
    let listener = UnixListener::bind(&env.inst.socket).unwrap();
    fs::set_permissions(&env.inst.socket, fs::Permissions::from_mode(0o000)).unwrap();
    let (status, err) = env.caff(&["-e", "5"]).finish();
    drop(listener);
    assert_eq!(status.code(), Some(1));
    assert_eq!(
        err,
        "caff: Lid-Closed Mode is only available to administrator accounts.\n"
    );
}

/// A server that greets with `greeting` (raw bytes) and answers the first request with `reply`,
/// once per connection.
fn scripted(env: &Env, greeting: Vec<u8>, reply: Option<Message>) -> JoinHandle<()> {
    let listener = UnixListener::bind(&env.inst.socket).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming().take(1) {
            let Ok(mut conn) = conn else { return };
            let _ = conn.write_all(&greeting);
            if let Some(reply) = &reply {
                let _ = read_frame(&conn);
                let _ = conn.write_all(&frame(reply));
            }
        }
    })
}

/// One frame's body, read exactly, so nothing behind it is taken from the stream; `None` at its
/// end.
fn read_frame(mut conn: &UnixStream) -> Option<Vec<u8>> {
    let mut head = [0u8; 4];
    conn.read_exact(&mut head).ok()?;
    let mut body = vec![0u8; usize::try_from(u32::from_be_bytes(head)).ok()?];
    conn.read_exact(&mut body).ok()?;
    Some(body)
}

/// A DEV greeting of protocol `proto` from a build that is not this one.
fn greeting(proto: u32) -> Vec<u8> {
    frame(&Message::Hello(Greeting {
        proto,
        version: "1.0.0".into(),
        build: "0".repeat(64),
        instance: "dev".into(),
    }))
}

const E_134: &str =
    "caff: the installed helper does not match this caff. Update it with: caff helper install\n";

#[test]
fn t_e_greeting_of_another_proto_is_e_134() {
    let env = Env::new("proto");
    let server = scripted(&env, greeting(PROTO + 1), None);
    let (status, err) = env.caff(&["-e", "5"]).finish();
    let want = format!(
        "caff: the installed helper speaks protocol {}, but this caff needs protocol {PROTO}. \
         Update it with: caff helper install\n",
        PROTO + 1
    );
    assert_eq!((status.code(), err.as_str()), (Some(1), want.as_str()));
    server.join().unwrap();
}

#[test]
fn t_e_json_instead_of_a_greeting_is_e_134() {
    let env = Env::new("json");
    let server = scripted(&env, b"{\"version\":\"0.9.3\"}\n".to_vec(), None);
    let (status, err) = env.caff(&["-e", "5"]).finish();
    assert_eq!((status.code(), err.as_str()), (Some(1), E_134));
    server.join().unwrap();
}

#[test]
fn t_e_err_8_is_e_136() {
    let env = Env::new("err8");
    let server = scripted(
        &env,
        greeting(PROTO),
        Some(Refusal::Unavailable.message(Some(1))),
    );
    let (status, err) = env.caff(&["-e", "5"]).finish();
    assert_eq!(status.code(), Some(1));
    assert_eq!(
        err,
        "caff: the caffeinate2 helper could not read the sleep setting just now; try again.\n"
    );
    server.join().unwrap();
}

#[test]
fn t_e_low_battery_at_start_without_resume_is_e_140() {
    let mut env = Env::new("e140");
    env.put("power", "source=battery percent=14\n");
    env.settings("[lid_closed]\nresume = false\n");
    env.start_daemon();
    let cmd = env.probe(&["report"]);
    let (status, err) = env.caff(&strs(&with(&["-e", "--"], &cmd))).finish();
    assert_eq!(status.code(), Some(1));
    assert_eq!(
        err,
        "caff: Lid-Closed Mode cannot start: the battery is at 14% (limit 15%) and not \
         charging.\n"
    );
    assert_eq!(env.probe_said(), "", "the command never starts");
}

#[test]
fn t_e_low_battery_at_start_resumes_by_default_n_03_and_the_command_starts() {
    let mut env = Env::new("n03");
    env.put("power", "source=battery percent=14\n");
    env.start_daemon();
    let cmd = env.probe(&["report", "exit=4"]);
    let (status, err) = env.caff_tty(&strs(&with(&["-e", "--"], &cmd))).finish();
    assert_eq!(status.code(), Some(4));
    assert_eq!(
        err,
        "caff: Lid-Closed Mode paused: the battery is at 14% (limit 15%) and not charging. It \
         will resume when that clears.\n"
    );
    assert!(env.probe_said().starts_with("pid="));
}

#[test]
fn t_e_floor_off_is_granted() {
    let mut env = Env::new("off");
    env.put("power", "source=battery percent=14\n");
    env.settings("[lid_closed]\nbattery_floor = \"off\"\n");
    env.start_daemon();
    let cmd = env.probe(&["report"]);
    let (status, err) = env.caff(&strs(&with(&["-e", "--"], &cmd))).finish();
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
    assert!(env.probe_said().starts_with("pid="));
}

#[test]
fn t_e_power_drop_mid_run_is_w_01_and_mode_u_keeps_the_commands_status() {
    let mut env = Env::new("w01u");
    env.put("power", "source=ac percent=80\n");
    env.start_daemon();
    let cmd = env.probe(&["sleep=1500", "exit=6"]);
    let run = env.caff(&strs(&with(&["-e", "--no-resume", "--"], &cmd)));
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    env.put("power", "source=battery percent=14\n");
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(6));
    assert_eq!(
        err,
        "caff: Lid-Closed Mode stopped: the battery reached 15%.\n"
    );
}

#[test]
fn t_e_power_drop_in_mode_n_exits_3() {
    let mut env = Env::new("w01n");
    env.put("power", "source=ac percent=80\n");
    env.start_daemon();
    let run = env.caff(&["-e", "--no-resume", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    env.put("power", "source=battery percent=14\n");
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(3));
    assert_eq!(
        err,
        "caff: Lid-Closed Mode stopped: the battery reached 15%.\n"
    );
}

#[test]
fn t_e_with_resume_a_power_drop_is_n_03_then_n_04() {
    let mut env = Env::new("n04");
    env.put("power", "source=ac percent=80\n");
    env.settings("[lid_closed]\nresume = true\n");
    env.start_daemon();
    let run = env.caff_tty(&["-e", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    env.put("power", "source=battery percent=14\n");
    assert!(wait_until(Duration::from_secs(5), || !env.setting()));
    // The "Lid-Closed Mode paused" notice reads the charge when it is printed, so the charge stays
    // low until it is.
    assert!(wait_until(Duration::from_secs(5), || run
        .seen()
        .contains("paused")));
    env.put("power", "source=ac percent=80\n");
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    std::thread::sleep(ms(300));
    run.signal(libc::SIGTERM);
    let (status, err) = run.finish();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "mode N dies by TERM");
    assert_eq!(
        err,
        "caff: keeping this Mac awake (Lid-Closed Mode) for 30s. Press Ctrl-C to stop.\ncaff: \
         Lid-Closed Mode paused: the battery is at 14% (limit 15%) and not charging. It will \
         resume when that clears.\ncaff: Lid-Closed Mode resumed.\n"
    );
}

#[test]
fn t_e_sleep_setting_cleared_by_hand_is_w_02() {
    let mut env = Env::new("w02");
    env.start_daemon();
    let run = env.caff(&["-e", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    env.put("SleepDisabled", "0\n");
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(3));
    assert_eq!(
        err,
        "caff: Lid-Closed Mode stopped: sleep was turned back on with pmset.\n"
    );
}

#[test]
fn t_e_helper_restarted_reconnects_with_the_remaining_deadline() {
    let mut env = Env::new("reconn");
    env.start_daemon();
    let run = env.caff(&["-e", "40"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    std::thread::sleep(ms(1_500));
    env.stop_daemon();
    env.start_daemon();
    let mut deadline = None;
    assert!(wait_until(Duration::from_secs(10), || {
        deadline = client::status(&env.inst)
            .ok()
            .and_then(|s| s.status.holds.first().and_then(|h| h.deadline));
        deadline.is_some()
    }));
    // Wall-clock seconds at which the reconnected hold ends: under 40 s from its start.
    let left = deadline.unwrap().saturating_sub(clock::wall_secs());
    assert!(left < 39 && left > 30, "{left}");
    drop(run);
}

#[test]
fn t_e_helper_kept_down_past_the_clients_budget_is_w_03() {
    let mut env = Env::new("w03");
    env.start_daemon();
    let run = env.caff(&["-e", "120"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    // The daemon writes the setting a moment before it sends `STATE active`, in the same turn
    // of its loop; a STATUS it answers comes after that turn. Killed in between, caff's hold
    // would fail before its first event (exit 1), not after it ("the helper went away and did
    // not come back").
    assert!(client::status(&env.inst).is_ok());
    env.stop_daemon();
    let _ = fs::remove_file(&env.inst.socket);
    let (status, err) = run.finish();
    assert_eq!(
        (status.code(), err.as_str()),
        (
            Some(3),
            "caff: Lid-Closed Mode stopped: the helper went away and did not come back.\n"
        )
    );
}

#[test]
fn t_e_kill_9_caff_ends_the_hold_at_once() {
    let mut env = Env::new("kill9");
    env.start_daemon();
    let run = env.caff(&["-e", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    run.signal(libc::SIGKILL);
    let killed = clock::monotonic();
    assert!(wait_until(Duration::from_secs(2), || env
        .log()
        .contains("ended reason=closed")));
    let took = clock::monotonic().saturating_sub(killed);
    assert!(took < ms(150), "{took:?}");
}

#[test]
fn t_e_stopped_caff_hold_ends_at_its_deadline() {
    let mut env = Env::new("stop");
    env.start_daemon();
    let started = clock::monotonic();
    let run = env.caff(&["-e", "2"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    run.signal(libc::SIGSTOP);
    assert!(wait_until(Duration::from_secs(5), || env
        .log()
        .contains("ended reason=deadline")));
    let at = clock::monotonic().saturating_sub(started);
    assert!(at >= ms(1_900) && at < ms(3_500), "{at:?}");
    run.signal(libc::SIGCONT);
    let (status, _) = run.finish();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn t_e_tray_toml_floor_30_reaches_the_hold() {
    let mut env = Env::new("floor30");
    env.settings("[lid_closed]\nbattery_floor = 30\n");
    env.start_daemon();
    let run = env.caff(&["-e", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    assert_eq!(env.floor(), Some(30));
    drop(run);
}

#[test]
fn t_e_bad_floor_is_w_04_and_the_default_floor() {
    let mut env = Env::new("w04");
    env.settings("[lid_closed]\nbattery_floor = 300\n");
    env.start_daemon();
    let mut run = env.caff(&["-e", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    assert_eq!(env.floor(), Some(15));
    let err = run.stderr_now();
    let path = env.dir.join("tray/config.toml");
    let head = format!("caff: {}: lid_closed.battery_floor: ", path.display());
    assert!(
        err.starts_with(&head)
            && err.ends_with("; using the default.\n")
            && err.lines().count() == 1,
        "{err}"
    );
}

#[test]
fn t_e_syntax_error_is_w_06_and_the_default_floor() {
    let mut env = Env::new("w06");
    env.settings("[lid_closed]\nbattery_floor = 30\nresume =\n");
    env.start_daemon();
    let mut run = env.caff(&["-e", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    assert_eq!(env.floor(), Some(15));
    let err = run.stderr_now();
    let head = format!("caff: {}: ", env.dir.join("tray/config.toml").display());
    assert!(
        err.starts_with(&head) && err.ends_with("; using the default Lid-Closed Mode limits.\n"),
        "{err}"
    );
}

#[test]
fn t_fd_01_closed_stderr_gets_no_protocol_bytes() {
    let mut env = Env::new("fd01");
    env.start_daemon();
    let cmd = env.probe(&["report"]);
    let run = env.caff_with(&strs(&with(&["-e", "--"], &cmd)), |c| {
        c.env(CLOSE, "2");
    });
    let (status, _) = run.finish();
    assert_eq!(status.code(), Some(0));
    let report = env.probe_said();
    assert!(
        report.ends_with(" fds=0,1\n"),
        "the command sees fd 2 closed: {report}"
    );
    assert!(!env.log().contains("bad-request"), "{}", env.log());
}

/// The kind of each of `pid`'s fds 0-2 (`PROX_FDTYPE_*`), `None` when closed.
fn stdio_kinds(pid: i32) -> [Option<u32>; 3] {
    let fds = procfd::fds(pid).unwrap_or_else(|| panic!("proc_pidinfo({pid})"));
    let mut kinds = [None; 3];
    for f in &fds {
        if let Some(slot) = usize::try_from(f.proc_fd).ok().filter(|&s| s < 3) {
            kinds[slot] = Some(f.proc_fdtype);
        }
    }
    kinds
}

#[test]
fn t_fd_01_closed_stdin_and_stderr_never_become_caffs_kqueue_or_socket() {
    let mut env = Env::new("fd01b");
    env.start_daemon();
    let cmd = env.probe(&["report", "sleep=1500"]);
    let run = env.caff_with(&strs(&with(&["-e", "--"], &cmd)), |c| {
        c.env(CLOSE, "0,2");
    });
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    let vnode = u32::try_from(libc::PROX_FDTYPE_VNODE).ok();
    // 0 and 2 are kept taken by plain files (the /dev/null placeholders), so the kqueue and the
    // hold socket land above 2 and no message to stderr can reach the helper.
    let kinds = stdio_kinds(run.pid());
    assert_eq!([kinds[0], kinds[2]], [vnode, vnode], "{kinds:?}");
    let (status, _) = run.finish();
    assert_eq!(status.code(), Some(0));
    assert!(
        env.probe_said().ends_with(" fds=1\n"),
        "{}",
        env.probe_said()
    );
}

// The command gets the fds its caller gave caff (`caff make 3>log` gives make fd 3), and never
// caff's own: not the kqueue, not the hold socket.
#[test]
fn t_fd_02_entirely_command_sees_the_callers_fds_only() {
    let mut env = Env::new("fd02");
    env.start_daemon();
    let cmd = env.probe(&["report"]);
    let args = with(&["-e", "--"], &cmd);
    let log = env.dir.join("fd3.log");
    let mut sh = Command::new("/bin/sh");
    sh.arg("-c")
        .arg("exec \"$0\" \"$@\" 3>\"$FD3_LOG\" 4</dev/null 5</dev/null")
        .arg(std::env::current_exe().unwrap())
        .args(ROLE_ARGS)
        .env(ROLE, "caff")
        .env(KEEP_FDS, "3,4,5")
        .env(DIR, &env.dir)
        .env(ARGS, args.join(&SEP.to_string()))
        .env("FD3_LOG", &log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    assert_eq!(sh.status().unwrap().code(), Some(0));
    let report = env.probe_said();
    assert!(report.ends_with(" fds=0,1,2,3,4,5\n"), "{report}");
}

// What `caff make 3>log` relies on: a shell command finds fd 3 open and writes through it, and
// finds no fd caff opened for itself.
#[test]
fn t_fd_02_a_shell_command_writes_to_the_callers_fd_3() {
    let mut env = Env::new("fd02sh");
    env.start_daemon();
    let script = "[ -e /dev/fd/3 ] && [ ! -e /dev/fd/4 ] && echo inherited >&3";
    let args = ["-e", "--", "/bin/sh", "-c", script];
    let log = env.dir.join("fd3.log");
    let mut sh = Command::new("/bin/sh");
    sh.arg("-c")
        .arg("exec \"$0\" \"$@\" 3>\"$FD3_LOG\"")
        .arg(std::env::current_exe().unwrap())
        .args(ROLE_ARGS)
        .env(ROLE, "caff")
        .env(KEEP_FDS, "3")
        .env(DIR, &env.dir)
        .env(ARGS, args.join(&SEP.to_string()))
        .env("FD3_LOG", &log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    assert_eq!(sh.status().unwrap().code(), Some(0));
    assert_eq!(fs::read_to_string(&log).unwrap(), "inherited\n");
}

// `caff start -e`'s detached process: it records itself once the hold is granted, `caff stop`
// finds it by that record and ends it with TERM, and it releases the hold and its record.
#[test]
fn session_records_itself_and_caff_stop_ends_it() {
    let mut env = Env::new("session");
    env.start_daemon();
    let ctx = context(&env.dir);
    let run = env.caff(&["__session", "-e", "30"]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    let mut all = Vec::new();
    assert!(wait_until(Duration::from_secs(5), || {
        all = sessions::records(&ctx.user.sessions);
        !all.is_empty()
    }));
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].pid, run.pid());
    assert!(all[0].alive());
    assert_eq!(all[0].keeps, ["Lid-Closed Mode"]);
    let stop = session_cmd::stop(&StopArgs::default(), &ctx, true);
    assert_eq!(stop, std::process::ExitCode::SUCCESS);
    let (status, err) = run.finish();
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
    assert_eq!(sessions::records(&ctx.user.sessions).len(), 0);
    assert!(wait_until(Duration::from_secs(5), || !env.setting()));
}

#[test]
fn parent_exit_status_passes_through() {
    let mut env = Env::new("status");
    env.start_daemon();
    let cmd = env.probe(&["exit=7"]);
    let (status, err) = env.caff(&strs(&with(&["-e", "--"], &cmd))).finish();
    assert_eq!((status.code(), err.as_str()), (Some(7), ""));
    assert!(
        wait_until(Duration::from_secs(2), || !env.setting()),
        "released"
    );
}

#[test]
fn parent_death_by_signal_is_reraised() {
    let mut env = Env::new("usr1");
    env.start_daemon();
    let cmd = env.probe(&["kill=USR1"]);
    let (status, _) = env.caff(&strs(&with(&["-e", "--"], &cmd))).finish();
    assert_eq!(status.signal(), Some(libc::SIGUSR1));
}

#[test]
fn parent_reraised_int_kills_even_with_int_blocked_in_the_inherited_mask() {
    let mut env = Env::new("blocked");
    env.start_daemon();
    let cmd = env.probe(&["unblock=INT", "kill=INT"]);
    let run = env.caff_with(&strs(&with(&["-e", "--"], &cmd)), |c| {
        c.env(BLOCK_INT, "1");
    });
    let (status, err) = run.finish();
    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "{status:?} {err} {}",
        env.probe_said()
    );
}

#[test]
fn parent_without_a_tty_forwards_int_once() {
    let mut env = Env::new("int");
    env.start_daemon();
    let cmd = env.probe(&["trap=INT:300:5", "report", "sleep=5000"]);
    let run = env.caff(&strs(&with(&["-e", "--"], &cmd)));
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    run.signal(libc::SIGINT);
    let (status, _) = run.finish();
    assert_eq!(status.code(), Some(5));
    assert!(
        env.probe_said().ends_with("\ngot INT\n"),
        "{}",
        env.probe_said()
    );
}

#[test]
fn parent_term_reaches_the_command_once_and_caff_dies_by_it() {
    let mut env = Env::new("term");
    env.start_daemon();
    let cmd = env.probe(&["trap=TERM:0:9", "report", "sleep=5000"]);
    let run = env.caff(&strs(&with(&["-e", "--"], &cmd)));
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    run.signal(libc::SIGTERM);
    let (status, _) = run.finish();
    assert_eq!(status.code(), Some(9));
    assert!(
        env.probe_said().ends_with("\ngot TERM\n"),
        "{}",
        env.probe_said()
    );

    fs::remove_file(env.probe_log()).unwrap();
    let cmd = env.probe(&["report", "sleep=5000"]);
    let run = env.caff(&strs(&with(&["-e", "--"], &cmd)));
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    run.signal(libc::SIGTERM);
    let (status, _) = run.finish();
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}

/// `ps -o stat=`: `T` while stopped.
fn stopped(pid: i32) -> bool {
    Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains('T'))
}

#[test]
fn parent_a_stopped_command_stops_caff_and_continues_with_it() {
    let mut env = Env::new("tstp");
    env.start_daemon();
    let cmd = env.probe(&["kill=TSTP", "exit=0"]);
    // A process group of its own whose parent (this test) is outside it, so it is not orphaned
    // and a TSTP is not discarded.
    let run = env.caff_with(&strs(&with(&["-e", "--"], &cmd)), |c| {
        c.process_group(0);
    });
    assert!(
        wait_until(Duration::from_secs(5), || stopped(run.pid())),
        "caff stopped"
    );
    assert!(env.setting(), "the hold stays while stopped");
    run.signal(libc::SIGCONT);
    let (status, _) = run.finish();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn banner_only_on_a_tty() {
    let mut env = Env::new("banner");
    env.start_daemon();
    let run = env.caff_tty(&["-e", "1"]);
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(0));
    assert_eq!(
        err,
        "caff: keeping this Mac awake (Lid-Closed Mode) for 1s. Press Ctrl-C to stop.\n"
    );
    let (status, err) = env.caff(&["-e", "1"]).finish();
    assert_eq!(
        (status.code(), err.as_str()),
        (Some(0), ""),
        "silent on a file"
    );
}

#[test]
fn n_01_when_reached_with_a_command_only_on_a_tty() {
    let mut env = Env::new("n01");
    env.start_daemon();
    let cmd = env.probe(&["sleep=2500", "exit=0"]);
    let name = locate::test_exe("probe")
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let run = env.caff_tty(&strs(&with(&["-e", "1", "--"], &cmd)));
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    assert!(
        wait_until(Duration::from_secs(4), || !env.setting()),
        "released at 1 s"
    );
    let (status, err) = run.finish();
    assert_eq!(status.code(), Some(0), "caff waited for the command");
    assert_eq!(
        err,
        format!(
            "caff: time limit reached; no longer keeping the Mac awake ({name} is still \
             running).\n"
        )
    );
    let (status, err) = env.caff(&strs(&with(&["-e", "1", "--"], &cmd))).finish();
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
}

#[test]
fn w_option_ends_mode_n_and_names_the_hold() {
    let mut env = Env::new("wait");
    env.start_daemon();
    let mut sleeper = Command::new("/bin/sleep").arg("1").spawn().unwrap();
    let pid = sleeper.id().to_string();
    let run = env.caff(&["-e", "-w", &pid]);
    assert!(wait_until(Duration::from_secs(5), || env.setting()));
    let holds = client::status(&env.inst).unwrap().status.holds;
    assert_eq!(holds[0].name, format!("caff: -w {pid}"));
    assert_eq!(holds[0].pid, Some(i32::try_from(sleeper.id()).unwrap()));
    sleeper.wait().unwrap();
    let (status, err) = run.finish();
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
}

#[test]
fn t_e_stale_build_is_n_02_on_a_tty_only() {
    let env = Env::new("stale");
    granting(&env, granted());
    // caff compares the helper's build id with its own when an install source is next to its
    // executable: a link to this binary beside a `caffeinate2-helper` file, against a server that
    // greets as another build.
    let bin = env.dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("cli_lid_closed");
    let me = std::env::current_exe().unwrap();
    if fs::hard_link(&me, &exe).is_err() {
        fs::copy(&me, &exe).unwrap();
    }
    fs::write(bin.join("caffeinate2-helper"), "not this build\n").unwrap();
    let cmd = env.probe(&["exit=0"]);
    let args = with(&["-e", "--"], &cmd);
    let (status, err) = env.caff_tty_from(&exe, &strs(&args)).finish();
    assert_eq!(status.code(), Some(0), "the run continues");
    assert_eq!(
        err,
        "caff: note: the installed helper is from a different build. Update it with: caff \
         helper install\n"
    );
    let mut run = spawn_role_from(&exe, "caff", &env.dir);
    let out = run
        .env(ARGS, args.join(&SEP.to_string()))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "", "silent on a pipe");
}

/// A server, from another build, that grants every hold: after the greeting and the first
/// request it sends each message of `script` after its delay, then keeps the connection until
/// caff closes it.
fn granting(env: &Env, script: Vec<(Duration, Message)>) {
    let listener = UnixListener::bind(&env.inst.socket).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let _ = conn.write_all(&greeting(PROTO));
            let messages = script.clone();
            std::thread::spawn(move || {
                let _ = read_frame(&conn);
                for (delay, m) in messages {
                    std::thread::sleep(delay);
                    let _ = conn.write_all(&frame(&m));
                }
                let _ = (&conn).read_to_end(&mut Vec::new());
            });
        }
    });
}

/// `Ok` and `State` active for the first hold on a connection, id 1.
fn granted() -> Vec<(Duration, Message)> {
    vec![
        (Duration::ZERO, Message::Ok { hold: 1 }),
        (
            Duration::ZERO,
            Message::State {
                hold: 1,
                paused: None,
            },
        ),
    ]
}

#[test]
fn mode_n_ends_at_when_on_caffs_own_timer_when_the_helper_never_ends_the_hold() {
    let env = Env::new("owntimer");
    granting(&env, granted());
    let started = clock::monotonic();
    let (status, err) = env.caff(&["-e", "1"]).finish_within(Duration::from_secs(5));
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
    assert!(clock::monotonic().saturating_sub(started) >= ms(900));
}

#[test]
fn mode_u_takes_the_helpers_deadline_as_when_reached() {
    let env = Env::new("helperdl");
    let mut script = granted();
    script.push((
        ms(300),
        Message::Ended {
            hold: 1,
            reason: End::Deadline,
        },
    ));
    granting(&env, script);
    let cmd = env.probe(&["sleep=1500", "exit=0"]);
    let (status, err) = env
        .caff_tty(&strs(&with(&["-e", "30", "--"], &cmd)))
        .finish();
    assert_eq!(status.code(), Some(0));
    assert_eq!(err, n_01());
}

#[test]
fn n_01_once_when_the_first_event_is_the_deadline() {
    let env = Env::new("n01once");
    granting(
        &env,
        vec![
            (Duration::ZERO, Message::Ok { hold: 1 }),
            (
                Duration::ZERO,
                Message::Ended {
                    hold: 1,
                    reason: End::Deadline,
                },
            ),
        ],
    );
    let cmd = env.probe(&["report", "exit=0"]);
    let (status, err) = env
        .caff_tty(&strs(&with(&["-e", "30", "--"], &cmd)))
        .finish();
    assert_eq!(status.code(), Some(0));
    assert_eq!(err, n_01());
    assert!(
        env.probe_said().starts_with("pid="),
        "the command still runs"
    );
}

/// A hold that ends as soon as it is granted, here by `pmset`, ends mode N as an end mid-run does
/// (status 3), and mode U still runs its command.
fn ended_at_once() -> Vec<(Duration, Message)> {
    vec![
        (Duration::ZERO, Message::Ok { hold: 1 }),
        (
            Duration::ZERO,
            Message::Ended {
                hold: 1,
                reason: End::Override,
            },
        ),
    ]
}

const W_02: &str = "caff: Lid-Closed Mode stopped: sleep was turned back on with pmset.\n";

#[test]
fn mode_n_ended_as_the_first_event_exits_3() {
    let env = Env::new("endedn");
    granting(&env, ended_at_once());
    let (status, err) = env.caff(&["-e", "30"]).finish();
    assert_eq!((status.code(), err.as_str()), (Some(3), W_02));
}

#[test]
fn mode_u_ended_as_the_first_event_still_runs_the_command() {
    let env = Env::new("endedu");
    granting(&env, ended_at_once());
    let cmd = env.probe(&["report", "exit=5"]);
    let (status, err) = env.caff(&strs(&with(&["-e", "30", "--"], &cmd))).finish();
    assert_eq!((status.code(), err.as_str()), (Some(5), W_02));
    assert!(env.probe_said().starts_with("pid="));
}

fn n_01() -> String {
    let name = locate::test_exe("probe")
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    format!(
        "caff: time limit reached; no longer keeping the Mac awake ({name} is still running).\n"
    )
}

#[test]
fn a_message_into_a_dead_pipe_does_not_kill_caff() {
    let mut env = Env::new("epipe");
    env.start_daemon();
    // Not every write into a dead pipe raises SIGPIPE at once (about 1 in 20 here did not), so a
    // few runs.
    for _ in 0..5 {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let (status, _) = env
            .caff_with(&["-e", "--", "caff-no-such-command-x"], |c| {
                c.stderr(writer);
            })
            .finish();
        assert_eq!(status.code(), Some(127), "{status:?}");
    }
}

/// T-SIG-08 for caff: the command sees the dispositions caff was started with.
#[test]
fn t_sig_08_dispositions_reach_the_command_as_inherited() {
    let mut env = Env::new("sig08");
    env.start_daemon();
    // `PIPE_IGN` stands in for an inherited ignored SIGPIPE, which the role's std start-up hides.
    let cases: [(&str, bool, &str); 4] = [
        ("", false, "INT=dfl QUIT=dfl PIPE=dfl HUP=dfl CHLD=dfl"),
        ("", true, "INT=dfl QUIT=dfl PIPE=ign HUP=dfl CHLD=dfl"),
        (
            "trap '' HUP; ",
            false,
            "INT=dfl QUIT=dfl PIPE=dfl HUP=ign CHLD=dfl",
        ),
        (
            "trap '' INT; ",
            false,
            "INT=ign QUIT=dfl PIPE=dfl HUP=dfl CHLD=dfl",
        ),
    ];
    for (pre, pipe_ign, want) in cases {
        let _ = fs::remove_file(env.probe_log());
        let args = with(&["-e", "--"], &env.probe(&["report"]));
        let mut sh = Command::new("/bin/sh");
        sh.arg("-c")
            .arg(format!("{pre}exec \"$0\" \"$@\""))
            .arg(std::env::current_exe().unwrap())
            .args(ROLE_ARGS)
            .env(ROLE, "caff")
            .env(DIR, &env.dir)
            .env(ARGS, args.join(&SEP.to_string()))
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if pipe_ign {
            sh.env(PIPE_IGN, "1");
        }
        assert_eq!(sh.status().unwrap().code(), Some(0));
        assert!(
            env.probe_said().contains(want),
            "{pre:?} {pipe_ign}: {}",
            env.probe_said()
        );
    }
}

fn exited(child: &mut Child, limit: Duration) -> ExitStatus {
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

impl Env {
    /// The caff role with `args`, to run on a pty or from a shell.
    fn caff_role(&self, exe: &Path, args: &[String]) -> Command {
        let mut cmd = Command::new(exe);
        cmd.env(ROLE, "caff")
            .env(DIR, &self.dir)
            .env(ARGS, args.join(&SEP.to_string()));
        cmd
    }
}

#[test]
fn parent_on_a_tty_ctrl_c_kills_the_command_and_caff_dies_the_same_way() {
    let mut env = Env::new("ctrlc");
    env.start_daemon();
    let me = std::env::current_exe().unwrap();
    let args = with(&["-e", "--"], &env.probe(&["report", "sleep=5000"]));
    let mut cmd = env.caff_role(&me, &args);
    cmd.args(ROLE_ARGS);
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Null);
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    pty.typed(b"\x03");
    assert_eq!(
        exited(&mut child, Duration::from_secs(5)).signal(),
        Some(libc::SIGINT)
    );

    // A command that handles ^C: caff, in the foreground, does not send it a second INT and
    // exits with the command's status once it is done.
    fs::remove_file(env.probe_log()).unwrap();
    let args = with(
        &["-e", "--"],
        &env.probe(&["note=INT", "report", "sleep=1500", "exit=5"]),
    );
    let mut cmd = env.caff_role(&me, &args);
    cmd.args(ROLE_ARGS);
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Null);
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    pty.typed(b"\x03");
    assert_eq!(exited(&mut child, Duration::from_secs(5)).code(), Some(5));
    assert_eq!(
        env.probe_said().matches("got INT").count(),
        1,
        "INT once: {}",
        env.probe_said()
    );
}

#[test]
fn parent_on_a_tty_ctrl_c_in_a_script_stops_the_script() {
    let mut env = Env::new("script");
    env.start_daemon();
    let args = with(&["-e", "--"], &env.probe(&["report", "sleep=3000"]));
    let mut cmd = env.caff_role(Path::new("/bin/bash"), &args);
    cmd.arg("-c")
        .arg("\"$0\" \"$@\" >/dev/null; echo continued >&2")
        .arg(std::env::current_exe().unwrap())
        .args(ROLE_ARGS);
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Null);
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    std::thread::sleep(ms(500));
    pty.typed(b"\x03");
    exited(&mut child, Duration::from_secs(5));
    std::thread::sleep(ms(100));
    assert!(!pty.seen().contains("continued"), "{}", pty.seen());
}

#[test]
fn parent_on_a_tty_a_stopped_command_gives_the_shell_its_prompt_back() {
    let mut env = Env::new("jobs");
    env.start_daemon();
    let args = with(
        &["-e", "--"],
        &env.probe(&["report", "kill=TSTP", "sleep=1000", "exit=0"]),
    );
    let mut cmd = env.caff_role(Path::new("/bin/bash"), &args);
    cmd.args(["--norc", "--noprofile", "-i"])
        .env("PS1", "PROMPT> ")
        .env("CAFF_E_EXE", std::env::current_exe().unwrap());
    let (mut child, mut pty) = on_ctty(cmd, Stdout::Null);
    assert!(wait_until(Duration::from_secs(5), || pty
        .seen()
        .contains("PROMPT> ")));
    pty.typed(format!("\"$CAFF_E_EXE\" {} >/dev/null\n", ROLE_ARGS.join(" ")).as_bytes());
    assert!(wait_until(Duration::from_secs(10), || env
        .probe_said()
        .contains("pid=")));
    assert!(
        wait_until(Duration::from_secs(1), || pty.seen().contains("Stopped")),
        "{}",
        pty.seen()
    );
    pty.typed(b"fg\n");
    pty.typed(b"echo rc=$? >&2\n");
    assert!(
        wait_until(Duration::from_secs(5), || pty.seen().contains("rc=0")),
        "{}",
        pty.seen()
    );
    pty.typed(b"exit\n");
    exited(&mut child, Duration::from_secs(5));
}

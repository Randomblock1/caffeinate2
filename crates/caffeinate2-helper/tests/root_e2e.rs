//! Root end-to-end tests: install the real helper and toggle the real `SleepDisabled`. Every test
//! is `#[ignore]` and also requires `CAFFEINATE2_ROOT_E2E=1` and euid 0; only the CI `root-e2e`
//! job and `scripts/root-e2e.sh` run them.
//!
//! The only test that names the PROD paths and spawns the release bins, on purpose. Without
//! `CAFFEINATE2_ROOT_E2E=1` it returns at once, so the CI `live` job's `--ignored` run passes it;
//! with it, it refuses a debug build, a non-root user, an existing helper plist (0.9 or 1.0) and a
//! running menu bar app. The eight steps share one machine state, so they run in order inside one
//! test.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use caffeinate2_helper::daemon::short_build;
use caffeinate2_ipc::client;
use caffeinate2_ipc::proto::{
    BUILD_ID, End, FrameDecoder, Greeting, HoldSpec, Message, Request, frame,
};
use caffeinate2_sys::paths::{Instance, InstanceKind};
use caffeinate2_sys::{clock, user};
use caffeinate2_test_support::wait::poll_until;

const LABEL: &str = "com.randomblock1.caffeinate2.helper";
const JOB: &str = "system/com.randomblock1.caffeinate2.helper";
const PLIST: &str = "/Library/LaunchDaemons/com.randomblock1.caffeinate2.helper.plist";
const BINARY: &str = "/Library/PrivilegedHelperTools/caffeinate2-helper";
const SOCKET: &str = "/var/run/caffeinate2-helper.sock";
const RECORD: &str = "/var/db/caffeinate2-helper.owned";
const OLD_BINARY: &str = "/Library/PrivilegedHelperTools/com.randomblock1.caffeinate2.helper";
const OLD_SOCKET: &str = "/var/run/caffeinate2.sock";
const OLD_LOCK: &str = "/var/db/caffeinate2.lock";
const HELPER: &str = env!("CARGO_BIN_EXE_caffeinate2-helper");
/// How long a daemon restarted with the record present waits for its clients.
const GRACE: Duration = Duration::from_secs(20);
/// Step 5: a hand clear ends an owned hold with `Ended{override}` within 5 s.
const OVERRIDE_WITHIN: Duration = Duration::from_secs(5);

#[test]
#[ignore = "root: installs the real helper and changes SleepDisabled (CAFFEINATE2_ROOT_E2E=1, euid 0)"]
fn t6_root_e2e() {
    if std::env::var_os("CAFFEINATE2_ROOT_E2E").is_none_or(|v| v != "1") {
        eprintln!("root_e2e: skipped; it runs only with CAFFEINATE2_ROOT_E2E=1 as root");
        return;
    }
    assert!(
        release_build(),
        "a debug build is the DEV instance; build with --release"
    );
    assert_eq!(user::euid(), 0, "root_e2e must run as root");
    assert!(
        fs::symlink_metadata(PLIST).is_err(),
        "a caffeinate2 helper plist exists; root_e2e runs only on a machine without one"
    );
    assert!(
        !run("/usr/bin/pgrep", &["-x", "caffeinate2-tray"])
            .status
            .success(),
        "a caffeinate2-tray runs; quit it first"
    );
    let _restore = Restore {
        setting: sleep_disabled(),
    };
    pmset_disablesleep(false);

    step1_install();
    step2_hold_while_a_command_runs();
    step3_sigkill_of_the_client();
    step4_sigkill_of_the_daemon();
    step5_hand_changes();
    step6_a_synthetic_09_install_is_removed();
    step7_a_09_ledger_without_its_marker_keeps_a_manual_disable();
    step8_uninstall_with_a_live_hold();
}

/// `caff`, from beside this package's helper binary. It is a bin of the caffeinate2 package, so
/// Cargo gives this test no `CARGO_BIN_EXE_caff`; `cargo build --release -p caffeinate2 -p
/// caffeinate2-helper` (as `scripts/root-e2e.sh` and CI run it) puts both in the same target
/// directory.
fn caff_bin() -> &'static str {
    static CAFF: OnceLock<String> = OnceLock::new();
    CAFF.get_or_init(|| {
        let path = Path::new(HELPER).with_file_name("caff");
        assert!(
            path.is_file(),
            "{} is missing; build it first: cargo build --release --locked -p caffeinate2",
            path.display()
        );
        path.to_str().expect("a UTF-8 target directory").to_owned()
    })
}

fn release_build() -> bool {
    !cfg!(debug_assertions)
}

/// Puts the machine back, also when a step panics: no helper, no 0.9 leftovers, the original
/// setting.
struct Restore {
    setting: bool,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = run(caff_bin(), &["helper", "uninstall"]);
        for path in [OLD_LOCK, OLD_BINARY, OLD_SOCKET] {
            let _ = fs::remove_file(path);
        }
        let _ = run("/usr/sbin/dseditgroup", &["-o", "delete", "caffeinate2"]);
        pmset_disablesleep(self.setting);
    }
}

/// Step 1: install from the release build; the greeting, the job, the files. The socket's mode
/// and owner are printed because whether launchd applies the plist's Sockets keys is unverified.
fn step1_install() {
    let out = run(caff_bin(), &["helper", "install"]);
    assert!(out.status.success(), "install: {out:?}");
    // The helper built from this source tree greets with this tree's compile-time build id.
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains(&format!(
            "Installed caffeinate2-helper 1.0.0 (build {}).",
            short_build(BUILD_ID)
        )),
        "{said}"
    );
    let greeting = greet();
    assert_eq!(greeting.instance, "prod");
    assert_eq!(greeting.build, BUILD_ID);
    assert!(run("/bin/launchctl", &["print", JOB]).status.success());

    let golden = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../caffeinate2-ipc/tests/golden/plists/helper.plist");
    assert_eq!(fs::read(PLIST).unwrap(), fs::read(golden).unwrap());
    for (path, mode) in [(PLIST, 0o644), (BINARY, 0o755)] {
        let meta = fs::symlink_metadata(path).unwrap();
        assert!(meta.file_type().is_file(), "{path}");
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o7777),
            (0, 0, mode),
            "{path}"
        );
    }
    let socket = fs::symlink_metadata(SOCKET).unwrap();
    assert!(socket.file_type().is_socket());
    eprintln!(
        "root_e2e: {SOCKET} is uid {} gid {} mode {:o} (§12: the plist asks 0:80 0660)",
        socket.uid(),
        socket.gid(),
        socket.permissions().mode() & 0o7777
    );

    // A second install finds the helper current: it asks nothing and changes nothing.
    let again = run(caff_bin(), &["helper", "install"]);
    assert!(again.status.success());
    assert_eq!(
        String::from_utf8_lossy(&again.stdout),
        "caffeinate2-helper is already installed and current.\n"
    );
}

/// Step 2: `caff -e -- sleep 3`: the setting is 1 during the run and 0 within 1 s after.
fn step2_hold_while_a_command_runs() {
    let mut caff = spawn(caff_bin(), &["-e", "--", "sleep", "3"]);
    assert!(
        wait_until(Duration::from_secs(3), sleep_disabled),
        "never disabled"
    );
    assert!(caff.wait().unwrap().success());
    assert!(wait_until(Duration::from_secs(1), || !sleep_disabled()));
}

/// Step 3: SIGKILL of the client: 0 within 1 s.
fn step3_sigkill_of_the_client() {
    let mut caff = spawn(caff_bin(), &["-e", "--", "sleep", "29"]);
    assert!(wait_until(Duration::from_secs(3), sleep_disabled));
    caff.kill().unwrap();
    let _ = caff.wait();
    assert!(wait_until(Duration::from_secs(1), || !sleep_disabled()));
    let _ = run("/usr/bin/pkill", &["-f", "^sleep 29$"]);
}

/// Step 4: SIGKILL of the daemon during a hold: the setting stays 1 and the record stays while
/// launchd restarts it and the client reconnects; after the client ends, 0 and no record.
/// Sampling runs past the restarted daemon's 20 s grace, which ends the disable unless the client
/// came back, and STATUS must then list the client's hold.
fn step4_sigkill_of_the_daemon() {
    let mut caff = spawn(caff_bin(), &["-e", "--", "sleep", "40"]);
    assert!(wait_until(Duration::from_secs(3), sleep_disabled));
    assert!(
        run("/bin/launchctl", &["kill", "SIGKILL", JOB])
            .status
            .success()
    );
    let start = clock::monotonic();
    while clock::monotonic().saturating_sub(start) < GRACE + Duration::from_secs(2) {
        assert!(
            sleep_disabled(),
            "the setting dropped while the daemon restarted"
        );
        assert!(
            present(RECORD),
            "the record went while the daemon restarted"
        );
        assert!(
            caff.try_wait().unwrap().is_none(),
            "caff ended during the restart"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = client::status(&prod()).expect("STATUS after the restart");
    assert!(
        status
            .status
            .holds
            .iter()
            .any(|h| h.client_pid.cast_unsigned() == caff.id()),
        "caff's hold did not come back: {:?}",
        status.status.holds
    );
    assert!(caff.wait().unwrap().success());
    assert!(wait_until(Duration::from_secs(2), || !sleep_disabled()
        && !present(RECORD)));
}

/// Step 5: hand changes: a clear during an owned hold ends it with `override` and is not undone;
/// a hand-set 1 survives a hold; a clear during a hold on a hand-set 1 is an override too.
fn step5_hand_changes() {
    // (a)
    let mut hold = RawHold::open();
    assert!(wait_until(Duration::from_secs(2), sleep_disabled));
    pmset_disablesleep(false);
    assert_eq!(hold.next_end(OVERRIDE_WITHIN), Some(End::Override));
    assert!(wait_until(Duration::from_secs(2), || !present(RECORD)));
    std::thread::sleep(Duration::from_secs(2));
    assert!(!sleep_disabled(), "the override was undone");
    drop(hold);
    // (b)
    pmset_disablesleep(true);
    let hold = RawHold::open();
    std::thread::sleep(Duration::from_secs(1));
    drop(hold);
    std::thread::sleep(Duration::from_secs(1));
    assert!(sleep_disabled(), "a hand-set 1 was cleared");
    // (c)
    let mut hold = RawHold::open();
    std::thread::sleep(Duration::from_secs(1));
    pmset_disablesleep(false);
    assert_eq!(hold.next_end(OVERRIDE_WITHIN), Some(End::Override));
    // (d): `Restore` puts back the original value at the end; the next steps start from 0.
    pmset_disablesleep(false);
}

/// 0.9.0's launch daemon plist, as its serializer wrote it (master's `helper_plist_content`).
fn plist_09() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>{LABEL}</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{OLD_BINARY}</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>KeepAlive</key>\n\t<true/>\n\t<key>ProcessType</key>\n\t<string>Interactive</string>\n</dict>\n</plist>"
    )
}

/// Writes a 0.9.0 install as files, without bootstrapping it: the plist under the shared label,
/// the binary, a socket its daemon left, the ledger with `ledger` (mode 0600, as 0.9.0 kept it)
/// and the `caffeinate2` group.
fn plant_09(ledger: &str) {
    fs::write(OLD_LOCK, ledger).unwrap();
    fs::set_permissions(OLD_LOCK, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(OLD_BINARY, "0.9 helper").unwrap();
    fs::set_permissions(OLD_BINARY, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(PLIST, plist_09()).unwrap();
    // A socket file as 0.9's daemon left it: `nc -lU` binds it, and SIGKILL leaves it behind.
    let mut nc = spawn("/usr/bin/nc", &["-lU", OLD_SOCKET]);
    assert!(wait_until(Duration::from_secs(2), || is_socket(OLD_SOCKET)));
    nc.kill().unwrap();
    let _ = nc.wait();
    assert!(
        run("/usr/sbin/dseditgroup", &["-o", "create", "caffeinate2"])
            .status
            .success()
    );
}

fn assert_09_gone() {
    for path in [OLD_LOCK, OLD_BINARY, OLD_SOCKET] {
        assert!(!present(path), "{path} is left");
    }
    assert!(
        !run("/usr/bin/dscl", &[".", "-read", "/Groups/caffeinate2"])
            .status
            .success(),
        "the caffeinate2 group is left"
    );
}

/// Step 6: a synthetic 0.9 install holding sleep disabled (its ledger has `!disabled`, a
/// generation and a holder, as 0.9.0 wrote it during a hold) is gone after an install, and sleep is
/// back on.
fn step6_a_synthetic_09_install_is_removed() {
    assert!(run(caff_bin(), &["helper", "uninstall"]).status.success());
    pmset_disablesleep(true);
    plant_09("!disabled\n!generation:3\n4242:1733400000:123456\n");

    let out = run(caff_bin(), &["helper", "install"]);
    assert!(out.status.success(), "install: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(
            "Removed caffeinate2 0.9 helper (label, binary, socket, ledger, group caffeinate2)."
        ),
        "{out:?}"
    );
    assert_09_gone();
    assert!(!sleep_disabled(), "the disable 0.9 owned was not cleared");
    // The plist at the shared path is 1.0's now.
    let golden = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../caffeinate2-ipc/tests/golden/plists/helper.plist");
    assert_eq!(fs::read(PLIST).unwrap(), fs::read(golden).unwrap());
}

/// Step 7: a 0.9 install whose ledger has no `!disabled` (it had released) on a Mac whose sleep
/// the user turned off by hand: uninstall, through the install source since no 1.0 binary is
/// installed, removes 0.9 and leaves the user's setting alone. Then 1.0 is installed again.
fn step7_a_09_ledger_without_its_marker_keeps_a_manual_disable() {
    assert!(run(caff_bin(), &["helper", "uninstall"]).status.success());
    plant_09("!generation:4\n");
    pmset_disablesleep(true);

    let out = run(caff_bin(), &["helper", "uninstall"]);
    assert!(out.status.success(), "uninstall: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Removed caffeinate2 0.9 helper ("),
        "{out:?}"
    );
    assert_09_gone();
    assert!(!present(PLIST));
    assert!(sleep_disabled(), "a disable 0.9 did not own was cleared");

    pmset_disablesleep(false);
    let out = run(caff_bin(), &["helper", "install"]);
    assert!(out.status.success(), "install: {out:?}");
}

/// Step 8: uninstall with a live hold: `Ended{shutdown}`, the setting 0, the files gone.
fn step8_uninstall_with_a_live_hold() {
    let mut hold = RawHold::open();
    assert!(wait_until(Duration::from_secs(2), sleep_disabled));
    let out = run(caff_bin(), &["helper", "uninstall"]);
    assert!(out.status.success(), "uninstall: {out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Removed caffeinate2-helper.\n"
    );
    assert_eq!(hold.next_end(Duration::from_secs(5)), Some(End::Shutdown));
    assert!(!sleep_disabled());
    for path in [PLIST, BINARY, RECORD, SOCKET] {
        assert!(!present(path), "{path} is left");
    }
}

/// A hold over the wire, without the client library's reconnects: what the daemon says is
/// what the test sees.
struct RawHold {
    conn: RawConn,
}

/// The hold's id on its connection.
const HOLD: u64 = 1;

impl RawHold {
    fn open() -> RawHold {
        let mut conn = RawConn::greeted();
        let spec = HoldSpec {
            floor: 0,
            thermal: false,
            name: Some("root-e2e".to_owned()),
            ..HoldSpec::default()
        };
        conn.send(&Request::Acquire { hold: HOLD, spec });
        let mut raw = RawHold { conn };
        assert_eq!(
            raw.next(Duration::from_secs(5)),
            Some(Message::Ok { hold: HOLD })
        );
        assert_eq!(
            raw.next(Duration::from_secs(5)),
            Some(Message::State {
                hold: HOLD,
                paused: None
            })
        );
        raw
    }

    fn next(&mut self, within: Duration) -> Option<Message> {
        self.conn.next(within)
    }

    fn next_end(&mut self, within: Duration) -> Option<End> {
        match self.next(within)? {
            Message::Ended { hold: HOLD, reason } => Some(reason),
            other => panic!("expected Ended, got {other:?}"),
        }
    }
}

/// A framed connection to the PROD socket.
struct RawConn {
    stream: UnixStream,
    frames: FrameDecoder,
}

impl RawConn {
    fn greeted() -> RawConn {
        let stream = UnixStream::connect(SOCKET).unwrap();
        let mut conn = RawConn {
            stream,
            frames: FrameDecoder::new(),
        };
        match conn.next(Duration::from_secs(15)) {
            Some(Message::Hello(_)) => conn,
            other => panic!("expected the greeting, got {other:?}"),
        }
    }

    fn send(&mut self, request: &Request) {
        self.stream.write_all(&frame(request)).unwrap();
    }

    /// The next message, or `None` at EOF or after `within`.
    fn next(&mut self, within: Duration) -> Option<Message> {
        let end = clock::monotonic() + within;
        loop {
            if let Some(body) = self.frames.next_frame().unwrap() {
                return Some(Message::decode(&body).unwrap());
            }
            let left = end.saturating_sub(clock::monotonic());
            if left.is_zero() {
                return None;
            }
            // Once the helper has closed its end (an uninstall that already returned), macOS
            // refuses SO_RCVTIMEO with EINVAL even while its last frames are still buffered, so
            // read what is buffered without blocking instead.
            if self.stream.set_read_timeout(Some(left)).is_err() {
                self.stream.set_nonblocking(true).ok()?;
            }
            let mut chunk = [0u8; 16 * 1024];
            match self.stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.frames.push(&chunk[..n]).unwrap(),
            }
        }
    }
}

/// The PROD instance, for the client's STATUS.
fn prod() -> Instance {
    Instance {
        socket: PathBuf::from(SOCKET),
        record: PathBuf::from(RECORD),
        kind: InstanceKind::Prod {
            label: LABEL,
            plist: PathBuf::from(PLIST),
            binary: PathBuf::from(BINARY),
        },
    }
}

fn greet() -> Greeting {
    let mut conn = RawConn {
        stream: UnixStream::connect(SOCKET).unwrap(),
        frames: FrameDecoder::new(),
    };
    match conn.next(Duration::from_secs(15)) {
        Some(Message::Hello(g)) => g,
        other => panic!("expected the greeting, got {other:?}"),
    }
}

/// `pmset -g`'s `SleepDisabled`.
fn sleep_disabled() -> bool {
    let out = run("/usr/bin/pmset", &["-g"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let value = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("SleepDisabled"))
        .map(str::trim);
    // A Mac where the setting was never written (GitHub's macOS VMs) prints no line: off.
    match value {
        Some("1") => true,
        Some("0") | None => false,
        other => panic!("pmset -g has an odd SleepDisabled line: {other:?}"),
    }
}

fn pmset_disablesleep(on: bool) {
    let value = if on { "1" } else { "0" };
    assert!(
        run("/usr/bin/pmset", &["-a", "disablesleep", value])
            .status
            .success()
    );
}

fn wait_until(limit: Duration, done: impl FnMut() -> bool) -> bool {
    poll_until(limit, Duration::from_millis(100), done)
}

fn present(path: &str) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_socket(path: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

fn run(program: &str, args: &[&str]) -> Output {
    Command::new(program).args(args).output().unwrap()
}

fn spawn(program: &str, args: &[&str]) -> Child {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

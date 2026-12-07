//! `caff status --json` end to end against a DEV helper the test starts. As in
//! `tests/cli_lid_closed.rs`, this test binary re-executes itself as the DEV daemon (`ROLE=daemon`)
//! and as `caff status` (`ROLE=caff`: `status_cmd::main`), both on a temp directory, so nothing
//! here touches the real setting, `$HOME` or `$D`. Debug builds only: a release bin carries PROD.

#![cfg(debug_assertions)]

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use caffeinate2::caff::status_cmd;
use caffeinate2_core::context::Context;
use caffeinate2_core::login_item::LoginItem;
use caffeinate2_helper::daemon::{self, Config};
use caffeinate2_ipc::client::{self, Connection, HoldEvent, HoldOptions};
use caffeinate2_ipc::proto::{BUILD_ID, PROTO};
use caffeinate2_sys::paths::{Instance, UserPaths};
use caffeinate2_sys::{clock, user};
use caffeinate2_test_support::FakePlatform;

const ROLE: &str = "CAFF_STATUS_ROLE";
const DIR: &str = "CAFF_STATUS_DIR";

/// The re-executed roles. In a normal run no role is set and this does nothing.
#[test]
#[expect(clippy::exit, reason = "the child's status is caff's or the daemon's")]
fn child_role() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
    if role == "daemon" {
        let config = Config {
            idle_exit: Duration::from_secs(20),
            dev_tick: Duration::from_millis(100),
            ..Config::default()
        };
        let platform = FakePlatform::new(&dir.join("fake"));
        std::process::exit(i32::from(daemon::run(
            &Instance::dev(&dir),
            config,
            platform,
        )));
    }
    let ctx = Context {
        instance: Instance::dev(&dir),
        user: UserPaths::dev(&dir),
        login_item: LoginItem::dev(&dir, user::uid()),
        home: user::home_dir(),
    };
    let args = status_cmd::Args {
        json: true,
        watch: role == "watch",
        ..status_cmd::Args::default()
    };
    let code = status_cmd::main(&args, &ctx);
    let code = [0_u8, 1, 2]
        .into_iter()
        .find(|&c| code == ExitCode::from(c))
        .map_or(70, i32::from);
    std::process::exit(code);
}

fn role(role: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "child_role", "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .env(DIR, dir)
        .stdin(Stdio::null());
    cmd
}

/// A temp directory with a running DEV daemon on fake power and heat.
struct Dev {
    dir: PathBuf,
    inst: Instance,
    daemon: Child,
}

impl Dev {
    fn start(tag: &str) -> Dev {
        let dir = std::env::temp_dir().join(format!("c2s-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("fake")).unwrap();
        fs::create_dir_all(dir.join("tray")).unwrap();
        fs::write(dir.join("fake/power"), "source=ac percent=80\n").unwrap();
        fs::write(dir.join("fake/thermal"), "nominal\n").unwrap();
        let inst = Instance::dev(&dir);
        let daemon = role("daemon", &dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let end = clock::monotonic() + Duration::from_secs(10);
        while !inst.socket.exists() {
            assert!(clock::monotonic() < end, "the DEV daemon did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        Dev { dir, inst, daemon }
    }

    /// `caff status --json` on this directory, parsed.
    fn status_json(&self) -> serde_json::Value {
        let out = role("caff", &self.dir).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        // libtest prints its header before the role runs; the role's output is the rest.
        let start = text.find("{\n  \"schema\"").expect(&text);
        let doc = &text[start..];
        assert!(doc.ends_with("}\n"), "{doc}");
        serde_json::from_str(doc).unwrap()
    }
}

impl Drop for Dev {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A child that never ends by itself (`--watch`), killed however the test ends.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn caff(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_caff"))
        .arg("status")
        .args(args)
        .output()
        .unwrap()
}

// An unknown option and a stray argument are usage errors (exit 2), found before anything is
// read.
#[test]
fn c4_3_status_usage_errors() {
    for (arg, first) in [
        ("-x", "error: unexpected argument '-x' found\n"),
        ("now", "error: unexpected argument 'now' found\n"),
    ] {
        let out = caff(&[arg]);
        assert_eq!(out.status.code(), Some(2), "{arg}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.starts_with(first), "{err}");
        assert!(err.contains("Usage: caff status [OPTIONS]\n"), "{err}");
        assert_eq!(out.stdout, b"");
    }
}

// With the DEV helper and no IOKit assertion of the test's own: the helper's greeting and STATUS
// reach the document, with the test's hold.
#[test]
fn c4_3_status_json_dev_helper() {
    let dev = Dev::start("helper");
    let me = i32::try_from(std::process::id()).unwrap();
    let (tx, rx) = mpsc::channel();
    let opts = HoldOptions {
        name: Some("caff: cli_status test".to_owned()),
        on_behalf_of: Some(me),
        ..HoldOptions::default()
    };
    let conn = Connection::open(&dev.inst, client::GREETING_TIMEOUT).unwrap();
    let guard = conn
        .acquire(opts, move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        HoldEvent::Active
    );
    let doc = dev.status_json();
    drop(guard);
    assert_eq!(doc["schema"], 1);
    let helper = &doc["helper"];
    assert!(
        ["current", "stale", "unknown"].contains(&helper["state"].as_str().unwrap()),
        "{helper}"
    );
    assert_eq!(helper["protocol"], PROTO);
    assert_eq!(helper["build"], BUILD_ID);
    assert_eq!(helper["stranded"], false);
    let holds = helper["holds"].as_array().unwrap();
    assert_eq!(holds.len(), 1, "{helper}");
    assert_eq!(holds[0]["name"], "caff: cli_status test");
    assert_eq!(holds[0]["state"], "active");
    assert_eq!(holds[0]["pid"], me);
    assert_eq!(holds[0]["battery_floor"], 15);
    assert_eq!(doc["menu_bar"]["login_item"], "off");
    let path = dev.dir.join("tray/config.toml");
    assert_eq!(doc["config"]["path"], path.to_str().unwrap());
}

// `caff status --watch --json` against the DEV helper: a compact document at once, then another
// line as soon as the helper pushes the test's new hold, and nothing in between (the same state
// is not printed twice). The child never ends by itself, so the test kills it.
#[test]
fn c4_3_status_watch_json_dev_helper() {
    let dev = Dev::start("watch");
    let mut child = KillOnDrop(
        role("watch", &dev.dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (lines_tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            // libtest prints its header before the role runs, and `test child_role ... ` with
            // no newline, so the first document shares that line.
            let Some(start) = line.find("{\"schema\":") else {
                continue;
            };
            if lines_tx.send(line[start..].to_owned()).is_err() {
                break;
            }
        }
    });
    let next = |what: &str| -> serde_json::Value {
        let line = lines
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        serde_json::from_str(&line).unwrap()
    };
    let first = next("the first document");
    assert_eq!(first["schema"], 1);
    assert_eq!(first["helper"]["holds"], serde_json::json!([]));

    let me = i32::try_from(std::process::id()).unwrap();
    let (tx, rx) = mpsc::channel();
    let opts = HoldOptions {
        name: Some("caff: cli_status watch".to_owned()),
        on_behalf_of: Some(me),
        ..HoldOptions::default()
    };
    let conn = Connection::open(&dev.inst, client::GREETING_TIMEOUT).unwrap();
    let guard = conn
        .acquire(opts, move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        HoldEvent::Active
    );
    // Other changes (power, assertions of other programs) may come first; the hold must come.
    let held = loop {
        let doc = next("a document with the hold");
        let holds = doc["helper"]["holds"].as_array().unwrap().clone();
        if !holds.is_empty() {
            break holds;
        }
    };
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["name"], "caff: cli_status watch");
    assert_eq!(held[0]["pid"], me);
    drop(guard);
    let released = loop {
        let doc = next("a document without the hold");
        if doc["helper"]["holds"] == serde_json::json!([]) {
            break doc;
        }
    };
    assert_eq!(released["schema"], 1);
}

// With the test's own idle assertion, the DEV helper and no menu bar app.
#[test]
#[ignore = "live: creates an IOKit assertion; run only with no caffeinate2-tray (helper.md DS6)"]
fn c4_3_status_json_live() {
    // A running tray would turn the assertion into a real lid-closed hold.
    let trays = Command::new("/usr/bin/pgrep")
        .args(["-x", "caffeinate2-tray"])
        .output()
        .unwrap();
    assert!(
        trays.stdout.is_empty(),
        "quit every caffeinate2-tray before running this test"
    );
    let dev = Dev::start("live");
    let held = libcaff::Builder::new("caffeinate2 cli_status test")
        .acquire(libcaff::Kind::IdleSystemSleep)
        .unwrap();
    let doc = dev.status_json();
    drop(held);
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["menu_bar"]["running"], false);
    assert_eq!(doc["helper"]["holds"], serde_json::json!([]));
    let me = i64::from(std::process::id());
    let mine: Vec<_> = doc["assertions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["pid"] == me && a["name"] == "caffeinate2 cli_status test")
        .collect();
    assert_eq!(mine.len(), 1);
    let argv0 = std::env::args().next().unwrap();
    let name = argv0.rsplit('/').next().unwrap();
    assert_eq!(mine[0]["kind"], "idle_system_sleep");
    assert_eq!(mine[0]["app"]["key"], format!("cmd:{name}"));
    assert_eq!(mine[0]["system"], false);
    assert_eq!(mine[0]["lid_closed"], false);
    assert_eq!(mine[0]["not_lid_closed"], "watcher_off");
}

//! Tray shell integration: a fake helper on the DEV socket, config reload and write rules, the 0.9
//! migration in a temp home, and real assertions only when no other tray runs. Debug builds only:
//! a release build talks to the PROD helper.
//!
//! The shell runs here without AppKit: the test thread plays the main queue, the helper side is
//! the real client (`LiveHelper`) against a fake helper on a temp DEV socket, and the host is a
//! fake whose local assertions are not real (a plain `cargo test` never creates an assertion).

#![cfg(debug_assertions)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use caffeinate2_core::attribution::{Attribution, Holder, ProgramKey, Via};
use caffeinate2_core::login_item::{self, LoginItem};
use caffeinate2_core::settings::{self, Floor, LidClosedLimits};
use caffeinate2_ipc::client::Hold;
use caffeinate2_ipc::proto::{
    Battery, End, Greeting, HoldId, HoldSpec, Limit, Message, PROTO, Refusal, Request, Status,
    frame,
};
use caffeinate2_sys::clock;
use caffeinate2_sys::paths::Instance;
use caffeinate2_sys::system::ThermalLevel;
use caffeinate2_tray::core::{
    Cmd, Event, Item, KindSet, Level, LocalError, Now, System, Timestamp, View,
};
use caffeinate2_tray::shell::{
    self, Backend, Host, Lane, Lanes, LiveBackend, LiveHelper, Login, Msg, Post, Shell,
};
use libcaff::Kind;

fn temp(tag: &str) -> PathBuf {
    // Short: the socket path must fit in 103 bytes.
    let dir = std::env::temp_dir().join(format!("c2ts-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../caffeinate2-core/tests/fixtures")
        .join(name);
    fs::read_to_string(path).expect("fixture")
}

/// A host with the real clocks.
struct TestHost {
    log: Arc<Mutex<Vec<String>>>,
}

/// A backend with a fixed system and one asserting program, `make`.
struct TestBackend {
    program: Arc<Mutex<bool>>,
}

fn make() -> (Attribution, Kind) {
    let who = Attribution {
        subject: 4242,
        key: ProgramKey::cmd("make"),
        name: "make".to_owned(),
        app: None,
        path: None,
        via: Via::Itself,
        system: false,
    };
    (who, Kind::IdleSystemSleep)
}

fn real_now() -> Now {
    let wall = Timestamp(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    );
    Now {
        awake: clock::uptime(),
        cont: clock::monotonic(),
        wall,
    }
}

impl Host for TestHost {
    fn now(&self) -> Now {
        real_now()
    }
    fn log(&mut self, _level: Level, message: &str) {
        self.log.lock().expect("lock").push(message.to_owned());
    }
}

impl Backend for TestBackend {
    fn system(&mut self) -> System {
        System::default()
    }
    fn holders(&mut self) -> Option<Vec<(Attribution, Kind)>> {
        let on = *self.program.lock().expect("lock");
        Some(if on { vec![make()] } else { Vec::new() })
    }
    fn set_local(&mut self, want: &KindSet, _details: &str) -> Result<KindSet, LocalError> {
        Ok(want.clone())
    }
    fn login_item(&mut self, set: Option<bool>) -> (bool, Option<String>) {
        (set.unwrap_or(false), None)
    }
}

/// The worker inline, so a tick's poll is queued before `tick` returns; the helper lane a real
/// queue, as live.
fn lanes() -> Lanes {
    Lanes {
        worker: Lane::inline(),
        helper: Lane::queue("caffeinate2-tray-tests.helper"),
    }
}

/// A helper on the DEV socket that greets every connection, answers a status probe with an
/// empty status (a probe that gets no answer is `not-running`), and hands each connection whose
/// first request is `Acquire` to the test, which writes the replies.
struct FakeHelper {
    holds: Receiver<Asked>,
}

/// A hold the fake was asked for, and the connection to answer it on.
struct Asked {
    hold: HoldId,
    spec: HoldSpec,
    conn: UnixStream,
}

impl Asked {
    fn say(&mut self, m: &Message) {
        self.conn.write_all(&frame(m)).expect("write");
    }

    /// `State`: active, or paused by `paused`.
    fn state(&mut self, paused: Option<Limit>) {
        let hold = self.hold;
        self.say(&Message::State { hold, paused });
    }

    fn end(&mut self, reason: End) {
        let hold = self.hold;
        self.say(&Message::Ended { hold, reason });
    }
}

/// One frame's body, read exactly, so nothing behind it is taken from the stream.
fn read_frame(mut stream: &UnixStream) -> Option<Vec<u8>> {
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).ok()?;
    let mut body = vec![0u8; usize::try_from(u32::from_be_bytes(head)).ok()?];
    stream.read_exact(&mut body).ok()?;
    Some(body)
}

impl FakeHelper {
    fn start(inst: &Instance) -> FakeHelper {
        let listener = UnixListener::bind(&inst.socket).expect("bind the DEV socket");
        let (tx, holds) = channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let greeting = Greeting {
                    proto: PROTO,
                    version: "1.0.0".to_owned(),
                    build: "0".repeat(64),
                    instance: "dev".to_owned(),
                };
                let _ = stream.write_all(&frame(&Message::Hello(greeting)));
                let request = read_frame(&stream).and_then(|b| Request::decode(&b).ok());
                match request {
                    Some(Request::Status) => {
                        let _ = stream.write_all(&frame(&Message::Status(idle())));
                    }
                    Some(Request::Acquire { hold, spec }) => {
                        let asked = Asked {
                            hold,
                            spec,
                            conn: stream,
                        };
                        if tx.send(asked).is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });
        FakeHelper { holds }
    }

    fn next_hold(&self, limit: Duration) -> Option<Asked> {
        self.holds.recv_timeout(limit).ok()
    }
}

/// A status with nothing held.
fn idle() -> Status {
    Status {
        sleep_disabled: Some(false),
        owned: false,
        battery: Battery::Absent,
        draining: false,
        thermal: ThermalLevel::Nominal,
        error: None,
        unsupported: false,
        holds: Vec::new(),
    }
}

type TestShell = Shell<TestHost, TestBackend, LiveHelper>;

struct Rig {
    shell: TestShell,
    inbox: Receiver<Msg<Hold>>,
    program: Arc<Mutex<bool>>,
    dir: PathBuf,
}

impl Rig {
    fn new(tag: &str) -> (Rig, Instance) {
        let dir = temp(tag);
        let inst = Instance::dev(&dir);
        let (tx, inbox): (Sender<Msg<Hold>>, _) = channel();
        let tx = Mutex::new(tx);
        let post: Post<Hold> = Arc::new(move |m| {
            let _ = tx.lock().expect("lock").send(m);
        });
        let program = Arc::new(Mutex::new(true));
        let host = TestHost {
            log: Arc::new(Mutex::new(Vec::new())),
        };
        let backend = TestBackend {
            program: Arc::clone(&program),
        };
        let shell = Shell::new(
            host,
            backend,
            LiveHelper::new(inst.clone(), dir.join("sessions")),
            lanes(),
            post,
            dir.join("config.toml"),
        );
        let rig = Rig {
            shell,
            inbox,
            program,
            dir,
        };
        (rig, inst)
    }

    fn settings(&self) -> PathBuf {
        self.dir.join("config.toml")
    }

    fn cmd(&mut self, c: Cmd) {
        self.shell.handle(Msg::Event(Event::Command(c)));
        self.settle();
    }

    fn tick(&mut self) {
        self.shell.handle(Msg::Event(Event::Tick));
        self.settle();
    }

    /// Handles what is queued now: the inline worker's results are.
    fn settle(&mut self) {
        while let Ok(m) = self.inbox.try_recv() {
            self.shell.handle(m);
        }
    }

    /// Handles queued messages until `done` holds for the shell, or fails after 10 s.
    fn pump(&mut self, what: &str, mut done: impl FnMut(&TestShell) -> bool) {
        let give_up = clock::monotonic() + Duration::from_secs(10);
        while !done(&self.shell) {
            assert!(clock::monotonic() < give_up, "timed out waiting for {what}");
            if let Ok(m) = self.inbox.recv_timeout(Duration::from_millis(50)) {
                self.shell.handle(m);
            }
        }
    }

    /// Handles what is queued now, for `for_`.
    fn drain(&mut self, for_: Duration) {
        let until = clock::monotonic() + for_;
        while clock::monotonic() < until {
            if let Ok(m) = self.inbox.recv_timeout(Duration::from_millis(20)) {
                self.shell.handle(m);
            }
        }
    }
}

fn find<'v>(items: &'v [Item], id: &str) -> Option<&'v Item> {
    items.iter().find_map(|item| match item {
        Item::Row { id: i, .. } if i.0 == id => Some(item),
        Item::Row {
            submenu: Some(sub), ..
        } => find(sub, id),
        _ => None,
    })
}

/// `(title, subtitle)` of the row `id`.
fn row(v: &View, id: &str) -> Option<(String, Option<String>)> {
    match find(&v.menu, id)? {
        Item::Row {
            title, subtitle, ..
        } => Some((title.clone(), subtitle.clone())),
        _ => None,
    }
}

fn subtitle(v: &View, id: &str) -> Option<String> {
    row(v, id).and_then(|(_, s)| s)
}

const MAKE: &str = "program.cmd:make";

/// Started with the watcher on and `make` asserting, the helper probed; the next tick opens
/// `make`'s hold, whose connection the fake helper hands back.
fn watching(tag: &str) -> (Rig, FakeHelper, Asked) {
    let (mut rig, inst) = Rig::new(tag);
    let fake = FakeHelper::start(&inst);
    fs::write(rig.settings(), "[watch]\nenabled = true\n").expect("settings");
    rig.shell.start(false, true);
    rig.pump("the probe", |s| s.model().verdict.is_some());
    rig.tick();
    let asked = fake
        .next_hold(Duration::from_secs(5))
        .expect("a hold for make");
    assert_eq!(asked.spec.name.as_deref(), Some("menu bar: make"));
    (rig, fake, asked)
}

/// `Ok` and the first `State` active, then the row says so.
fn activate(rig: &mut Rig, conn: &mut Asked) {
    conn.say(&Message::Ok { hold: conn.hold });
    conn.state(None);
    rig.pump("Running with lid closed", |s| {
        subtitle(&s.view(), MAKE).is_some_and(|t| t.starts_with("In Lid-Closed Mode · "))
    });
}

/// No hold reaches the helper while the latch is set, however many ticks pass (R-I10).
fn stays_latched(rig: &mut Rig, fake: &FakeHelper) {
    for _ in 0..3 {
        rig.tick();
        rig.drain(Duration::from_millis(100));
    }
    assert!(
        fake.next_hold(Duration::from_millis(300)).is_none(),
        "no hold opens while stopped"
    );
}

// `State` active, then paused by the battery, then `Ended` battery; the latch, and the one rule that clears it (a
// lid-closed user command).
#[test]
fn t11_4_paused_then_ended_by_battery_latches_until_resume() {
    let (mut rig, fake, mut conn) = watching("batt");
    activate(&mut rig, &mut conn);
    conn.state(Some(Limit::Battery));
    rig.pump("Paused · low battery", |s| {
        subtitle(&s.view(), MAKE).as_deref() == Some("Paused · low battery")
    });
    let v = rig.shell.view();
    assert_eq!(
        row(&v, "problem.paused-battery"),
        Some((
            "Paused: Low Battery".to_owned(),
            Some("Resumes when plugged in or back at 20%".to_owned())
        ))
    );
    assert!(v.icon.badge.is_some());
    conn.end(End::Battery);
    rig.pump("Stopped · low battery", |s| {
        subtitle(&s.view(), MAKE).as_deref() == Some("Stopped · low battery")
    });
    assert_eq!(
        row(&rig.shell.view(), "problem.limit"),
        Some((
            "Resume Lid-Closed Mode".to_owned(),
            Some("Lid-Closed Mode stops at 15% on battery".to_owned())
        ))
    );
    stays_latched(&mut rig, &fake);
    rig.cmd(Cmd::ResumeLidClosed);
    let mut conn = fake
        .next_hold(Duration::from_secs(5))
        .expect("Resume opens the hold again");
    activate(&mut rig, &mut conn);
    assert!(row(&rig.shell.view(), "problem.limit").is_none());
}

// `Ended` override latches with its own rows.
#[test]
fn t11_4_end_override_latches() {
    let (mut rig, fake, mut conn) = watching("over");
    activate(&mut rig, &mut conn);
    conn.end(End::Override);
    rig.pump("Stopped · sleep was turned back on", |s| {
        subtitle(&s.view(), MAKE).as_deref() == Some("Stopped · sleep was turned back on")
    });
    assert_eq!(
        row(&rig.shell.view(), "problem.limit"),
        Some((
            "Resume Lid-Closed Mode".to_owned(),
            Some("Sleep was turned back on outside caffeinate2".to_owned())
        ))
    );
    stays_latched(&mut rig, &fake);
    // Ticking the watcher's checkbox again is a lid-closed user command too.
    rig.cmd(Cmd::SetWatch(true));
    assert!(fake.next_hold(Duration::from_secs(5)).is_some());
}

// Refusal 3 `battery` refuses the open and latches.
#[test]
fn t11_4_err_3_battery_refuses_and_latches() {
    let (mut rig, fake, mut conn) = watching("err3");
    conn.say(&Refusal::Battery.message(Some(conn.hold)));
    rig.pump("Stopped · low battery", |s| {
        subtitle(&s.view(), MAKE).as_deref() == Some("Stopped · low battery")
    });
    stays_latched(&mut rig, &fake);
}

// The helper drops the connection; the client reconnects and the row says so until the new
// connection is active.
#[test]
fn t11_4_a_drop_shows_reconnecting_then_runs_again() {
    let (mut rig, fake, mut conn) = watching("drop");
    activate(&mut rig, &mut conn);
    drop(conn);
    rig.pump("Reconnecting to the helper…", |s| {
        subtitle(&s.view(), MAKE).as_deref() == Some("Reconnecting to the helper…")
    });
    let mut conn = fake
        .next_hold(Duration::from_secs(5))
        .expect("the client reconnects");
    assert_eq!(conn.spec.name.as_deref(), Some("menu bar: make"));
    activate(&mut rig, &mut conn);
    // The program stops asserting: after grace the hold is released and the row goes.
    *rig.program.lock().expect("lock") = false;
    conn.conn
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("timeout");
    let give_up = clock::monotonic() + Duration::from_secs(20);
    while row(&rig.shell.view(), MAKE).is_some() {
        assert!(clock::monotonic() < give_up, "released after grace");
        rig.tick();
        rig.drain(Duration::from_millis(500));
    }
    // `Release`, then the close of the connection it was the last hold on.
    let release = read_frame(&conn.conn).and_then(|b| Request::decode(&b).ok());
    assert_eq!(release, Some(Request::Release { hold: conn.hold }));
    assert_eq!(
        conn.conn.read(&mut [0u8; 64]).ok(),
        Some(0),
        "the connection is closed"
    );
}

// Valid, invalid and unknown-key files give their settings rows; no write while broken (byte
// compare); a broken file gives `[lid_closed]` defaults; a fixed file is applied.
#[test]
fn t11_4_config_rows_reload_and_no_write_while_broken() {
    let (mut rig, _inst) = Rig::new("cfg");
    *rig.program.lock().expect("lock") = false;
    let path = rig.settings();
    fs::write(&path, fixture("settings/valid.toml")).expect("write");
    rig.shell.start(false, true);
    let v = rig.shell.view();
    assert!(row(&v, "problem.settings").is_none() && row(&v, "problem.values").is_none());
    assert_eq!(
        rig.shell.model().config.lid_closed.battery_floor,
        Floor::Percent(30)
    );

    fs::write(&path, fixture("settings/unknown_keys.toml")).expect("write");
    rig.tick();
    let v = rig.shell.view();
    assert_eq!(
        row(&v, "problem.unknown").map(|r| r.0),
        Some("Settings File Has Unknown Settings".to_owned())
    );
    assert!(
        v.icon.badge.is_none(),
        "unknown settings carry no badge (§6.1)"
    );

    fs::write(&path, fixture("settings/bad_values.toml")).expect("write");
    rig.tick();
    let v = rig.shell.view();
    assert_eq!(
        row(&v, "problem.values").map(|r| r.0),
        Some("Settings File Has Bad Values".to_owned())
    );
    assert!(v.icon.badge.is_some());

    fs::write(&path, "[lid_closed]\nbattery_floor = 50\n").expect("write");
    rig.tick();
    assert_eq!(
        rig.shell.model().config.lid_closed.battery_floor,
        Floor::Percent(50)
    );
    let broken = fixture("settings/syntax_error.toml");
    fs::write(&path, &broken).expect("write");
    rig.tick();
    let v = rig.shell.view();
    let (title, sub) = row(&v, "problem.settings").expect("the M12 syntax row");
    assert_eq!(title, "Settings File Has an Error");
    let sub = sub.unwrap_or_default();
    assert!(
        sub.starts_with("Line 4: ") && sub.ends_with(". Using your last good settings."),
        "{sub}"
    );
    assert_eq!(
        rig.shell.model().config.lid_closed,
        LidClosedLimits::default(),
        "a broken file gives [lid_closed] defaults, as caff -e does"
    );
    rig.cmd(Cmd::SetOption(settings::Opt::ScreenOn, true));
    rig.cmd(Cmd::SetWatch(true));
    rig.cmd(Cmd::CustomEntered("45m".to_owned()));
    assert_eq!(
        fs::read_to_string(&path).expect("read"),
        broken,
        "R-I6: never written"
    );
    assert!(
        rig.shell.model().config.options.screen_on,
        "the change still applies in memory"
    );

    fs::write(&path, "[options]\ndisks = true\n").expect("write");
    rig.tick();
    let v = rig.shell.view();
    assert!(row(&v, "problem.settings").is_none());
    assert!(rig.shell.model().config.options.disks);
    rig.cmd(Cmd::SetOption(settings::Opt::ScreenOn, true));
    let text = fs::read_to_string(&path).expect("read");
    assert!(
        text.contains("screen_on = true") && text.contains("disks = true"),
        "{text}"
    );

    // An edit in place that keeps the size (same inode, same length) is still seen.
    fs::write(&path, "[options]\ndisks = true \n").expect("write");
    rig.tick();
    assert!(rig.shell.model().config.options.disks);
    fs::write(&path, "[options]\ndisks = false\n").expect("write");
    // A file system with coarse timestamps could give both writes one mtime; make them differ.
    let later = SystemTime::now() + Duration::from_secs(5);
    fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| f.set_modified(later))
        .expect("mtime");
    rig.tick();
    assert!(
        !rig.shell.model().config.options.disks,
        "a same-size rewrite is reloaded"
    );
}

// A symlinked config.toml stays a symlink, and the write lands in its target.
#[test]
fn t11_4_a_symlinked_settings_file_stays_a_symlink() {
    let (mut rig, _inst) = Rig::new("link");
    *rig.program.lock().expect("lock") = false;
    let dotfiles = rig.dir.join("dotfiles");
    fs::create_dir_all(&dotfiles).expect("dir");
    let target = dotfiles.join("config.toml");
    fs::write(&target, "# mine\n[options]\nscreen_on = false\n").expect("write");
    std::os::unix::fs::symlink(&target, rig.settings()).expect("symlink");
    rig.shell.start(false, true);
    rig.cmd(Cmd::SetOption(settings::Opt::ScreenOn, true));
    let meta = fs::symlink_metadata(rig.settings()).expect("meta");
    assert!(meta.file_type().is_symlink(), "still a symlink");
    let text = fs::read_to_string(&target).expect("read");
    assert!(
        text.starts_with("# mine\n") && text.contains("screen_on = true"),
        "{text}"
    );
}

// A temp home with the 0.9 tray.toml and LaunchAgent: its settings move to config.toml and the
// old file is archived, its plist becomes the 1.0 login item, and a second run changes nothing.
#[test]
fn t11_4_the_0_9_migration_in_a_temp_home() {
    let home = temp("home");
    let support = home.join("Library/Application Support/caffeinate2");
    fs::create_dir_all(&support).expect("dir");
    let legacy_config = support.join("tray.toml");
    let config = support.join("config.toml");
    fs::write(&legacy_config, fixture("migrate/hand_edited.toml")).expect("write");
    let bin = home.join(".cargo/bin");
    fs::create_dir_all(&bin).expect("dir");
    let program = bin.join("caffeinate2-tray");
    fs::write(&program, "#!/bin/sh\n").expect("write");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod");
    let legacy = home.join(shell::LEGACY_PLIST);
    fs::create_dir_all(legacy.parent().expect("parent")).expect("dir");
    fs::write(&legacy, legacy_plist(&program)).expect("write");
    let item = LoginItem {
        plist: home.join(format!("Library/LaunchAgents/{}.plist", login_item::LABEL)),
        launchctl: None,
        uid: 501,
    };
    let mut lines = Vec::new();
    let mut log = |_level: Level, line: String| lines.push(line);
    shell::migrate(
        &config,
        &legacy_config,
        &home,
        &Login::agent(item.clone()),
        &mut log,
    );
    let read = settings::read(&config).expect("parses");
    assert!(read.config.options.lid_closed, "modes = [\"entirely\"]");
    assert!(read.config.watch.enabled, "upgrade_external = true");
    assert_eq!(read.unknown_keys, Vec::<String>::new());
    assert_eq!(read.config.ignore.len(), 1, "ignored_apps = [\"Slack\"]");
    assert!(!legacy_config.exists());
    assert!(support.join("tray.toml.0.9-migrated").exists());
    // The plist half: the 1.0 login item (the 1.0 label and keys) for the 0.9 program, and the 0.9
    // plist gone. The two labels differ, so the delete cannot hit the new file.
    assert_ne!(legacy, item.plist);
    assert!(!legacy.exists(), "the 0.9 plist is deleted");
    assert_eq!(
        fs::read_to_string(&item.plist).expect("the 1.0 login item"),
        login_item::plist_text(&program)
    );
    assert_eq!(login_item::state(&item), login_item::State::On);
    assert_eq!(lines.len(), 2, "one line per action: {lines:?}");
    assert!(lines[0].contains("migrated the 0.9 settings"), "{lines:?}");
    assert!(
        lines[1].contains("migrated the 0.9 login item"),
        "{lines:?}"
    );

    // Idempotent: a second run changes nothing and logs nothing.
    let before = fs::read_to_string(&config).expect("read");
    let plist = fs::read_to_string(&item.plist).expect("read");
    let mut again = Vec::new();
    shell::migrate(
        &config,
        &legacy_config,
        &home,
        &Login::agent(item.clone()),
        &mut |_, l| again.push(l),
    );
    assert_eq!(fs::read_to_string(&config).expect("read"), before);
    assert_eq!(fs::read_to_string(&item.plist).expect("read"), plist);
    assert_eq!(again, Vec::<String>::new());
}

// A 0.9 plist whose program is gone, with no default program (next to the running executable)
// either, stays; one beside an existing 1.0 login item only goes, and the login item, which points
// elsewhere, is not rewritten.
#[test]
fn t11_4_the_0_9_plist_without_its_program_or_beside_a_1_0_login_item() {
    let home = temp("plist");
    let legacy = home.join(shell::LEGACY_PLIST);
    fs::create_dir_all(legacy.parent().expect("parent")).expect("dir");
    let item = LoginItem {
        plist: home.join(format!("Library/LaunchAgents/{}.plist", login_item::LABEL)),
        launchctl: None,
        uid: 501,
    };
    let config = home.join("config.toml");
    let legacy_config = home.join("tray.toml");
    let gone = home.join("gone/caffeinate2-tray");
    fs::write(&legacy, legacy_plist(&gone)).expect("write");
    // This test binary, in deps/, has no caffeinate2-tray beside it: nothing to point at, so the
    // 0.9 plist stays for a later start. The default taken when there is one is migrate.rs's
    // unit test.
    assert!(login_item::tray_program().is_err());
    let mut lines = Vec::new();
    shell::migrate(
        &config,
        &legacy_config,
        &home,
        &Login::agent(item.clone()),
        &mut |_, l| lines.push(l),
    );
    assert!(legacy.exists(), "{lines:?}");
    assert!(!item.plist.exists());
    assert!(lines[0].contains("could not migrate"), "{lines:?}");

    let elsewhere = home.join("elsewhere/caffeinate2-tray");
    login_item::write(&item, &elsewhere).expect("write the 1.0 login item");
    let program = home.join(".cargo/bin/caffeinate2-tray");
    fs::create_dir_all(program.parent().expect("parent")).expect("dir");
    fs::write(&program, "#!/bin/sh\n").expect("write");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::write(&legacy, legacy_plist(&program)).expect("write");
    let mut lines = Vec::new();
    shell::migrate(
        &config,
        &legacy_config,
        &home,
        &Login::agent(item.clone()),
        &mut |_, l| lines.push(l),
    );
    assert!(!legacy.exists(), "{lines:?}");
    assert_eq!(login_item::program_of(&item.plist), Some(elsewhere));
    assert!(lines[0].contains("kept the existing"), "{lines:?}");
}

fn legacy_plist(program: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>com.randomblock1.caffeinate2-tray</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n</dict>\n</plist>\n",
        program.display()
    )
}

/// A shell on `backend` with the watcher on, its main queue in the returned receiver. The DEV
/// helper at `dir` is not running, so it opens no hold.
fn watcher_shell<B: Backend>(
    dir: &Path,
    backend: impl FnOnce(&Instance) -> B,
) -> (Shell<TestHost, B, LiveHelper>, Receiver<Msg<Hold>>) {
    let inst = Instance::dev(dir);
    let (tx, inbox) = channel::<Msg<Hold>>();
    let tx = Mutex::new(tx);
    let post: Post<Hold> = Arc::new(move |m| {
        let _ = tx.lock().expect("lock").send(m);
    });
    let host = TestHost {
        log: Arc::new(Mutex::new(Vec::new())),
    };
    let backend = backend(&inst);
    let settings = dir.join("config.toml");
    let helper = LiveHelper::new(inst, dir.join("sessions"));
    let mut shell = Shell::new(host, backend, helper, lanes(), post, settings);
    fs::write(dir.join("config.toml"), "[watch]\nenabled = true\n").expect("settings");
    shell.start(false, false);
    (shell, inbox)
}

/// Handles what is queued, then one tick and the poll it queued.
fn tick_shell<B: Backend>(shell: &mut Shell<TestHost, B, LiveHelper>, inbox: &Receiver<Msg<Hold>>) {
    while let Ok(m) = inbox.try_recv() {
        shell.handle(m);
    }
    shell.handle(Msg::Event(Event::Tick));
    while let Ok(m) = inbox.try_recv() {
        shell.handle(m);
    }
}

/// A running `/bin/sleep`, killed on drop: a program of this user outside the system folders.
struct Sleeper(std::process::Child);

impl Sleeper {
    fn start() -> Sleeper {
        Sleeper(
            std::process::Command::new("/bin/sleep")
                .arg("600")
                .spawn()
                .expect("sleep"),
        )
    }

    fn pid(&self) -> i32 {
        i32::try_from(self.0.id()).expect("pid")
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The live watcher poll over scripted holders: `LiveBackend::attribute`, with the real processes
/// behind it, for holders that stand for a caffeinate asserting on behalf of `on_behalf_of`. No
/// assertion is made.
struct Attributing {
    live: LiveBackend,
    on_behalf_of: Vec<i32>,
}

impl Backend for Attributing {
    fn system(&mut self) -> System {
        System::default()
    }
    fn holders(&mut self) -> Option<Vec<(Attribution, Kind)>> {
        let me = i32::try_from(std::process::id()).expect("pid");
        let holders: Vec<(Holder<'_>, Kind)> = self
            .on_behalf_of
            .iter()
            .map(|&pid| {
                let h = Holder {
                    pid: me,
                    on_behalf_of: Some(pid),
                    details: None,
                };
                (h, Kind::IdleSystemSleep)
            })
            .collect();
        Some(self.live.attribute(&holders))
    }
    fn set_local(&mut self, want: &KindSet, _details: &str) -> Result<KindSet, LocalError> {
        Ok(want.clone())
    }
    fn login_item(&mut self, set: Option<bool>) -> (bool, Option<String>) {
        (set.unwrap_or(false), None)
    }
}

const SLEEP: &str = "program.cmd:sleep";

// The program rows come from the live processes. A holder on behalf of a running `/bin/sleep` is
// the row `sleep`, named from its argv; one on behalf of this process, the tray itself, is left
// out.
#[test]
fn t11_4_program_rows_from_the_live_processes() {
    let sleeper = Sleeper::start();
    let me = i32::try_from(std::process::id()).expect("pid");
    let dir = temp("rows");
    let (mut shell, inbox) = watcher_shell(&dir, |inst| Attributing {
        live: LiveBackend::new(inst, LoginItem::dev(&dir, 501), None),
        on_behalf_of: vec![sleeper.pid(), me],
    });
    tick_shell(&mut shell, &inbox);
    let view = shell.view();
    assert_eq!(
        row(&view, SLEEP).map(|(title, _)| title),
        Some("sleep".to_owned())
    );
    let programs: Vec<&str> = view
        .menu
        .iter()
        .filter_map(|i| match i {
            Item::Row { id, .. } if id.0.starts_with("program.") => Some(id.0.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(programs, [SLEEP], "the tray's own pid has no row");
    let p = shell.model().programs.values().next().expect("sleep");
    assert_eq!(p.pids.iter().copied().collect::<Vec<_>>(), [sleeper.pid()]);
}

// A real `caffeinate -i -w <pid>` child on behalf of a running `/bin/sleep`: the row, with that
// sleep's pid, appears within 3 s and goes within 13 s of the child's death. Live, so it runs only
// with --ignored, and skips while another caffeinate2-tray runs, whose watcher would extend the
// assertion into a real lid-closed hold. The DEV helper is not running, so this tray opens none.
#[test]
#[ignore = "live: creates a real assertion through /usr/bin/caffeinate"]
fn t11_4_live_a_real_caffeinate_row_appears_and_goes() {
    if !caffeinate2_sys::system::tray_processes().is_empty() {
        eprintln!("skipped: a caffeinate2-tray is running (helper.md DS6)");
        return;
    }
    let sleeper = Sleeper::start();
    let dir = temp("live");
    let (mut shell, inbox) = watcher_shell(&dir, |inst| {
        LiveBackend::new(inst, LoginItem::dev(&dir, 501), None)
    });
    let mut child = std::process::Command::new("/usr/bin/caffeinate")
        .args(["-i", "-w", &sleeper.pid().to_string()])
        .spawn()
        .expect("caffeinate");
    // Another `/bin/sleep` holding an assertion is the same row, so the row must list this one.
    let ours = |shell: &Shell<TestHost, LiveBackend, LiveHelper>| {
        row(&shell.view(), SLEEP).is_some()
            && shell
                .model()
                .programs
                .get(&ProgramKey::cmd("sleep"))
                .is_some_and(|p| p.pids.contains(&sleeper.pid()))
    };
    let start = clock::monotonic();
    while !ours(&shell) {
        assert!(
            clock::monotonic().saturating_sub(start) < Duration::from_secs(3),
            "row within 3 s"
        );
        thread::sleep(Duration::from_millis(500));
        tick_shell(&mut shell, &inbox);
    }
    assert_eq!(
        row(&shell.view(), SLEEP).map(|(t, _)| t).as_deref(),
        Some("sleep")
    );
    let _ = child.kill();
    let _ = child.wait();
    let died = clock::monotonic();
    while ours(&shell) {
        assert!(
            clock::monotonic().saturating_sub(died) < Duration::from_secs(13),
            "gone within 13 s"
        );
        thread::sleep(Duration::from_secs(2));
        tick_shell(&mut shell, &inbox);
    }
}

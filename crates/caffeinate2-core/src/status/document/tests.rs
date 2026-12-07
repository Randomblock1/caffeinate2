//! Status JSON: documents from an injected `SystemProbe` against the golden files
//! (the schema contract), `lid_closed` for each way a hold covers an assertion, and one case per
//! `not_lid_closed` value. Expected values are written out by hand, not derived.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use libcaff::Kind;

use super::{json, report};
use crate::attribution::{AppBundle, ProcessInfo, Processes, Viewer};
use crate::login_item::State;

use crate::status::human;
use crate::status::probe::{SettingsFile, SystemProbe};
use caffeinate2_ipc::client::{ClientError, HelperStatus, Limit, Verdict};
use caffeinate2_ipc::proto::{Battery, Greeting, Status, StatusHold};
use caffeinate2_sys::system::{Power, ThermalLevel};
use jiff::tz::{Offset, TimeZone};
use libcaff::AssertionInfo;

const UID: u32 = 501;
const HOME: &str = "/Users/ann";
/// 2026-11-22T10:00:00-06:00.
const T0: u64 = 1_795_363_200;
const BUILD: &str = "1.0.0+3f2a9c1e07b40123456789abcdef0123";
const TRAY: i32 = 3311;
const CAFF: i32 = 4242;
const MAKE: i32 = 4243;
const CLAUDE: i32 = 63750;
const SPOTIFY: i32 = 812;
const COREAUDIOD: i32 = 190;
const CHROME: i32 = 9001;
const CHROME_HELPER: i32 = 9010;
const BASH: i32 = 700;
const CAFFEINATE: i32 = 701;
const RSYNC: i32 = 5000;
const ZSH: i32 = 600;

#[derive(Debug, Default)]
struct Fake {
    procs: HashMap<i32, (ProcessInfo, Vec<String>)>,
    apps: Vec<AppBundle>,
}

impl Fake {
    fn add(&mut self, pid: i32, parent: i32, uid: u32, path: &str, argv: &[&str]) {
        let name = Path::new(path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut proc = ProcessInfo::new(pid, parent, uid, name).with_path(path);
        proc.started = (uid == UID).then(|| at(T0 - 3600 - u64::try_from(pid).unwrap()));
        let argv = argv.iter().map(|&a| a.to_owned()).collect();
        self.procs.insert(pid, (proc, argv));
    }
}

impl Processes for Fake {
    fn info(&self, pid: i32) -> Option<ProcessInfo> {
        self.procs.get(&pid).map(|(p, _)| p.clone())
    }
    fn argv(&self, pid: i32, _uid: u32) -> Option<Vec<String>> {
        let (p, argv) = self.procs.get(&pid)?;
        (p.uid == UID).then(|| argv.clone())
    }
    fn app(&self, exe: &Path) -> Option<AppBundle> {
        self.apps.iter().find(|a| exe.starts_with(&a.path)).cloned()
    }
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn central() -> TimeZone {
    TimeZone::fixed(Offset::constant(-6))
}

fn processes() -> Fake {
    let mut f = Fake::default();
    f.add(1, 0, 0, "/sbin/launchd", &["/sbin/launchd"]);
    f.add(ZSH, 1, UID, "/bin/zsh", &["-zsh"]);
    f.add(
        TRAY,
        1,
        UID,
        "/Users/ann/.cargo/bin/caffeinate2-tray",
        &["caffeinate2-tray"],
    );
    let claude = "/Users/ann/.local/share/claude/versions/2.1.3";
    f.add(CLAUDE, ZSH, UID, claude, &["claude", "--resume"]);
    f.add(
        CAFF,
        ZSH,
        UID,
        "/opt/homebrew/bin/caff",
        &["caff", "-e", "make", "-j8"],
    );
    f.add(MAKE, CAFF, UID, "/usr/bin/make", &["make", "-j8"]);
    let spotify = "/Applications/Spotify.app/Contents/MacOS/Spotify";
    f.add(SPOTIFY, 1, UID, spotify, &[spotify]);
    f.add(COREAUDIOD, 1, 202, "/usr/sbin/coreaudiod", &[]);
    let chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
    f.add(CHROME, 1, UID, chrome, &[chrome]);
    let renderer = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome \
                    Framework.framework/Helpers/Google Chrome Helper (Renderer).app/Contents/\
                    MacOS/Google Chrome Helper (Renderer)";
    f.add(
        CHROME_HELPER,
        CHROME,
        UID,
        renderer,
        &[renderer, "--type=renderer"],
    );
    f.add(BASH, ZSH, UID, "/bin/bash", &["/bin/bash", "./train.sh"]);
    f.add(
        CAFFEINATE,
        BASH,
        UID,
        "/usr/bin/caffeinate",
        &["caffeinate", "-i"],
    );
    f.add(
        RSYNC,
        ZSH,
        UID,
        "/usr/bin/rsync",
        &["rsync", "-a", "src", "dst"],
    );
    f.apps = vec![
        AppBundle::new(
            "/Applications/Spotify.app",
            "Spotify",
            Some("com.spotify.client".to_owned()),
        ),
        AppBundle::new(
            "/Applications/Google Chrome.app",
            "Google Chrome",
            Some("com.google.Chrome".to_owned()),
        ),
    ];
    f
}

fn assertion(pid: i32, type_name: &str, name: &str, minutes_ago: u64) -> AssertionInfo {
    let mut a = AssertionInfo::new(pid, type_name);
    a.name = name.to_owned();
    a.created = Some(at(T0 - minutes_ago * 60));
    a
}

fn hold(id: u64, name: &str, client_pid: i32, pid: Option<i32>) -> StatusHold {
    StatusHold {
        id,
        paused: None,
        since: T0 - 1800,
        uid: UID,
        client_pid,
        pid,
        deadline: None,
        floor: 15,
        thermal: true,
        resume: false,
        name: name.to_owned(),
        program: None,
    }
}

/// The menu bar's App Watcher hold for the program `key`, on behalf of `pid`.
fn watch_hold(id: u64, name: &str, key: &str, pid: Option<i32>) -> StatusHold {
    StatusHold {
        program: Some(key.to_owned()),
        ..hold(id, name, TRAY, pid)
    }
}

fn helper(holds: Vec<StatusHold>) -> HelperStatus {
    HelperStatus {
        greeting: Greeting {
            proto: 2,
            version: "1.0.0".to_owned(),
            build: BUILD.to_owned(),
            instance: "prod".to_owned(),
        },
        status: Status {
            sleep_disabled: Some(true),
            owned: true,
            battery: Battery::Percent(63),
            draining: false,
            thermal: ThermalLevel::Nominal,
            error: None,
            unsupported: false,
            holds,
        },
    }
}

const SETTINGS: &str = "[watch]\nenabled = true\n\n[[watch.ignore]]\nprogram = \
                        \"app:com.spotify.client\"\nname = \"Spotify\"\nuntil = \"always\"\n";

/// A probe with no assertions and nothing else that could cover one: tray running and
/// App Watcher on, helper current with no holds, on AC, nominal heat.
fn base() -> SystemProbe<Fake> {
    SystemProbe {
        version: "1.0.0",
        generated_at: at(T0) + Duration::from_millis(250),
        zone: central(),
        assertions: Ok(Vec::new()),
        sleep_disabled: Some(false),
        lid_closed: Some(false),
        power: Some(Power {
            battery_percent: Some(80),
            on_ac: true,
        }),
        thermal: Some(ThermalLevel::Nominal),
        helper: Ok(helper(Vec::new())),
        verdict: Verdict::Current,
        record_owned: false,
        tray_pids: vec![TRAY],
        login_item: State::On,
        login_app: None,
        settings_path: PathBuf::from(
            "/Users/ann/Library/Application Support/caffeinate2/config.toml",
        ),
        settings: SettingsFile::parse(SETTINGS),
        viewer: Viewer {
            uid: UID,
            tray_pid: Some(TRAY),
            home: Some(PathBuf::from(HOME)),
        },
        processes: processes(),
    }
}

/// Every holder kind at once.
fn full() -> SystemProbe<Fake> {
    let mut claude = assertion(
        CLAUDE,
        "PreventUserIdleSystemSleep",
        "Claude Code is running",
        25,
    );
    claude.process_name = Some("2.1.3".to_owned());
    let mut caff = assertion(CAFF, "PreventUserIdleSystemSleep", "caffeinate2", 30);
    caff.process_name = Some("caff".to_owned());
    caff.details = Some("caff: while 'make' runs, for at most 2h".to_owned());
    caff.on_behalf_of_pid = Some(MAKE);
    let mut spotify = assertion(SPOTIFY, "NoDisplaySleepAssertion", "Playing audio", 5);
    spotify.kind = Some(Kind::IdleDisplaySleep);
    spotify.process_name = Some("Spotify".to_owned());
    let audio = assertion(
        COREAUDIOD,
        "PreventUserIdleSystemSleep",
        "com.apple.audio.context",
        5,
    );
    let tray = assertion(TRAY, "PreventUserIdleSystemSleep", "caffeinate2-tray", 40);
    let chrome = assertion(
        CHROME_HELPER,
        "PreventUserIdleDisplaySleep",
        "Video Wake Lock",
        3,
    );
    let mut train = assertion(
        CAFFEINATE,
        "PreventUserIdleSystemSleep",
        "caffeinate command-line tool",
        50,
    );
    train.details = Some("caffeinate asserting on behalf of './train.sh' (pid 700)".to_owned());
    train.created = Some(at(T0 - 3000) + Duration::from_millis(7));
    let rsync = assertion(RSYNC, "PreventDiskIdle", "rsync", 1);
    let mut active_bt = assertion(SPOTIFY, "BackgroundTask", "sync", 2);
    active_bt.created = None;

    let mut make_hold = hold(3, "caff: make", CAFF, None);
    make_hold.deadline = Some(T0 + 5400);
    let mut p = base();
    p.assertions = Ok(vec![
        audio, spotify, active_bt, train, chrome, tray, caff, rsync, claude,
    ]);
    p.sleep_disabled = Some(true);
    p.lid_closed = Some(true);
    p.power = Some(Power {
        battery_percent: Some(63),
        on_ac: true,
    });
    p.record_owned = true;
    // One limit set, one left out, one bad: on AC none of them changes what is covered.
    p.settings = SettingsFile::parse(&format!(
        "{SETTINGS}\n[lid_closed]\nbattery_floor = 20\nresume = \"yes\"\n"
    ));
    p.helper = Ok(helper(vec![
        make_hold,
        watch_hold(4, "menu bar: claude", "cmd:claude", Some(CLAUDE)),
        watch_hold(
            5,
            "menu bar: Google Chrome",
            "app:com.google.Chrome",
            Some(CHROME),
        ),
        watch_hold(6, "menu bar: train.sh", "cmd:train.sh", Some(BASH)),
    ]));
    p
}

fn golden(name: &str) -> String {
    let path = format!(
        "{}/tests/golden/status_json/{name}",
        env!("CARGO_MANIFEST_DIR")
    );

    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn document(p: &SystemProbe<Fake>) -> String {
    format!("{}\n", json(&report(p).unwrap()))
}

/// The JSON of the assertion of `pid` with type `type_name`, parsed back.
fn row(p: &SystemProbe<Fake>, pid: i32) -> serde_json::Value {
    let doc: serde_json::Value = serde_json::from_str(&document(p)).unwrap();
    let rows = doc["assertions"].as_array().unwrap();
    let mine: Vec<_> = rows.iter().filter(|r| r["pid"] == pid).collect();
    assert_eq!(mine.len(), 1, "one assertion of pid {pid}");
    mine[0].clone()
}

fn coverage(p: &SystemProbe<Fake>, pid: i32) -> (bool, Option<String>) {
    let r = row(p, pid);
    (
        r["lid_closed"].as_bool().unwrap(),
        r["not_lid_closed"].as_str().map(str::to_owned),
    )
}

fn with(p: &mut SystemProbe<Fake>, a: AssertionInfo) {
    p.assertions.as_mut().unwrap().push(a);
}

fn idle(pid: i32) -> AssertionInfo {
    assertion(pid, "PreventUserIdleSystemSleep", "x", 1)
}

// ── goldens ──

// The full document, byte for byte (`serde_json::to_string_pretty` + `\n`).
#[test]
fn c4_1_status_json_golden_full() {
    let text = document(&full());
    assert_eq!(text, golden("full.json"));
    // The writer's byte compatibility with `to_string_pretty` is `json`'s own test.
    assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
}

// Every nullable field null, empty arrays, the helper not installed, a broken
// settings file.
#[test]
fn c4_1_status_json_golden_bare() {
    let mut p = base();
    p.sleep_disabled = Some(false);
    p.lid_closed = None;
    p.power = None;
    p.thermal = None;
    p.helper = Err(ClientError::NotInstalled);
    p.verdict = Verdict::NotInstalled;
    p.tray_pids = Vec::new();
    p.viewer.tray_pid = None;
    p.login_item = State::Off;
    p.settings_path = PathBuf::from(
        "/Users/ann/Library/Caches/com.randomblock1.caffeinate2.dev/tray/config.toml",
    );
    p.settings = SettingsFile::parse("[options\n");
    assert!(p.settings.read.is_err());
    assert_eq!(document(&p), golden("bare.json"));
}

// Field by field against the full fixture, independent of the golden.
#[test]
fn c4_1_status_json_fields() {
    let doc: serde_json::Value = serde_json::from_str(&document(&full())).unwrap();
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["generated_at"], "2026-11-22T10:00:00.250-06:00");
    assert_eq!(doc["caffeinate2"]["version"], "1.0.0");
    let sys = &doc["system"];
    assert_eq!(sys["sleep_disabled"], true);
    assert_eq!(sys["sleep_disabled_by"], "caffeinate2");
    assert_eq!(sys["lid"], "closed");
    assert_eq!(sys["power"]["source"], "ac");
    assert_eq!(sys["power"]["battery_percent"], 63);
    assert_eq!(sys["thermal"], "nominal");
    let prevented = &sys["prevented"];
    assert_eq!(prevented["idle_system_sleep"], true);
    assert_eq!(prevented["display_sleep"], true);
    assert_eq!(prevented["system_sleep"], false);
    assert_eq!(prevented["disk_idle"], true);
    assert_eq!(prevented["user_active"], false);

    // Sorted by pid, then type.
    let order: Vec<(i64, String)> = doc["assertions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["pid"].as_i64().unwrap(),
                r["type"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);
    assert_eq!(order[2], (812, "BackgroundTask".to_owned()));
    assert_eq!(order[3], (812, "NoDisplaySleepAssertion".to_owned()));

    let p = full();
    let train = row(&p, CAFFEINATE);
    assert_eq!(train["app"]["pid"], BASH);
    assert_eq!(train["app"]["key"], "cmd:train.sh");
    assert_eq!(train["app"]["name"], "train.sh");
    assert_eq!(train["app"]["path"], "/bin/bash");
    assert_eq!(train["created_at"], "2026-11-22T09:10:00.007-06:00");
    let chrome = row(&p, CHROME_HELPER);
    assert_eq!(chrome["kind"], "display_sleep");
    assert_eq!(chrome["app"]["pid"], CHROME_HELPER);
    assert_eq!(chrome["app"]["key"], "app:com.google.Chrome");
    assert_eq!(chrome["app"]["bundle_id"], "com.google.Chrome");
    assert_eq!(chrome["app"]["path"], "/Applications/Google Chrome.app");
    let caff = row(&p, CAFF);
    assert_eq!(caff["on_behalf_of_pid"], MAKE);
    assert_eq!(caff["app"]["key"], "cmd:make");
    let claude = row(&p, CLAUDE);
    assert_eq!(claude["app"]["key"], "cmd:claude");
    assert_eq!(claude["process"], "2.1.3");
    assert_eq!(claude["system"], false);
    assert_eq!(row(&p, COREAUDIOD)["system"], true);

    let helper = &doc["helper"];
    assert_eq!(helper["state"], "current");
    assert_eq!(helper["build"], BUILD);
    assert_eq!(helper["protocol"], 2);
    assert_eq!(helper["error"], serde_json::Value::Null);
    assert_eq!(helper["stranded"], false);
    let h = &helper["holds"][0];
    assert_eq!(h["id"], 3);
    assert_eq!(h["name"], "caff: make");
    assert_eq!(h["state"], "active");
    assert_eq!(h["pid"], serde_json::Value::Null);
    assert_eq!(h["client_pid"], CAFF);
    assert_eq!(h["since"], "2026-11-22T09:30:00.000-06:00");
    assert_eq!(h["ends_at"], "2026-11-22T11:30:00.000-06:00");
    assert_eq!(h["battery_floor"], 15);
    assert_eq!(h["sleep_when_hot"], true);
    assert_eq!(h["resume"], false);
    assert_eq!(doc["menu_bar"]["running"], true);
    assert_eq!(doc["menu_bar"]["pid"], TRAY);
    assert_eq!(doc["menu_bar"]["login_item"], "on");
    assert_eq!(
        doc["config"]["path"],
        "/Users/ann/Library/Application Support/caffeinate2/config.toml"
    );
    assert_eq!(doc["config"]["error"], serde_json::Value::Null);
}

// ── lid_closed: which holds cover an assertion ──

// An App Watcher hold covers its program's assertions, on any of its processes, matched by the
// program key it carries.
#[test]
fn c4_1_covered_by_a_watch_hold_on_its_program() {
    let mut p = base();
    with(
        &mut p,
        assertion(
            CHROME_HELPER,
            "PreventUserIdleDisplaySleep",
            "Video Wake Lock",
            3,
        ),
    );
    p.helper = Ok(helper(vec![watch_hold(
        5,
        "menu bar: Google Chrome",
        "app:com.google.Chrome",
        None,
    )]));
    assert_eq!(coverage(&p, CHROME_HELPER), (true, None));
    // R-A14: `caffeinate ./train.sh`, whose subject is a bash: the key carried, not the pid.
    let mut p = base();
    let mut a = idle(CAFFEINATE);
    a.details = Some("caffeinate asserting on behalf of './train.sh' (pid 700)".to_owned());
    with(&mut p, a);
    p.helper = Ok(helper(vec![watch_hold(
        6,
        "menu bar: train.sh",
        "cmd:train.sh",
        Some(BASH),
    )]));
    assert_eq!(coverage(&p, CAFFEINATE), (true, None));
    p.helper = Ok(helper(vec![watch_hold(6, "x", "cmd:other", Some(BASH))]));
    assert!(!coverage(&p, CAFFEINATE).0);
}

// Names never match: a session hold named like the menu bar's App Watcher holds covers only its
// client's assertions, and a watch hold never covers its client (the menu bar) or another
// program, so the menu bar's own assertion is not in Lid-Closed Mode unless its session is.
#[test]
fn c4_1_covered_never_by_name_and_the_menu_bar_only_by_its_session() {
    let mut p = base();
    with(
        &mut p,
        assertion(
            CHROME_HELPER,
            "PreventUserIdleDisplaySleep",
            "Video Wake Lock",
            3,
        ),
    );
    with(
        &mut p,
        assertion(TRAY, "PreventUserIdleSystemSleep", "caffeinate2-tray", 40),
    );
    p.helper = Ok(helper(vec![
        hold(5, "menu bar: Google Chrome", CHROME, None),
        watch_hold(4, "menu bar: claude", "cmd:claude", Some(CLAUDE)),
    ]));
    assert!(!coverage(&p, CHROME_HELPER).0);
    assert_eq!(coverage(&p, TRAY), (false, Some("system".to_owned())));
    // The menu bar's Lid-Closed Mode session covers its own assertion.
    p.helper = Ok(helper(vec![hold(1, "menu bar", TRAY, None)]));
    assert_eq!(coverage(&p, TRAY), (true, None));
}

// `caff -e make`: the hold is tagged with make's pid, so it covers make's own assertions as well
// as caff's (which it holds on make's behalf).
#[test]
fn c4_1_covered_caff_e_command_by_its_pid() {
    let mut p = base();
    let mut a = idle(CAFF);
    a.on_behalf_of_pid = Some(MAKE);
    with(&mut p, a);
    with(&mut p, idle(MAKE));
    p.helper = Ok(helper(vec![hold(3, "caff: make", CAFF, Some(MAKE))]));
    assert_eq!(coverage(&p, CAFF), (true, None));
    assert_eq!(coverage(&p, MAKE), (true, None));
}

// `caff -e`: the hold's client_pid is the assertion's pid.
#[test]
fn c4_1_lid_closed_caff_e_by_client_pid() {
    let mut p = base();
    let mut a = idle(CAFF);
    a.on_behalf_of_pid = Some(MAKE);
    with(&mut p, a);
    p.helper = Ok(helper(vec![hold(3, "caff: make", CAFF, None)]));
    assert_eq!(coverage(&p, CAFF), (true, None));
}

// `caff -e -w`: the key of the hold's pid is the assertion's program.
#[test]
fn c4_1_lid_closed_caff_e_w_by_key() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    p.helper = Ok(helper(vec![hold(8, "caff: -w 63750", CAFF, Some(CLAUDE))]));
    assert_eq!(coverage(&p, CLAUDE), (true, None));
}

// A paused hold covers nothing; here the reason is the low battery that paused it.
#[test]
fn c4_1_lid_closed_paused_hold_is_not() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    let mut h = watch_hold(4, "menu bar: claude", "cmd:claude", Some(CLAUDE));
    h.paused = Some(Limit::Battery);
    h.resume = true;
    p.helper = Ok(helper(vec![h]));
    p.power = Some(Power {
        battery_percent: Some(12),
        on_ac: false,
    });
    assert_eq!(coverage(&p, CLAUDE), (false, Some("battery".to_owned())));
}

// ── not_lid_closed, one case each ──

fn reason(p: &SystemProbe<Fake>, pid: i32) -> String {
    let (lid_closed, why) = coverage(p, pid);
    assert!(!lid_closed);
    why.unwrap()
}

#[test]
fn c4_1_not_lid_closed_kind() {
    let mut p = base();
    with(&mut p, assertion(RSYNC, "PreventDiskIdle", "rsync", 1));
    with(&mut p, assertion(CLAUDE, "BackgroundTask", "x", 1));
    assert_eq!(reason(&p, RSYNC), "kind");
    assert_eq!(reason(&p, CLAUDE), "kind");
    assert_eq!(row(&p, CLAUDE)["kind"], "other");
}

#[test]
fn c4_1_not_lid_closed_system() {
    let mut p = base();
    with(&mut p, idle(COREAUDIOD));
    assert_eq!(reason(&p, COREAUDIOD), "system");
}

#[test]
fn c4_1_not_lid_closed_watcher_off() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    p.tray_pids = Vec::new();
    assert_eq!(reason(&p, CLAUDE), "watcher_off");
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    p.settings = SettingsFile::parse("[watch]\nenabled = false\n");
    assert_eq!(reason(&p, CLAUDE), "watcher_off");
    // A broken file without a menu bar is still `watcher_off`.
    p.settings = SettingsFile::parse("[programs\n");
    p.tray_pids = Vec::new();
    assert_eq!(reason(&p, CLAUDE), "watcher_off");
}

// With a syntax error the menu bar keeps its last good `[watch]` and ignores,
// which status cannot see, so neither `watcher_off` (with a menu bar running) nor `ignored` is
// claimed; `[lid_closed]` takes its defaults (floor 15), so `battery` still is.
#[test]
fn c4_1_not_lid_closed_settings_syntax_error() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    with(
        &mut p,
        assertion(SPOTIFY, "NoDisplaySleepAssertion", "Playing audio", 5),
    );
    p.settings = SettingsFile::parse("[watch]\nenabled = true\n[[watch.ignore]\n");
    assert!(p.settings.read.is_err());
    assert_eq!(reason(&p, CLAUDE), "unknown");
    assert_eq!(reason(&p, SPOTIFY), "unknown");
    p.power = Some(Power {
        battery_percent: Some(15),
        on_ac: false,
    });
    assert_eq!(reason(&p, CLAUDE), "battery");
}

// The first reason that applies wins. One case per adjacent pair, both reasons true.
#[test]
fn c4_1_not_lid_closed_order() {
    let low_battery = Some(Power {
        battery_percent: Some(10),
        on_ac: false,
    });
    // kind before system: a system program's disk-idle assertion.
    let mut p = base();
    with(&mut p, assertion(COREAUDIOD, "PreventDiskIdle", "x", 1));
    assert_eq!(reason(&p, COREAUDIOD), "kind");
    // system before watcher_off.
    let mut p = base();
    with(&mut p, idle(COREAUDIOD));
    p.tray_pids = Vec::new();
    assert_eq!(reason(&p, COREAUDIOD), "system");
    // watcher_off before ignored: Spotify is ignored by SETTINGS.
    let spotify = || assertion(SPOTIFY, "NoDisplaySleepAssertion", "Playing audio", 5);
    let mut p = base();
    with(&mut p, spotify());
    p.tray_pids = Vec::new();
    assert_eq!(reason(&p, SPOTIFY), "watcher_off");
    // ignored before helper.
    let mut p = base();
    with(&mut p, spotify());
    p.helper = Err(ClientError::NotInstalled);
    p.verdict = Verdict::NotInstalled;
    assert_eq!(reason(&p, SPOTIFY), "ignored");
    // helper before battery.
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    p.helper = Err(ClientError::NotRunning);
    p.verdict = Verdict::NotRunning;
    p.power = low_battery;
    assert_eq!(reason(&p, CLAUDE), "helper");
    // battery before thermal.
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    p.power = low_battery;
    p.thermal = Some(ThermalLevel::Sleeping);
    assert_eq!(reason(&p, CLAUDE), "battery");
    // system before a paused cover's cause: coreaudiod with a hold on its pid paused.
    let mut p = base();
    with(&mut p, idle(COREAUDIOD));
    let mut h = hold(9, "caff: -w 88", CAFF, Some(COREAUDIOD));
    h.paused = Some(Limit::Battery);
    p.helper = Ok(helper(vec![h]));
    assert_eq!(reason(&p, COREAUDIOD), "system");
    // A paused cover's battery before its heat, whatever order STATUS lists them in.
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    let mut hot = hold(10, "caff: -w 63750", CAFF, Some(CLAUDE));
    hot.paused = Some(Limit::Thermal);
    let mut low = watch_hold(11, "menu bar: claude", "cmd:claude", Some(CLAUDE));
    low.paused = Some(Limit::Battery);
    p.helper = Ok(helper(vec![hot, low]));
    assert_eq!(reason(&p, CLAUDE), "battery");
}

// The cause beats the watcher state: a `caff -e` assertion covered only by a hold paused for low
// battery reads `battery` even with no menu bar running, and on AC, where the settings' floor
// does not apply. A hold paused by heat reads
// `thermal`. With no paused hold covering it, no menu bar is still `watcher_off`.
#[test]
fn c4_1_not_lid_closed_paused_cover_beats_watcher_off() {
    let mut p = base();
    let mut a = idle(CAFF);
    a.on_behalf_of_pid = Some(MAKE);
    with(&mut p, a);
    p.tray_pids = Vec::new();
    let paused = |limit| {
        let mut h = hold(3, "caff: make", CAFF, None);
        h.paused = Some(limit);
        h
    };
    p.helper = Ok(helper(vec![paused(Limit::Battery)]));
    assert_eq!(reason(&p, CAFF), "battery");
    p.helper = Ok(helper(vec![paused(Limit::Thermal)]));
    assert_eq!(reason(&p, CAFF), "thermal");
    p.helper = Ok(helper(vec![hold(4, "caff: other", CHROME, None)]));
    assert_eq!(reason(&p, CAFF), "watcher_off");
}

// Each STATUS hold is matched with the key of its own pid: a hold without a pid next to one
// with a pid must not borrow that pid's key.
#[test]
fn c4_1_lid_closed_hold_keys_stay_aligned() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    let mut paused = hold(2, "caff: -w 63750", CAFF, Some(CLAUDE));
    paused.paused = Some(Limit::Thermal);
    p.helper = Ok(helper(vec![hold(1, "caff: make", CAFF, None), paused]));
    assert_eq!(coverage(&p, CLAUDE), (false, Some("thermal".to_owned())));
    p.helper = Ok(helper(vec![
        hold(1, "caff: make", CAFF, None),
        hold(2, "caff: -w 63750", CAFF, Some(CLAUDE)),
    ]));
    assert_eq!(coverage(&p, CLAUDE), (true, None));
}

// Only active assertions are listed: one powerd lists at level 0 is left out, and does not
// count in `prevented`.
#[test]
fn c4_1_inactive_assertions_left_out() {
    let mut p = base();
    let mut off = assertion(RSYNC, "PreventDiskIdle", "rsync", 1);
    off.active = false;
    with(&mut p, off);
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["assertions"], serde_json::json!([]));
    assert_eq!(doc["system"]["prevented"]["disk_idle"], false);
}

// `sleep_disabled`: the real setting; when it cannot be read, STATUS's view of it,
// else false.
#[test]
fn c4_1_sleep_disabled_sources() {
    let mut p = base();
    p.sleep_disabled = Some(false);
    if let Ok(h) = &mut p.helper {
        h.status.sleep_disabled = Some(true);
    }
    assert!(!report(&p).unwrap().sleep_disabled);
    p.sleep_disabled = None;
    assert!(report(&p).unwrap().sleep_disabled);
    p.helper = Err(ClientError::NotRunning);
    p.verdict = Verdict::NotRunning;
    let r = report(&p).unwrap();
    assert!(!r.sleep_disabled);
    assert_eq!(r.sleep_disabled_by, None);
}

// STATUS accepts any u64 `since` and `deadline`: the timestamps clamp to year 9999 instead of
// overflowing (release builds check overflow, and status must not abort). jiff's range ends
// at 9999-12-30T22:00:00.999999999Z.
#[test]
fn c2_6_2_huge_hold_times_clamp() {
    let mut p = base();
    let mut h = hold(9, "x", 1, None);
    h.since = 10_000_000_000_000_000;
    h.deadline = Some(u64::MAX);
    p.helper = Ok(helper(vec![h]));
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    let h = &doc["helper"]["holds"][0];
    assert_eq!(h["since"], "9999-12-30T16:00:00.999-06:00");
    assert_eq!(h["ends_at"], "9999-12-30T16:00:00.999-06:00");
}

// `helper.protocol` is the greeting's PROTO, also when it is not ours; an
// unrecognisable greeting has none.
#[test]
fn c4_1_incompatible_helper_protocol() {
    let mut p = base();
    p.helper = Err(ClientError::Incompatible { proto: 9 });
    p.verdict = Verdict::Incompatible;
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["helper"]["state"], "incompatible");
    assert_eq!(doc["helper"]["protocol"], 9);
    assert_eq!(doc["helper"]["build"], serde_json::Value::Null);
    assert_eq!(doc["helper"]["holds"], serde_json::Value::Null);
    p.helper = Err(ClientError::Incompatible { proto: 0 });
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["helper"]["protocol"], serde_json::Value::Null);
}

#[test]
fn c4_1_not_lid_closed_ignored() {
    let mut p = base();
    with(
        &mut p,
        assertion(SPOTIFY, "NoDisplaySleepAssertion", "Playing audio", 5),
    );
    assert_eq!(reason(&p, SPOTIFY), "ignored");
    // An expired timed rule no longer applies; one still running does.
    let rule = |until: &str| {
        format!(
            "[watch]\nenabled = true\n[[watch.ignore]]\nprogram = \"cmd:claude\"\nuntil = \"{until}\"\n"
        )
    };
    with(&mut p, idle(CLAUDE));
    p.settings = SettingsFile::parse(&rule("2026-11-22T10:00:01-06:00"));
    assert_eq!(reason(&p, CLAUDE), "ignored");
    p.settings = SettingsFile::parse(&rule("2026-11-22T09:59:59-06:00"));
    assert_eq!(reason(&p, CLAUDE), "unknown");
}

#[test]
fn c4_1_not_lid_closed_helper() {
    for (verdict, error) in [
        (Verdict::NotInstalled, ClientError::NotInstalled),
        (Verdict::NotRunning, ClientError::NotRunning),
        (Verdict::NotAdmin, ClientError::NotAdmin),
        (
            Verdict::Incompatible,
            ClientError::Incompatible { proto: 9 },
        ),
    ] {
        let mut p = base();
        with(&mut p, idle(CLAUDE));
        p.helper = Err(error);
        p.verdict = verdict;
        assert_eq!(reason(&p, CLAUDE), "helper", "{verdict:?}");
    }
    // Stale and unknown helpers work.
    for verdict in [Verdict::Stale, Verdict::Unknown] {
        let mut p = base();
        with(&mut p, idle(CLAUDE));
        p.verdict = verdict;
        assert_eq!(reason(&p, CLAUDE), "unknown", "{verdict:?}");
    }
}

#[test]
fn c4_1_not_lid_closed_battery() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    let on_battery = |percent| {
        Some(Power {
            battery_percent: Some(percent),
            on_ac: false,
        })
    };
    p.power = on_battery(15);
    assert_eq!(reason(&p, CLAUDE), "battery");
    p.power = on_battery(16);
    assert_eq!(reason(&p, CLAUDE), "unknown");
    // On AC, with the floor off, or an unreadable battery: no battery reason.
    p.power = Some(Power {
        battery_percent: Some(5),
        on_ac: true,
    });
    assert_eq!(reason(&p, CLAUDE), "unknown");
    p.power = on_battery(5);
    p.settings =
        SettingsFile::parse("[watch]\nenabled = true\n[lid_closed]\nbattery_floor = \"off\"\n");
    assert_eq!(reason(&p, CLAUDE), "unknown");
    p.settings = SettingsFile::parse("[watch]\nenabled = true\n[lid_closed]\nbattery_floor = 30\n");
    p.power = on_battery(30);
    assert_eq!(reason(&p, CLAUDE), "battery");
    p.power = None;
    assert_eq!(reason(&p, CLAUDE), "unknown");
}

#[test]
fn c4_1_not_lid_closed_thermal() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    p.thermal = Some(ThermalLevel::Sleeping);
    assert_eq!(reason(&p, CLAUDE), "thermal");
    p.thermal = Some(ThermalLevel::Trapping);
    assert_eq!(reason(&p, CLAUDE), "unknown");
    p.thermal = Some(ThermalLevel::Sleeping);
    p.settings =
        SettingsFile::parse("[watch]\nenabled = true\n[lid_closed]\nsleep_when_hot = false\n");
    assert_eq!(reason(&p, CLAUDE), "unknown");
}

#[test]
fn c4_1_not_lid_closed_unknown() {
    let mut p = base();
    with(&mut p, idle(CLAUDE));
    assert_eq!(reason(&p, CLAUDE), "unknown");
}

// ── helper and system fields ──

// A stranded disable: record present, helper unreachable, setting on. `sleep_disabled_by` then
// comes from the record.
#[test]
fn h8_2_stranded() {
    let mut p = base();
    p.helper = Err(ClientError::NotRunning);
    p.verdict = Verdict::NotRunning;
    p.sleep_disabled = Some(true);
    p.record_owned = true;
    let r = report(&p).unwrap();
    assert!(r.helper.stranded);
    assert_eq!(r.sleep_disabled_by, Some("caffeinate2"));
    assert_eq!(r.helper.holds, None);
    assert!(human::render(&r, false, None).contains(human::STRANDED));
    p.record_owned = false;
    let r = report(&p).unwrap();
    assert!(!r.helper.stranded);
    assert_eq!(r.sleep_disabled_by, Some("other"));
    // A helper that answers is not stranded, and its `owned` decides.
    let mut p = base();
    p.sleep_disabled = Some(true);
    p.record_owned = true;
    if let Ok(h) = &mut p.helper {
        h.status.owned = false;
    }
    let r = report(&p).unwrap();
    assert!(!r.helper.stranded);
    assert_eq!(r.sleep_disabled_by, Some("other"));
}

// `helper.error` is STATUS `error`; `paused_*` states; a broken login item.
#[test]
fn c4_1_helper_error_paused_states_and_broken_login_item() {
    let mut p = base();
    let mut a = hold(1, "a", 1, None);
    a.paused = Some(Limit::Battery);
    let mut b = hold(2, "b", 1, None);
    b.paused = Some(Limit::Thermal);
    b.floor = 0;
    p.helper = Ok(helper(vec![a, b]));
    if let Ok(h) = &mut p.helper {
        h.status.error = Some("set-failed".to_owned());
    }
    p.login_item = State::Broken {
        program: PathBuf::from("/x/caffeinate2-tray"),
    };
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["helper"]["error"], "set-failed");
    assert_eq!(doc["helper"]["holds"][0]["state"], "paused_battery");
    assert_eq!(doc["helper"]["holds"][1]["state"], "paused_thermal");
    assert_eq!(doc["helper"]["holds"][1]["battery_floor"], 0);
    assert_eq!(doc["menu_bar"]["login_item"], "broken");
}

// caffeinate2.app's own login item, from the record it keeps: in the JSON beside the
// LaunchAgent's state, and in the human menu bar line.
#[test]
fn the_app_login_item_is_reported() {
    let mut p = base();
    p.login_item = State::Off;
    p.login_app = Some(crate::login_item::AppRecord {
        app: PathBuf::from("/Applications/caffeinate2.app"),
        registered: true,
        needs_approval: false,
    });
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["menu_bar"]["login_item"], "off");
    assert_eq!(
        doc["menu_bar"]["app_login_item"],
        serde_json::json!({
            "app": "/Applications/caffeinate2.app",
            "starts": true,
            "needs_approval": false
        })
    );
    let line = |p: &SystemProbe<Fake>| {
        let r = report(p).unwrap();
        human::render(&r, false, Some(Path::new(HOME)))
            .lines()
            .find(|l| l.starts_with("Menu bar"))
            .unwrap()
            .to_owned()
    };
    assert!(
        line(&p).ends_with("; starts at login, registered by caffeinate2.app (SMAppService)"),
        "{}",
        line(&p)
    );
    if let Some(a) = &mut p.login_app {
        a.needs_approval = true;
    }
    assert!(
        line(&p).ends_with(
            "; does not start at login: registered by caffeinate2.app (SMAppService), but not \
             allowed in System Settings"
        ),
        "{}",
        line(&p)
    );
    if let Some(a) = &mut p.login_app {
        a.registered = false;
    }
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["menu_bar"]["app_login_item"], serde_json::Value::Null);
    assert!(line(&p).ends_with("; does not start at login"));
}

// "could not read power assertions" when the snapshot fails; no document, the failure's IOReturn.
#[test]
fn c4_1_snapshot_failure_is_e150() {
    let mut p = base();
    p.assertions = Err(Some(libcaff::IoReturn::ERROR));
    assert_eq!(report(&p).unwrap_err(), Some(libcaff::IoReturn::ERROR));
}

// A holder that cannot be read any more is still listed, under powerd's process name.
#[test]
fn c4_1_unreadable_holder_is_listed() {
    let mut p = base();
    let mut a = idle(31_337);
    a.process_name = Some("gone".to_owned());
    with(&mut p, a);
    let r = row(&p, 31_337);
    assert_eq!(r["app"]["pid"], 31_337);
    assert_eq!(r["app"]["key"], "cmd:gone");
    assert_eq!(r["app"]["path"], serde_json::Value::Null);
    assert_eq!(r["system"], false);
}

// RFC 3339 with the local offset and milliseconds; offset 0 is `Z`, and +05:45 keeps minutes.
#[test]
fn c2_6_2_timestamps() {
    assert_eq!(
        super::rfc3339_ms(1_795_363_200_250, &central()),
        "2026-11-22T10:00:00.250-06:00"
    );
    assert_eq!(
        super::rfc3339_ms(0, &TimeZone::UTC),
        "1970-01-01T00:00:00.000Z"
    );
    let kathmandu = TimeZone::fixed(Offset::from_seconds(5 * 3600 + 45 * 60).unwrap());
    assert_eq!(
        super::rfc3339_ms(951_782_400_999, &kathmandu),
        "2000-02-29T05:45:00.999+05:45"
    );
    assert_eq!(
        super::rfc3339_ms(-1, &TimeZone::UTC),
        "1969-12-31T23:59:59.999Z"
    );
    // The offset at the instant, not at now: New York in July and in December.
    let new_york = TimeZone::get("America/New_York").unwrap();
    assert_eq!(
        super::rfc3339_ms(1_782_907_200_000, &new_york),
        "2026-07-01T08:00:00.000-04:00"
    );
    assert_eq!(
        super::rfc3339_ms(1_796_133_600_000, &new_york),
        "2026-12-01T09:00:00.000-05:00"
    );
}

// ── human output ──

// A helper on a macOS without the setter: JSON flags it and the Helper line says what it means.
#[test]
fn unsupported_helper_is_reported() {
    let mut p = full();
    if let Ok(h) = p.helper.as_mut() {
        h.status.unsupported = true;
        h.status.holds.clear();
    }
    let r = report(&p).unwrap();
    assert!(r.helper.unsupported);
    let doc: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
    assert_eq!(doc["helper"]["unsupported"], true);
    let text = human::render(&r, false, Some(Path::new(HOME)));
    let line = text.lines().find(|l| l.starts_with("Helper")).unwrap();
    assert_eq!(
        line,
        "Helper           current (protocol 2); this macOS cannot turn sleep off for it, so \
         Lid-Closed Mode is unavailable (remove it with: caff helper uninstall)"
    );
}

// The human output (unstable): its shape; system programs only with -v, other types
// (BackgroundTask) without it too.
#[test]
fn c2_6_1_human_output() {
    let r = report(&full()).unwrap();
    let text = human::render(&r, false, Some(Path::new(HOME)));
    assert_eq!(
        text,
        "\
Sleep            prevented: idle sleep, display sleep, disk idle; lid closed, staying awake (SleepDisabled on, set by caffeinate2)
Power            AC power, battery 63%; thermal nominal
Helper           current (protocol 2)
Lid-Closed Mode  4 holds
  #3   caff: make                by pid 4242                 active   1h 30m left   floor 15%, sleeps when hot
  #4   menu bar: claude          by pid 3311 for pid 63750   active                 floor 15%, sleeps when hot
  #5   menu bar: Google Chrome   by pid 3311 for pid 9001    active                 floor 15%, sleeps when hot
  #6   menu bar: train.sh        by pid 3311 for pid 700     active                 floor 15%, sleeps when hot
Limits           battery floor 20%, sleep when hot, auto-resume; defaults: sleep_when_hot, resume (bad value)
Keeping awake
  train.sh (pid 700)         idle sleep       Lid-Closed Mode
  Spotify (pid 812)          BackgroundTask
  Spotify (pid 812)          display          not in Lid-Closed Mode: ignored by App Watcher
  make (pid 4243)            idle sleep       Lid-Closed Mode
  rsync (pid 5000)           disk idle
  Google Chrome (pid 9010)   display          Lid-Closed Mode
  claude (pid 63750)         idle sleep       Lid-Closed Mode
Menu bar         running (pid 3311); starts at login
Settings         ~/Library/Application Support/caffeinate2/config.toml (bad values at their defaults: lid_closed.resume (line 11))
"
    );
    let verbose = human::render(&r, true, Some(Path::new(HOME)));
    // -v: system programs, each hold's program, each assertion's age and who holds it for whom.
    let rows = verbose
        .lines()
        .skip_while(|l| !l.starts_with("Lid-Closed Mode"))
        .take_while(|l| !l.starts_with("Menu bar"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        rows,
        "\
Lid-Closed Mode  4 holds
  #3   caff: make                                        by pid 4242                 active   1h 30m left   floor 15%, sleeps when hot
  #4   menu bar: claude (cmd:claude)                     by pid 3311 for pid 63750   active                 floor 15%, sleeps when hot
  #5   menu bar: Google Chrome (app:com.google.Chrome)   by pid 3311 for pid 9001    active                 floor 15%, sleeps when hot
  #6   menu bar: train.sh (cmd:train.sh)                 by pid 3311 for pid 700     active                 floor 15%, sleeps when hot
Limits           battery floor 20%, sleep when hot, auto-resume; defaults: sleep_when_hot, resume (bad value)
Keeping awake
  coreaudiod (pid 190)          idle sleep       age 5m    by pid 190                 not in Lid-Closed Mode: system program
  train.sh (pid 700)            idle sleep       age 50m   by pid 701                 Lid-Closed Mode
  Spotify (pid 812)             BackgroundTask             by pid 812
  Spotify (pid 812)             display          age 5m    by pid 812                 not in Lid-Closed Mode: ignored by App Watcher
  caffeinate2-tray (pid 3311)   idle sleep       age 40m   by pid 3311                not in Lid-Closed Mode: system program
  make (pid 4243)               idle sleep       age 30m   by pid 4242 for pid 4243   Lid-Closed Mode
  rsync (pid 5000)              disk idle        age 1m    by pid 5000
  Google Chrome (pid 9010)      display          age 3m    by pid 9010                Lid-Closed Mode
  claude (pid 63750)            idle sleep       age 25m   by pid 63750               Lid-Closed Mode"
    );

    let mut p = base();
    let r = report(&p).unwrap();
    assert!(
        human::render(&r, false, None).contains("Keeping awake    powerd reported no assertions\n"),
        "the text column of every label line is the same"
    );
    with(&mut p, idle(COREAUDIOD));
    let r = report(&p).unwrap();
    assert!(human::render(&r, false, None).contains("nothing but system programs"));
}

// Names come from other programs (another user's p_comm with -v, client hold names): control
// characters are escaped, so they cannot drive the terminal or forge lines.
#[test]
fn c2_6_1_human_output_escapes_control_characters() {
    let mut p = base();
    p.processes
        .add(7200, 1, 0, "/usr/local/bin/x\u{1b}[2J\ny", &["x"]);
    with(&mut p, idle(7200));
    p.helper = Ok(helper(vec![hold(
        1,
        "menu bar: \u{1b}]0;t\u{7}",
        TRAY,
        None,
    )]));
    let text = human::render(&report(&p).unwrap(), true, None);
    assert!(
        !text.chars().any(|c| c.is_control() && c != '\n'),
        "{text:?}"
    );
    assert!(text.contains("x\\u{1b}[2J\\ny (pid 7200)"), "{text}");
    assert!(
        text.contains("  #1   menu bar: \\u{1b}]0;t\\u{7}   by pid 3311   active"),
        "{text}"
    );
}

// ── Lid-Closed Mode limits and holds ──

/// The `Limits` line of the human output.
fn limits_line(p: &SystemProbe<Fake>) -> String {
    let text = human::render(&report(p).unwrap(), false, Some(Path::new(HOME)));
    text.lines()
        .find(|l| l.starts_with("Limits "))
        .unwrap()
        .to_owned()
}

// The limits a new hold gets, and which are defaults: no file, an unusable one, every key set,
// some left out or bad, and `[lid_closed]` that is not a table.
#[test]
fn c2_6_2_effective_limits_and_defaults() {
    let mut p = base();
    p.settings = SettingsFile::missing();
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["config"]["exists"], false);
    assert_eq!(
        doc["config"]["lid_closed"],
        serde_json::json!({
            "battery_floor": 15,
            "sleep_when_hot": true,
            "resume": true,
            "defaulted": ["battery_floor", "sleep_when_hot", "resume"],
        })
    );
    assert_eq!(
        limits_line(&p),
        "Limits           battery floor 15%, sleep when hot, auto-resume; all defaults (no \
         settings file)"
    );
    let text = human::render(&report(&p).unwrap(), false, Some(Path::new(HOME)));
    assert!(
        text.contains("config.toml (not created yet: every setting at its default)\n"),
        "{text}"
    );

    p.settings = SettingsFile::parse("[lid_closed\n");
    assert!(limits_line(&p).ends_with("; all defaults (the settings file is unusable)"));

    p.settings = SettingsFile::parse(
        "[lid_closed]\nbattery_floor = \"off\"\nsleep_when_hot = false\nresume = true\n",
    );
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(doc["config"]["exists"], true);
    assert_eq!(doc["config"]["warnings"], serde_json::json!([]));
    assert_eq!(
        doc["config"]["lid_closed"],
        serde_json::json!({
            "battery_floor": 0,
            "sleep_when_hot": false,
            "resume": true,
            "defaulted": [],
        })
    );
    assert_eq!(
        limits_line(&p),
        "Limits           no battery floor, no heat limit, auto-resume"
    );

    p.settings = SettingsFile::parse("[lid_closed]\nresume = true\n");
    assert_eq!(
        limits_line(&p),
        "Limits           battery floor 15%, sleep when hot, auto-resume; defaults: \
         battery_floor, sleep_when_hot"
    );
    p.settings = SettingsFile::parse("[lid_closed]\nbattery_floor = 0\nresume = true\n");
    assert!(
        limits_line(&p).ends_with("; defaults: battery_floor (bad value), sleep_when_hot"),
        "{}",
        limits_line(&p)
    );

    p.settings = SettingsFile::parse("lid_closed = 5\n");
    let doc: serde_json::Value = serde_json::from_str(&document(&p)).unwrap();
    assert_eq!(
        doc["config"]["lid_closed"]["defaulted"],
        serde_json::json!(["battery_floor", "sleep_when_hot", "resume"])
    );
    assert_eq!(doc["config"]["warnings"][0]["key"], "lid_closed");
    assert!(limits_line(&p).ends_with(
        "; defaults: battery_floor (bad value), sleep_when_hot (bad value), resume (bad value)"
    ));
}

// Each hold's row: who asked and for whom, its state, the time left (rounded up, `ending` once
// past) and its own limits.
#[test]
fn c2_6_2_hold_rows() {
    let mut p = base();
    let mut low = hold(7, "caff", CAFF, Some(CAFF));
    low.paused = Some(Limit::Battery);
    low.deadline = Some(T0 + 42);
    low.floor = 0;
    low.thermal = false;
    low.resume = true;
    let mut hot = hold(8, "caff: make", CAFF, Some(MAKE));
    hot.paused = Some(Limit::Thermal);
    hot.deadline = Some(T0);
    p.helper = Ok(helper(vec![low, hot]));
    let text = human::render(&report(&p).unwrap(), false, None);
    let rows: Vec<&str> = text
        .lines()
        .skip_while(|l| !l.starts_with("Lid-Closed Mode"))
        .take(3)
        .collect();
    assert_eq!(
        rows,
        [
            "Lid-Closed Mode  2 holds",
            "  #7   caff         by pid 4242                paused: low battery   42s left   no \
             floor, resumes",
            "  #8   caff: make   by pid 4242 for pid 4243   paused: too hot       ending     floor \
             15%, sleeps when hot",
        ]
    );

    p.helper = Ok(helper(vec![hold(1, "caff", CAFF, None)]));
    let text = human::render(&report(&p).unwrap(), false, None);
    assert!(
        text.contains(
            "Lid-Closed Mode  1 hold\n  #1   caff   by pid 4242   active      floor 15%, sleeps \
             when hot\n"
        ),
        "{text}"
    );
    p.helper = Err(ClientError::NotInstalled);
    let text = human::render(&report(&p).unwrap(), false, None);
    assert!(text.contains("Lid-Closed Mode  unknown (the helper did not answer)\n"));
}

// Styling adds escapes around the labels and the secondary columns only: without them the text
// is the plain render, so the columns still line up.
#[test]
fn c2_6_3_styled_render_only_adds_escapes() {
    let r = report(&full()).unwrap();
    for verbose in [false, true] {
        let plain = human::render(&r, verbose, Some(Path::new(HOME)));
        let styled = human::render_styled(&r, verbose, Some(Path::new(HOME)), human::Style::STYLED);
        assert_ne!(plain, styled);
        let stripped = styled
            .replace("\x1b[1m", "")
            .replace("\x1b[2m", "")
            .replace("\x1b[0m", "");
        assert_eq!(stripped, plain);
        assert!(styled.starts_with("\x1b[1mSleep\x1b[0m            prevented"));
        assert!(styled.contains("\n\x1b[1mKeeping awake\x1b[0m\n"));
        assert!(styled.contains("\x1b[2mby pid 3311 for pid 63750\x1b[0m"));
    }
}

// ── --watch ──

// The countdown tick is due when the soonest time left next reads differently: 1h 30m left at
// 10:00:00.250 reads `1h 30m` until 89 minutes are left, 59.75 s later. JSON shows the end time,
// so it has no tick; without a deadline nothing counts down.
#[test]
fn c2_6_4_watch_tick() {
    use crate::status::watch::{Mode, next_tick};
    let r = report(&full()).unwrap();
    let tick = Some(Duration::from_millis(59_750));
    assert_eq!(next_tick(&r, Mode::Terminal), tick);
    assert_eq!(next_tick(&r, Mode::Lines), tick);
    assert_eq!(next_tick(&r, Mode::Json), None);
    assert_eq!(next_tick(&report(&base()).unwrap(), Mode::Terminal), None);
    let mut p = base();
    let mut soon = hold(1, "caff", CAFF, None);
    soon.deadline = Some(T0 + 5);
    p.helper = Ok(helper(vec![soon]));
    assert_eq!(
        next_tick(&report(&p).unwrap(), Mode::Terminal),
        Some(Duration::from_millis(750))
    );
}

// `--watch --json` prints one compact document per line, and compares documents without the
// time they were made.
#[test]
fn c2_6_4_watch_json_lines_and_change_key() {
    use super::{change_key, ndjson};
    let r = report(&full()).unwrap();
    let line = ndjson(&r);
    assert!(!line.contains('\n'));
    let one: serde_json::Value = serde_json::from_str(&line).unwrap();
    let pretty: serde_json::Value = serde_json::from_str(&json(&r)).unwrap();
    assert_eq!(one, pretty);
    let mut later = full();
    later.generated_at += Duration::from_secs(5);
    let r2 = report(&later).unwrap();
    assert_ne!(ndjson(&r), ndjson(&r2));
    assert_eq!(change_key(&r), change_key(&r2));
    later.thermal = Some(ThermalLevel::Heavy);
    assert_ne!(change_key(&r), change_key(&report(&later).unwrap()));
}

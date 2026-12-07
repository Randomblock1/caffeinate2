//! The view: `insta` snapshots of every menu state (`v_*`; `v_m1`-`v_m13` are the numbered
//! mockups), the header, subtitle and limit-row tables (`r_h_*`), the countdown title (`v_t_*`)
//! and the Custom… parse.

use std::time::Duration;

use libcaff::Kind;

use super::*;
use caffeinate2_core::sessions::Record;
use caffeinate2_core::settings::{Floor, Syntax, ValueWarning};
use caffeinate2_ipc::client::{EndReason, HoldEvent};
use caffeinate2_ipc::proto::StatusHold;
use caffeinate2_sys::system::ThermalLevel;

const WATCH: &str = "[watch]\nenabled = true\n";

fn snap(name: &str, text: &str) {
    insta::with_settings!({ snapshot_path => "../../snapshots", prepend_module_to_snapshot => false }, {
        insta::assert_snapshot!(name, text);
    });
}

/// Sees `name` asserting for the first time at `at`, and answers its hold Active.
fn watch_program(m: &mut Model, name: &str, bundle_id: Option<&str>, pid: i32, at: Now) {
    let mut holders: Vec<(Attribution, Kind)> = m
        .programs
        .values()
        .filter(|p| p.seen_last_poll)
        .map(|p| {
            let id = p.key.as_str().strip_prefix("app:");
            (
                holder(&p.name, id, *p.pids.first().unwrap()),
                Kind::IdleSystemSleep,
            )
        })
        .collect();
    holders.push((holder(name, bundle_id, pid), Kind::IdleSystemSleep));
    let e = polled(m, holders);
    run(m, e, at);
}

fn mockup(m: &Model, now: Now, expand: &[&str]) -> String {
    render(&view(m, now), expand)
}

// ───────────── V: the mockups ─────────────

#[test]
fn v_1a_stop_ends_only_your_session() {
    let mut m = started(
        "[options]\nscreen_on = true\n[watch]\nenabled = true\n",
        Some(Verdict::Current),
    );
    run(&mut m, Event::LeftClick, t(0));
    watch_program(&mut m, "claude", None, 500, t(900));
    m.sys.sleep_disabled = true;
    run(&mut m, Event::LeftClick, t(2400));
    assert!(m.session.is_none() && m.holds.contains_key(&prog("claude")));
    snap(
        "v_1a_stop_ends_only_your_session",
        &mockup(&m, t(2400), &[]),
    );
}

#[test]
fn v_1b_time_limits_are_actions() {
    let mut m = started("recent = [\"45m\"]\n", Some(Verdict::Current));
    snap("v_1b_off", &mockup(&m, t(0), &["session.time"]));
    // 14:48, until 15:30.
    let until = Timestamp::from_unix_secs(local(15, 30));
    run(&mut m, Event::Command(Cmd::StartUntil(until)), t(43 * 60));
    snap("v_1b_on_timed", &mockup(&m, t(43 * 60), &["session.time"]));
}

#[test]
fn v_m1_off_fresh_install() {
    let m = started("", Some(Verdict::NotInstalled));
    snap("v_m1_off_fresh_install", &mockup(&m, t(0), &[]));
}

#[test]
fn v_m2_on_no_limit() {
    let mut m = started("[options]\nscreen_on = true\n", Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    snap("v_m2_on_no_limit", &mockup(&m, t(600), &[]));
}

#[test]
fn v_m3_on_timed_lid_closed_helper_ready() {
    let mut m = started("[options]\nlid_closed = true\n", Some(Verdict::Current));
    let until = Timestamp::from_unix_secs(local(15, 30));
    run(&mut m, Event::Command(Cmd::StartUntil(until)), t(43 * 60));
    m.sys.sleep_disabled = true;
    snap("v_m3_on_timed_lid_closed", &mockup(&m, t(43 * 60), &[]));
}

#[test]
fn v_m4_watching_one_program_no_session() {
    let mut m = started(WATCH, Some(Verdict::Current));
    watch_program(&mut m, "claude", None, 500, t(0));
    m.sys.sleep_disabled = true;
    snap("v_m4_watching_one_program", &mockup(&m, t(25 * 60), &[]));
}

#[test]
fn v_m5_watching_several_including_a_typed_caffeinate() {
    let mut m = started(WATCH, Some(Verdict::Current));
    watch_program(&mut m, "claude", None, 500, t(0));
    watch_program(&mut m, "Codex", Some("com.openai.codex"), 600, t(58 * 60));
    watch_program(&mut m, "make", None, 700, t(67 * 60));
    watch_program(&mut m, "caffeinate", None, 800, t(69 * 60));
    watch_program(
        &mut m,
        "IINA",
        Some("com.colliderli.iina"),
        900,
        t(69 * 60 + 2),
    );
    m.sys.sleep_disabled = true;
    snap("v_m5_watching_several", &mockup(&m, t(70 * 60 + 30), &[]));
}

#[test]
fn v_m6_a_program_being_ignored() {
    let text = "[watch]\nenabled = true\n\
                [[watch.ignore]]\nprogram = \"app:com.tinyspeck.slackmacgap\"\nname = \"Slack\"\nuntil = \"always\"\n";
    let mut m = started(text, Some(Verdict::Current));
    watch_program(&mut m, "claude", None, 500, t(0));
    let chrome = ProgramKey::app("com.google.Chrome");
    run(
        &mut m,
        Event::Command(Cmd::Ignore(chrome.clone(), IgnoreFor::For(secs(3600)))),
        t(0),
    );
    // A rule from the file: until 21:30 local.
    m.config.ignore.retain(|r| r.program != chrome);
    m.config.ignore.push(IgnoreRule {
        program: chrome,
        name: Some("Google Chrome".to_owned()),
        until: Until::At(local(21, 30)),
    });
    watch_program(
        &mut m,
        "Google Chrome",
        Some("com.google.Chrome"),
        300,
        t(60),
    );
    m.sys.sleep_disabled = true;
    let expand = ["program.app:com.google.Chrome", "ignored"];
    snap(
        "v_m6_a_program_being_ignored",
        &mockup(&m, t(70 * 60), &expand),
    );
}

#[test]
fn v_m7_releasing() {
    let mut m = started(WATCH, Some(Verdict::Current));
    watch_program(&mut m, "make", None, 700, t(0));
    watch_program(&mut m, "make", None, 700, t(120));
    m.sys.sleep_disabled = true;
    let e = polled(&m, vec![]);
    run(&mut m, e, t(122));
    snap("v_m7_releasing", &mockup(&m, t(122), &[]));
}

#[test]
fn v_m8_helper_missing() {
    let mut m = started(WATCH, Some(Verdict::NotInstalled));
    watch_program(&mut m, "claude", None, 500, t(0));
    snap("v_m8_helper_missing", &mockup(&m, t(60), &[]));
}

#[test]
fn v_m9_helper_stale() {
    let mut m = started(WATCH, Some(Verdict::Stale));
    watch_program(&mut m, "claude", None, 500, t(0));
    m.sys.sleep_disabled = true;
    snap("v_m9_helper_stale", &mockup(&m, t(60), &[]));
}

#[test]
fn v_m10_limit_row_battery_stop() {
    let mut m = started(
        "[watch]\nenabled = true\n[lid_closed]\nbattery_floor = 20\n",
        Some(Verdict::Current),
    );
    watch_program(&mut m, "claude", None, 500, t(0));
    let ended = Event::Hold(
        prog("claude"),
        HoldUpdate::Event(HoldEvent::Ended(EndReason::Battery)),
    );
    run(&mut m, ended, t(60));
    snap("v_m10_limit_row_battery_stop", &mockup(&m, t(60), &[]));
}

#[test]
fn v_m11_an_error() {
    let mut m = started("[options]\nscreen_on = true\n", Some(Verdict::Current));
    update(&mut m, Event::LeftClick, t(0));
    let e = LocalError {
        kind: Kind::IdleDisplaySleep,
        code: Some(libcaff::IoReturn::NOT_PRIVILEGED),
    };
    update(&mut m, Event::LocalDone(Err(e)), t(0));
    snap("v_m11_an_error", &mockup(&m, t(0), &[]));
}

#[test]
fn v_m12_settings_file_problems() {
    let mut m = started("", Some(Verdict::Current));
    let syntax = Syntax {
        line: Some(4),
        msg: "expected true or false".to_owned(),
    };
    update(&mut m, Event::ConfigChanged(Err(syntax)), t(0));
    snap("v_m12_settings_syntax_error", &mockup(&m, t(0), &["more"]));

    let mut m = started(
        "ignored_apps = [\"Slack\"]\n[lid_closed]\nbattery_floor = 0\n",
        Some(Verdict::Current),
    );
    let v = view(&m, t(0));
    assert!(v.icon.badge.is_some(), "the bad value badges");
    snap("v_m12_settings_values_and_unknown", &render(&v, &[]));
    update(
        &mut m,
        Event::ConfigChanged(cfg("ignored_apps = [\"Slack\"]\n")),
        t(2),
    );
    assert!(
        view(&m, t(2)).icon.badge.is_none(),
        "unknown settings alone do not badge"
    );
}

fn status_hold(
    id: u64,
    client_pid: i32,
    uid: u32,
    name: &str,
    deadline: Option<u64>,
) -> StatusHold {
    StatusHold {
        id,
        paused: None,
        since: BASE,
        uid,
        client_pid,
        pid: None,
        deadline,
        floor: 15,
        thermal: true,
        resume: false,
        name: name.to_owned(),
        program: None,
    }
}

fn session_record(id: u32, pid: i32, ends: Option<i64>, command: Option<&str>) -> Record {
    Record {
        id,
        pid,
        started_us: 1,
        since: i64::try_from(BASE).unwrap(),
        ends,
        wait: None,
        keeps: Vec::new(),
        command: command.map(str::to_owned),
    }
}

// `caff`'s keep-awakes: a session merges with its own Lid-Closed Mode hold; the tray's holds and
// other users' are left out; a hold without a session is shown by its command name.
#[test]
fn v_others_merge_sessions_and_holds() {
    let base = i64::try_from(BASE).unwrap();
    let holds = [
        status_hold(1, 100, 501, "menu bar: your session", None),
        status_hold(2, 4242, 501, "caff: make", Some(BASE + 600)),
        status_hold(3, 777, 501, "caff: cargo", Some(BASE + 1500)),
        status_hold(4, 888, 502, "caff: other user", None),
        status_hold(5, 999, 501, "caff", None),
    ];
    let records = vec![
        session_record(1, 4242, None, Some("make test")),
        session_record(2, 5151, Some(base + 3600), None),
    ];
    let got = others(&holds, records, 100, 501);
    let summary: Vec<String> = got
        .iter()
        .map(|o| {
            format!(
                "{} {} {:?} {} {:?}",
                o.name,
                o.pid,
                o.ends.map(|e| e - base),
                o.lid_closed,
                o.session.as_ref().map(|r| r.id),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            "make test 4242 Some(600) true Some(1)",
            "caff session 2 5151 Some(3600) false Some(2)",
            "cargo 777 Some(1500) true None",
            "caff 999 None true None",
        ]
    );

    let mut m = started("", Some(Verdict::Current));
    update(&mut m, Event::Others(got), t(0));
    let v = view(&m, t(0));
    let at = v
        .menu
        .iter()
        .position(|i| matches!(i, Item::Header(h) if h == "Also Keeping Awake"))
        .expect("the header");
    let mut out = String::new();
    super::render_items(&v.menu[at..at + 5], "", &["other.session.1"], &mut out);
    snap("v_other_rows", &out);
    update(&mut m, Event::Others(Vec::new()), t(0));
    assert!(
        !mockup(&m, t(0), &[]).contains("Also Keeping Awake"),
        "no header without rows"
    );
}

// Also Keeping Awake is capped like the program rows: eight, then `N More ▸` holding the rest.
#[test]
fn v_other_rows_are_capped() {
    let others = |n: i32| -> Vec<Other> {
        (0..n)
            .map(|i| Other {
                name: format!("job{i:02}"),
                pid: 2000 + i,
                ends: None,
                lid_closed: true,
                session: None,
            })
            .collect()
    };
    let rows = |m: &Model| -> Vec<Item> {
        let menu = view(m, t(0)).menu;
        let at = menu
            .iter()
            .position(|i| matches!(i, Item::Header(h) if h == "Also Keeping Awake"))
            .expect("the header");
        menu[at + 1..]
            .iter()
            .take_while(|i| matches!(i, Item::Row { id, .. } if id.0.starts_with("other.")))
            .cloned()
            .collect()
    };
    let mut m = started("", Some(Verdict::Current));
    update(&mut m, Event::Others(others(9)), t(0));
    assert_eq!(rows(&m).len(), 9, "nine rows fit");
    update(&mut m, Event::Others(others(12)), t(0));
    let got = rows(&m);
    assert_eq!(got.len(), 8 + 1);
    let Some(Item::Row {
        id, title, submenu, ..
    }) = got.last()
    else {
        panic!("a row");
    };
    assert_eq!((id.0.as_str(), title.as_str()), ("other.more", "4 More"));
    let names: Vec<&str> = submenu
        .iter()
        .flatten()
        .filter_map(|i| match i {
            Item::Row { title, .. } => Some(title.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["job08", "job09", "job10", "job11"]);
}

// Program rows are capped at eight, the rest under `N More ▸` (never a lone `1 More`); with App
// Watcher off the open menu lists the apps keeping the Mac awake, as information.
#[test]
fn v_program_rows_are_capped_and_listed_with_the_watcher_off() {
    let titles = |m: &Model| -> Vec<String> {
        view(m, t(0))
            .menu
            .iter()
            .filter_map(|i| match i {
                Item::Row { id, title, .. }
                    if id.0.starts_with("program") || id.0.starts_with("preventing") =>
                {
                    Some(title.clone())
                }
                _ => None,
            })
            .collect()
    };
    let holders = |n: usize| -> Vec<(Attribution, Kind)> {
        (0..n)
            .map(|i| {
                let pid = 1000 + i32::try_from(i).unwrap();
                (
                    holder(&format!("tool{i:02}"), None, pid),
                    Kind::IdleSystemSleep,
                )
            })
            .collect()
    };
    let mut m = started(WATCH, Some(Verdict::Current));
    let e = polled(&m, holders(9));
    run(&mut m, e, t(0));
    assert_eq!(titles(&m).len(), 1 + 9, "nine rows fit");
    let e = polled(&m, holders(12));
    run(&mut m, e, t(1));
    let got = titles(&m);
    assert_eq!(got.len(), 1 + 8 + 1, "{got:?}");
    assert_eq!(got.last().map(String::as_str), Some("4 More"));

    let mut off = started("", Some(Verdict::Current));
    update(&mut off, Event::MenuOpened, t(0));
    let e = polled(
        &off,
        vec![
            (
                holder("Music", Some("com.apple.Music"), 600),
                Kind::IdleSystemSleep,
            ),
            (holder("claude", None, 500), Kind::IdleSystemSleep),
        ],
    );
    update(&mut off, e, t(1));
    let v = view(&off, t(1));
    let at = v
        .menu
        .iter()
        .position(|i| matches!(i, Item::Header(h) if h == "App Watcher"))
        .expect("the header");
    let mut out = String::new();
    super::render_items(&v.menu[at..at + 4], "", &[], &mut out);
    snap("v_preventing_rows", &out);
}

// The About window's diagnostics: plain lines, one per fact, the same text Copy Diagnostics copies.
#[test]
fn v_diagnostics() {
    let quiet = started("", None);
    let mut busy = started(
        "[options]\nlid_closed = true\nscreen_on = true\n[watch]\nenabled = true\n[lid_closed]\nbattery_floor = 20\n",
        Some(Verdict::Current),
    );
    run(
        &mut busy,
        Event::Command(Cmd::StartFor(Some(Duration::from_secs(3600)))),
        t(0),
    );
    update(&mut busy, active(HoldKey::Session), t(0));
    watch_program(&mut busy, "claude", None, 500, t(0));
    update(
        &mut busy,
        Event::Hold(
            prog("claude"),
            HoldUpdate::Event(HoldEvent::Paused(Limit::Thermal)),
        ),
        t(1),
    );
    update(&mut busy, Event::HelperHolds(Some(2)), t(1));
    busy.sys.sleep_disabled = true;
    busy.sys.owned = true;
    busy.sys.on_ac = false;
    busy.sys.battery = Some(64);
    busy.sys.thermal = Some(ThermalLevel::Heavy);
    busy.sys.lid_closed = true;
    busy.sys.clamshell_causes_sleep = true;
    let text = |m: &Model| {
        diagnostics(m, t(60), "Version 26.2 (Build 25C56)")
            .replace(caffeinate2_ipc::proto::BUILD_ID, "<build>")
    };
    snap(
        "v_diagnostics",
        &format!("{}\n\n{}", text(&quiet), text(&busy)),
    );
    assert!(text(&quiet).starts_with(&about_title()));
}

// Live info rows: each appears only while it bears on what is kept awake.
#[test]
fn v_info_rows() {
    let rows = |m: &Model| -> Vec<String> {
        view(m, t(0))
            .menu
            .iter()
            .filter_map(|i| match i {
                Item::Row {
                    id,
                    title,
                    subtitle,
                    enabled,
                    ..
                } if id.0.starts_with("info.") => {
                    assert!(!enabled, "{} is information", id.0);
                    Some(match subtitle {
                        Some(sub) => format!("{title} » {sub}"),
                        None => title.clone(),
                    })
                }
                _ => None,
            })
            .collect()
    };
    let lid_session = |text: &str| {
        let mut m = started(text, Some(Verdict::Current));
        run(&mut m, Event::LeftClick, t(0));
        update(&mut m, active(HoldKey::Session), t(0));
        m
    };
    let lid = "[options]\nlid_closed = true\nscreen_on = true\n";

    // Lid-Closed Mode on battery: the charge against the floor; on power, nothing.
    let mut m = lid_session(lid);
    m.sys.battery = Some(24);
    m.sys.on_ac = false;
    assert_eq!(rows(&m), ["Battery 24% · stops at 15%"]);
    m.config.lid_closed.battery_floor = Floor::Off;
    assert_eq!(rows(&m), ["Battery 24% · no battery floor"]);
    m.sys.on_ac = true;
    assert_eq!(rows(&m), [] as [&str; 0]);
    // Without a Lid-Closed Mode hold the floor does not apply.
    let mut plain = started("", Some(Verdict::Current));
    run(&mut plain, Event::LeftClick, t(0));
    plain.sys.battery = Some(24);
    plain.sys.on_ac = false;
    assert_eq!(rows(&plain), [] as [&str; 0]);

    // Heat: from the heavy level while something is kept awake; the stop is promised only with
    // Sleep When Hot on and a Lid-Closed Mode hold to stop.
    let mut m = lid_session(lid);
    m.sys.thermal = Some(ThermalLevel::Moderate);
    assert_eq!(rows(&m), [] as [&str; 0]);
    m.sys.thermal = Some(ThermalLevel::Heavy);
    assert_eq!(
        rows(&m),
        ["Your Mac Is Running Hot » Lid-Closed Mode stops if it gets hotter"]
    );
    m.config.lid_closed.sleep_when_hot = false;
    assert_eq!(rows(&m), ["Your Mac Is Running Hot"]);
    plain.sys.thermal = Some(ThermalLevel::Trapping);
    plain.sys.battery = None;
    assert_eq!(rows(&plain), ["Your Mac Is Running Hot"]);
    let idle = started("", Some(Verdict::Current));
    let mut hot_idle = idle.clone();
    hot_idle.sys.thermal = Some(ThermalLevel::Sleeping);
    assert_eq!(rows(&hot_idle), [] as [&str; 0]);

    // The screen kinds dropped behind a closed lid that would sleep the Mac.
    let mut m = lid_session(lid);
    m.sys.lid_closed = true;
    assert_eq!(
        rows(&m),
        [] as [&str; 0],
        "an external display keeps the screen"
    );
    m.sys.clamshell_causes_sleep = true;
    assert_eq!(rows(&m), ["Screen hold paused while lid is closed"]);
    m.config.options.screen_on = false;
    assert_eq!(rows(&m), [] as [&str; 0]);
}

#[test]
fn v_m13_sleep_turned_off_outside() {
    let mut m = started("", Some(Verdict::Current));
    m.sys.sleep_disabled = true;
    snap("v_m13_sleep_turned_off_outside", &mockup(&m, t(0), &[]));
    m.sys.owned = true;
    let v = view(&m, t(0));
    assert_eq!(
        header_of(&v),
        "caff is keeping your Mac awake, even with the lid closed"
    );
    assert!(warnings(&v).is_empty() && v.icon.badge.is_none());
}

#[test]
fn v_more_options() {
    let m = started(
        "[options]\ndisks = true\nclick_stops_programs = true\n",
        Some(Verdict::Current),
    );
    let v = view(&m, t(0));
    let Some(Item::Row {
        submenu: Some(items),
        ..
    }) = find(&v.menu, "more")
    else {
        panic!("More Options has a submenu")
    };
    let mut out = String::new();
    super::render_items(items, "", &[], &mut out);
    snap("v_more_options", &out);
}

fn submenu_of(m: &Model, id: &str) -> String {
    let v = view(m, t(0));
    let Some(Item::Row {
        submenu: Some(items),
        ..
    }) = find(&v.menu, id)
    else {
        panic!("{id} has a submenu")
    };
    let mut out = String::new();
    super::render_items(items, "", &[], &mut out);
    out
}

// Lid-Closed Safety ▸: the defaults; a floor that is not a preset gets its own checked row in
// order; and every row disabled while the file cannot be written.
#[test]
fn v_safety_rows() {
    let defaults = started("", Some(Verdict::Current));
    let custom = started(
        "[lid_closed]\nbattery_floor = 25\nsleep_when_hot = false\nresume = true\n",
        Some(Verdict::Current),
    );
    let off = started(
        "[lid_closed]\nbattery_floor = \"off\"\n",
        Some(Verdict::Current),
    );
    let mut blocked = started("", Some(Verdict::Current));
    update(&mut blocked, Event::ConfigChanged(cfg("x = [")), t(0));
    let out = [defaults, custom, off, blocked]
        .iter()
        .map(|m| submenu_of(m, "safety"))
        .collect::<Vec<_>>()
        .join("\n");
    snap("v_safety_rows", &out);
}

#[test]
fn v_floor_popover() {
    for (text, want) in [
        ("25", Some(25)),
        (" 25% ", Some(25)),
        ("25 %", Some(25)),
        ("1", Some(1)),
        ("100", Some(100)),
        ("0", None),
        ("101", None),
        ("-5", None),
        ("25.5", None),
        ("%", None),
        ("", None),
        ("abc", None),
    ] {
        assert_eq!(parse_floor(text), want, "{text:?}");
        let (preview, cmd) = floor_preview(text);
        assert_eq!(preview.error, want.is_none(), "{text:?}");
        assert_eq!(cmd, want.map(|p| Cmd::SetBatteryFloor(Floor::Percent(p))));
    }
    assert_eq!(
        floor_preview("20").0.text,
        "Lid-Closed Mode stops at 20% on battery"
    );
    assert_eq!(floor_preview("x").0.text, "Enter a percent from 1 to 100");
    assert_eq!(
        (ask_label(Ask::Floor), floor_placeholder(), floor_button()),
        ("Stop on battery at", "1 to 100%", "Set")
    );
}

// Start at Login, Left-Click Opens Menu and Click Also Stops Programs sit together; the last is
// moot, and disabled, while a left click opens the menu.
#[test]
fn v_click_rows() {
    let mut m = started(
        "[options]\nclick_stops_programs = true\n",
        Some(Verdict::Current),
    );
    let rows = |m: &Model| {
        let v = view(m, t(0));
        let mut out = String::new();
        let at = v
            .menu
            .iter()
            .position(|i| matches!(i, Item::Row { id, .. } if id.0 == "login-item"))
            .expect("the login item");
        super::render_items(&v.menu[at..at + 3], "", &[], &mut out);
        out
    };
    let before = rows(&m);
    update(
        &mut m,
        Event::Command(Cmd::SetOption(Opt::LeftClickOpensMenu, true)),
        t(0),
    );
    snap("v_click_rows", &format!("{before}\n{}", rows(&m)));
}

// The tooltip says what a left click does, by the reducer's own rule: for every mix of your
// session, a held program and the two click options, "Click to keep awake" exactly when the click
// starts a session, and a stop exactly when it ends something.
#[test]
fn v_the_tooltip_says_what_the_click_does() {
    for bits in 0..8_u8 {
        let (session, program, stops) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
        let text = format!("[options]\nclick_stops_programs = {stops}\n[watch]\nenabled = true\n");
        let mut m = started(&text, Some(Verdict::Current));
        if program {
            watch_program(&mut m, "make", None, 70, t(0));
        }
        if session {
            update(&mut m, Event::Command(Cmd::StartFor(None)), t(0));
        }
        let tooltip = view(&m, t(1)).tooltip;
        let before = (m.session.is_some(), m.this_time.len());
        update(&mut m, Event::LeftClick, t(1));
        let started = !before.0 && m.session.is_some();
        let stopped = (before.0 && m.session.is_none()) || m.this_time.len() > before.1;
        let case = format!("session {session}, program {program}, stops {stops}: {tooltip}");
        assert_eq!(tooltip.ends_with("Click to keep awake"), started, "{case}");
        assert_eq!(
            tooltip.contains("Click to stop") || tooltip.contains("ignore"),
            stopped,
            "{case}"
        );
        assert_eq!(
            tooltip.contains("ignore programs"),
            stops && program,
            "{case}"
        );
    }
    let m = started("[options]\nleft_click_opens_menu = true\n", None);
    assert_eq!(view(&m, t(0)).tooltip, "caffeinate2: Mac sleeps normally");
}

#[test]
fn v_program_submenus() {
    let mut m = started(WATCH, Some(Verdict::Current));
    watch_program(&mut m, "claude", None, 500, t(0));
    watch_program(&mut m, "Spotify", Some("com.spotify.client"), 600, t(0));
    let spotify = ProgramKey::app("com.spotify.client");
    m.config.ignore.push(IgnoreRule {
        program: spotify,
        name: Some("Spotify".to_owned()),
        until: Until::At(local(21, 30)),
    });
    run(&mut m, Event::Tick, t(25 * 60));
    let expand = ["program.cmd:claude", "program.app:com.spotify.client"];
    snap("v_program_submenus", &mockup(&m, t(25 * 60), &expand));
    // While writes are blocked, the timed and Always rows say why; This Time still works.
    update(
        &mut m,
        Event::ConfigChanged(Err(Syntax {
            line: None,
            msg: "bad".to_owned(),
        })),
        t(0),
    );
    snap(
        "v_program_submenus_writes_blocked",
        &mockup(&m, t(25 * 60), &expand),
    );
}

// ───────────── R-H: header, subtitle and row tables ─────────────

#[test]
fn r_h_header_table_first_match_wins() {
    let mut m = started(
        "[options]\nplugged_in_only = true\n",
        Some(Verdict::Current),
    );
    let header = |m: &Model| header_of(&view(m, t(0))).to_owned();
    let hold = |state| Hold {
        state,
        spec: HoldSpec {
            deadline: None,
            limits: LidClosedLimits::default(),
        },
    };
    assert_eq!(header(&m), "Mac sleeps normally");
    m.session = Some(Session {
        started_wall: t(0).wall,
        deadline: None,
    });
    assert_eq!(header(&m), "Keeping your Mac awake");
    m.sys.on_ac = false;
    assert_eq!(header(&m), "On battery: your Mac sleeps normally");
    m.sys.owned = true;
    assert_eq!(
        header(&m),
        "On battery: your Mac sleeps normally",
        "an ownership record without SleepDisabled is not caff keeping it awake"
    );
    m.sys.owned = false;
    m.sys.sleep_disabled = true;
    assert_eq!(header(&m), "Sleep is turned off outside caffeinate2");
    m.sys.owned = true;
    assert_eq!(
        header(&m),
        "caff is keeping your Mac awake, even with the lid closed"
    );
    m.holds.insert(prog("a"), hold(HoldState::Active));
    assert_eq!(
        header(&m),
        "Keeping your Mac awake, even with the lid closed"
    );
    m.session = None;
    assert_eq!(header(&m), "Programs can run with the lid closed");
    m.holds
        .insert(prog("b"), hold(HoldState::Paused(Limit::Battery)));
    assert_eq!(
        header(&m),
        "Programs can run with the lid closed",
        "one is still Active"
    );
    m.holds.remove(&prog("a"));
    assert_eq!(header(&m), "Lid-Closed Mode paused");
}

#[test]
fn r_h_program_subtitles_first_match_wins() {
    let base = || {
        let mut m = started(WATCH, Some(Verdict::Current));
        watch_program(&mut m, "claude", None, 500, t(0));
        m
    };
    let sub = |m: &Model, at: u64| subtitle_of(&view(m, t(at)), "program.cmd:claude").unwrap();
    let mut lines = Vec::new();
    let mut m = base();
    lines.push(("hold Active", sub(&m, 70 * 60)));
    m.holds.get_mut(&prog("claude")).unwrap().state = HoldState::Connecting;
    lines.push(("hold Connecting", sub(&m, 0)));
    m.holds.get_mut(&prog("claude")).unwrap().state = HoldState::Reconnecting;
    lines.push(("hold Reconnecting", sub(&m, 0)));
    for l in [Limit::Battery, Limit::Thermal] {
        m.holds.get_mut(&prog("claude")).unwrap().state = HoldState::Paused(l);
        lines.push(("hold Paused", sub(&m, 0)));
    }
    for r in [
        StopReason::Battery,
        StopReason::Thermal,
        StopReason::Override,
        StopReason::Error("set-failed".to_owned()),
    ] {
        m.stopped = Some(r);
        lines.push(("stopped", sub(&m, 0)));
    }
    m.programs
        .get_mut(&cmd_key("claude"))
        .unwrap()
        .seen_last_poll = false;
    lines.push(("not seen last poll", sub(&m, 0)));
    for v in [
        Verdict::NotInstalled,
        Verdict::Incompatible,
        Verdict::NotRunning,
        Verdict::NotAdmin,
    ] {
        let mut m = base();
        m.holds.clear();
        m.verdict = Some(v);
        lines.push(("verdict not usable", sub(&m, 0)));
    }
    let mut m = base();
    m.holds.clear();
    lines.push(("wanted, not open", sub(&m, 0)));
    let mut m = base();
    m.this_time.insert(cmd_key("claude"));
    lines.push(("ignored this time", sub(&m, 0)));
    run(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::For(secs(3600)))),
        t(0),
    );
    lines.push(("ignored until", sub(&m, 0)));
    run(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::Always)),
        t(0),
    );
    lines.push(("ignored always", sub(&m, 0)));
    let text: Vec<String> = lines
        .iter()
        .map(|(state, s)| format!("{state:22} » {s}"))
        .collect();
    snap("r_h_program_subtitles", &text.join("\n"));

    let expected = [
        "In Lid-Closed Mode · 1 h 10 min",
        "Starting Lid-Closed Mode…",
        "Reconnecting to the helper…",
        "Paused · low battery",
        "Paused · too hot",
        "Stopped · low battery",
        "Stopped · too hot",
        "Stopped · sleep was turned back on",
        "Stopped · helper error",
        "Finished · Lid-Closed Mode ends in a few seconds",
        "Needs the helper for Lid-Closed Mode",
        "Needs the helper for Lid-Closed Mode",
        "Waiting for the helper",
        "Needs an administrator account",
        "Waiting for Lid-Closed Mode",
        "Ignored this time",
        "Ignored until 15:05",
        "Always ignored",
    ];
    let got: Vec<&str> = lines.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(got, expected);
}

#[test]
fn r_h_program_order_by_group_then_episode() {
    let mut m = started(WATCH, Some(Verdict::Current));
    watch_program(&mut m, "ignored", None, 1, t(0));
    watch_program(&mut m, "paused", None, 2, t(1));
    watch_program(&mut m, "late", None, 3, t(2));
    watch_program(&mut m, "early", None, 4, t(3));
    watch_program(&mut m, "newest", None, 5, t(4));
    m.programs.get_mut(&cmd_key("early")).unwrap().episode_start = Duration::ZERO;
    m.this_time.insert(cmd_key("ignored"));
    m.holds.get_mut(&prog("paused")).unwrap().state = HoldState::Paused(Limit::Battery);
    m.programs.get_mut(&cmd_key("late")).unwrap().seen_last_poll = false;
    let v = view(&m, t(5));
    let order: Vec<&str> = v
        .menu
        .iter()
        .filter_map(|i| match i {
            Item::Row { id, .. } => id.0.strip_prefix("program.cmd:"),
            _ => None,
        })
        .collect();
    // `late` releases: after every watched program, even one seen later.
    assert_eq!(order, ["early", "newest", "late", "paused", "ignored"]);
}

/// The `always` rule wins over a timed one for the same program (a hand-edited file), and an
/// Always row offers Run Again only.
#[test]
fn r_h_always_ignore_rows() {
    let text = "[watch]\nenabled = true\n\
                [[watch.ignore]]\nprogram = \"cmd:claude\"\nuntil = \"2099-01-01T00:00:00Z\"\n\
                [[watch.ignore]]\nprogram = \"cmd:claude\"\nuntil = \"always\"\n";
    let mut m = started(text, Some(Verdict::Current));
    watch_program(&mut m, "claude", None, 500, t(0));
    let v = view(&m, t(1));
    assert_eq!(
        subtitle_of(&v, "program.cmd:claude").as_deref(),
        Some("Always ignored")
    );
    assert!(find(&v.menu, "program.cmd:claude.again").is_some());
    assert!(find(&v.menu, "program.cmd:claude.always-ignore").is_none());
    // A timed rule's row offers Always Ignore too.
    m.config.ignore.retain(|r| r.until != Until::Always);
    let v = view(&m, t(1));
    assert!(find(&v.menu, "program.cmd:claude.again").is_some());
    assert!(find(&v.menu, "program.cmd:claude.always-ignore").is_some());
}

/// Change Time offers Until Stopped only when the session has a limit.
#[test]
fn v_1b_until_stopped_only_in_a_timed_session() {
    let mut m = started("", Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    assert!(find(&view(&m, t(1)).menu, "time.until-stopped").is_none());
    run(
        &mut m,
        Event::Command(Cmd::ChangeTime(Some(secs(600)))),
        t(1),
    );
    assert!(find(&view(&m, t(2)).menu, "time.until-stopped").is_some());
}

#[test]
fn r_h_session_option_and_quit_subtitles() {
    let mut m = started("", Some(Verdict::NotRunning));
    let v = view(&m, t(0));
    assert_eq!(
        subtitle_of(&v, "session").as_deref(),
        Some("Until you stop it")
    );
    assert_eq!(
        subtitle_of(&v, "option.lid_closed").as_deref(),
        Some("Needs the helper")
    );
    assert_eq!(subtitle_of(&v, "quit"), None);
    run(&mut m, Event::LeftClick, t(0));
    let v = view(&m, t(30));
    assert_eq!(
        subtitle_of(&v, "session").as_deref(),
        Some("On since 14:05")
    );
    assert_eq!(
        subtitle_of(&v, "quit").as_deref(),
        Some("Your Mac can sleep again")
    );
    run(
        &mut m,
        Event::Command(Cmd::ChangeTime(Some(secs(3 * 3600)))),
        t(60),
    );
    let v = view(&m, t(60));
    assert_eq!(
        subtitle_of(&v, "session").as_deref(),
        Some("3 h left, until 17:06")
    );
    let v = view(&m, t(60 + 3600 + 1));
    assert_eq!(
        subtitle_of(&v, "session").as_deref(),
        Some("2 h left, until 17:06"),
        "rounds up"
    );
    let v = view(&m, t(60 + 3600 + 61));
    assert_eq!(
        subtitle_of(&v, "session").as_deref(),
        Some("1 h 59 min left, until 17:06")
    );
    // Before the first probe the verdict is unknown: no "Needs the helper".
    let m = started("", None);
    assert_eq!(subtitle_of(&view(&m, t(0)), "option.lid_closed"), None);
}

#[test]
fn r_h_m10_limit_rows() {
    let base = || {
        let mut m = started(
            "[watch]\nenabled = true\n[lid_closed]\nbattery_floor = 25\n",
            Some(Verdict::Current),
        );
        watch_program(&mut m, "claude", None, 500, t(0));
        m
    };
    let row = |m: &Model| {
        let v = view(m, t(0));
        let item = v
            .menu
            .iter()
            .find(|i| matches!(i, Item::Row { id, .. } if id.0.starts_with("problem.")))
            .cloned();
        let Some(Item::Row {
            title,
            subtitle,
            enabled,
            cmd,
            ..
        }) = item
        else {
            panic!("no limit row")
        };
        (title, subtitle.unwrap(), enabled, cmd)
    };
    let resume = Some(Cmd::ResumeLidClosed);
    let cases = [
        (
            StopReason::Battery,
            "Lid-Closed Mode stops at 25% on battery",
        ),
        (
            StopReason::Thermal,
            "Lid-Closed Mode stopped so your Mac could sleep to cool down",
        ),
        (
            StopReason::Override,
            "Sleep was turned back on outside caffeinate2",
        ),
        (
            StopReason::Error("set-failed".to_owned()),
            "The helper failed: set-failed",
        ),
    ];
    for (reason, sub) in cases {
        let mut m = base();
        m.stopped = Some(reason);
        assert_eq!(
            row(&m),
            (
                "Resume Lid-Closed Mode".to_owned(),
                sub.to_owned(),
                true,
                resume.clone()
            )
        );
    }
    let paused = [
        (
            Limit::Battery,
            "Paused: Low Battery",
            "Resumes when plugged in or back at 30%",
        ),
        (
            Limit::Thermal,
            "Paused: Mac Is Too Hot",
            "Resumes once cool with the lid open",
        ),
    ];
    for (limit, title, sub) in paused {
        let mut m = base();
        m.holds.get_mut(&prog("claude")).unwrap().state = HoldState::Paused(limit);
        assert_eq!(row(&m), (title.to_owned(), sub.to_owned(), false, None));
        assert!(view(&m, t(0)).icon.badge.is_some());
    }
    // With the floor turned off since the stop, no percentage shows.
    let mut m = started(
        "[watch]\nenabled = true\n[lid_closed]\nbattery_floor = \"off\"\n",
        Some(Verdict::Current),
    );
    m.stopped = Some(StopReason::Battery);
    assert_eq!(row(&m).1, "Lid-Closed Mode stopped at low battery");
    assert!(!render(&view(&m, t(0)), &["program.cmd:claude"]).contains('%'));
    // Only while lid-closed mode is requested.
    let mut m = started("", Some(Verdict::Current));
    m.stopped = Some(StopReason::Battery);
    assert_eq!(warnings(&view(&m, t(0))), Vec::<String>::new());
}

// The problem rows act: a helper switched off opens Login Items with Check Again beside it, sleep
// off outside copies the command that undoes it, and More Options can remove an installed helper.
#[test]
fn v_problem_rows_act() {
    let m = started(WATCH, Some(Verdict::NotRunning));
    let v = view(&m, t(0));
    let cmd_of = |v: &View, id: &str| match find(&v.menu, id) {
        Some(Item::Row { cmd, enabled, .. }) => {
            assert!(enabled, "{id}");
            cmd.clone()
        }
        _ => panic!("no row {id}"),
    };
    assert_eq!(cmd_of(&v, "problem.helper"), Some(Cmd::OpenLoginItems));
    assert_eq!(cmd_of(&v, "problem.helper.again"), Some(Cmd::RetryHelper));
    assert_eq!(
        find(
            &view(&started(WATCH, Some(Verdict::Current)), t(0)).menu,
            "problem.helper.again"
        ),
        None
    );

    let mut m = started("", Some(Verdict::Current));
    m.sys.sleep_disabled = true;
    assert_eq!(
        cmd_of(&view(&m, t(0)), "problem.outside"),
        Some(Cmd::CopyUndoSleepOff)
    );

    for (verdict, shown) in [
        (Verdict::Current, true),
        (Verdict::Stale, true),
        (Verdict::Incompatible, true),
        (Verdict::NotRunning, true),
        (Verdict::NotInstalled, false),
        (Verdict::NotAdmin, false),
        (Verdict::Unknown, false),
    ] {
        let m = started("", Some(verdict));
        let v = view(&m, t(0));
        assert_eq!(
            find(&v.menu, "uninstall-helper").is_some(),
            shown,
            "{verdict:?}"
        );
    }
    let mut m = started("", Some(Verdict::Current));
    update(&mut m, Event::Command(Cmd::UninstallHelper), t(0));
    let v = view(&m, t(0));
    let Some(Item::Row { title, enabled, .. }) = find(&v.menu, "uninstall-helper") else {
        panic!("the row stays while it runs")
    };
    assert_eq!((title.as_str(), *enabled), ("Uninstalling Helper…", false));
}

#[test]
fn r_h_helper_rows_section_3_8() {
    let cases = [
        (
            Verdict::NotInstalled,
            Some((
                "Install Helper…",
                "Needed for Lid-Closed Mode. Asks for your password.",
                true,
            )),
        ),
        (
            Verdict::Incompatible,
            Some((
                "Update Helper…",
                "The installed helper is too old for this app. Asks for your password.",
                true,
            )),
        ),
        (
            Verdict::Stale,
            Some((
                "Update Helper…",
                "The installed helper is from another build. Asks for your password.",
                true,
            )),
        ),
        (
            Verdict::NotRunning,
            Some((
                "Helper Isn't Running",
                "Turn it on in Login Items & Extensions",
                true,
            )),
        ),
        (
            Verdict::NotAdmin,
            Some(("Lid-Closed Mode Needs an Administrator Account", "", false)),
        ),
        (Verdict::Current, None),
        (Verdict::Unknown, None),
    ];
    for (verdict, expected) in cases {
        let m = started(WATCH, Some(verdict));
        let v = view(&m, t(0));
        let got = match find(&v.menu, "problem.helper") {
            Some(Item::Row {
                title,
                subtitle,
                enabled,
                ..
            }) => Some((title.as_str(), subtitle.as_deref().unwrap_or(""), *enabled)),
            _ => None,
        };
        assert_eq!(got, expected, "{verdict:?}");
        assert_eq!(v.icon.badge.is_some(), expected.is_some(), "{verdict:?}");
        // Not shown while nothing asks for lid-closed mode.
        assert!(
            find(
                &view(&started("", Some(verdict)), t(0)).menu,
                "problem.helper"
            )
            .is_none()
        );
    }
    let mut m = started(WATCH, Some(Verdict::NotInstalled));
    update(&mut m, Event::Command(Cmd::InstallHelper), t(0));
    let v = view(&m, t(0));
    let Some(Item::Row {
        title,
        enabled,
        cmd,
        ..
    }) = find(&v.menu, "problem.helper")
    else {
        panic!()
    };
    assert_eq!(
        (title.as_str(), *enabled, cmd),
        ("Installing Helper…", false, &None)
    );
}

#[test]
fn r_h_error_rows_m11() {
    let mut m = started("", None);
    let local = |kind| LocalError {
        kind,
        code: Some(libcaff::IoReturn::BAD_ARGUMENT),
    };
    let mut titles = Vec::new();
    for kind in [
        Kind::IdleDisplaySleep,
        Kind::IdleSystemSleep,
        Kind::SystemSleep,
        Kind::UserActive,
        Kind::DiskIdle,
    ] {
        update(&mut m, Event::LocalDone(Err(local(kind))), t(0));
        titles.push(warnings(&view(&m, t(0)))[0].clone());
        let sub = subtitle_of(
            &view(&m, t(0)),
            &format!("error.local.{}", kind.iokit_type()),
        );
        assert_eq!(
            sub.as_deref(),
            Some("kIOReturnBadArgument (0xe00002c2) · Click to dismiss")
        );
    }
    assert_eq!(
        titles,
        [
            "Couldn't Keep the Screen On",
            "Couldn't Keep the Mac Awake",
            "Couldn't Keep the Mac Awake",
            "Couldn't Keep the Screen Unlocked",
            "Couldn't Keep Disks Spinning",
        ]
    );
    update(
        &mut m,
        Event::SaveDone(Err(SaveError::Io(std::io::Error::other("Disk full")))),
        t(0),
    );
    assert_eq!(
        subtitle_of(&view(&m, t(0)), "error.config-write").as_deref(),
        Some("Disk full. The change lasts until you quit.")
    );
    update(
        &mut m,
        Event::LoginItemDone {
            present: false,
            error: Some("Operation not permitted".to_owned()),
        },
        t(0),
    );
    assert_eq!(
        subtitle_of(&view(&m, t(0)), "error.login-item").as_deref(),
        Some("Operation not permitted")
    );
    let v = view(&m, t(0));
    let Some(Item::Row { cmd, .. }) = find(&v.menu, "error.login-item") else {
        panic!()
    };
    assert_eq!(cmd, &Some(Cmd::DismissError(ErrorKind::LoginItem)));
}

#[test]
fn r_h_writes_blocked_disables_checkboxes_but_not_start_or_this_time() {
    let mut m = started(WATCH, Some(Verdict::Current));
    watch_program(&mut m, "claude", None, 500, t(0));
    update(&mut m, Event::ConfigChanged(cfg("[x")), t(0));
    let v = view(&m, t(0));
    let enabled = |id: &str| match find(&v.menu, id) {
        Some(Item::Row {
            enabled, subtitle, ..
        }) => (*enabled, subtitle.clone()),
        _ => panic!("{id}"),
    };
    let fix = Some("Fix the settings file to change this".to_owned());
    for id in [
        "option.screen_on",
        "option.lid_closed",
        "option.screen_unlocked",
        "option.plugged_in_only",
        "option.disks",
        "programs.watch",
        "program.cmd:claude.for-3600s",
        "program.cmd:claude.for-28800s",
        "program.cmd:claude.always",
    ] {
        assert_eq!(enabled(id), (false, fix.clone()), "{id}");
    }
    for id in [
        "session",
        "time.900s",
        "time.custom",
        "program.cmd:claude.this-time",
        "open-settings",
    ] {
        assert!(enabled(id).0, "{id}");
    }
}

#[test]
fn r_h_debug_builds_hide_start_at_login() {
    let mut m = started("", None);
    m.show_login_item = false;
    assert!(find(&view(&m, t(0)).menu, "login-item").is_none());
}

// ───────────── V-T: countdown title ─────────────

#[test]
fn v_t_countdown_title() {
    let cases: [(u64, &str); 10] = [
        (1, "1m"),
        (60, "1m"),
        (61, "2m"),
        (1799, "30m"),
        (1800, "30m"),
        (3600, "1h"),
        (3601, "1h 1m"),
        (5340, "1h 29m"),
        (5400, "1h 30m"),
        (8 * 3600, "8h"),
    ];
    for (left, title) in cases {
        let mut m = started("", None);
        update(
            &mut m,
            Event::Command(Cmd::StartFor(Some(secs(left)))),
            t(0),
        );
        assert_eq!(view(&m, t(0)).title, title, "{left} s left");
    }
    for (left, title) in [(24 * 3600, "24h"), (25 * 3600 + 60, "25h 1m")] {
        let mut m = started("", None);
        update(
            &mut m,
            Event::Command(Cmd::StartFor(Some(secs(left)))),
            t(0),
        );
        assert_eq!(
            view(&m, t(0)).title,
            title,
            "hours do not roll over into days"
        );
    }
    let mut m = started("", None);
    assert_eq!(view(&m, t(0)).title, "", "no session");
    update(&mut m, Event::LeftClick, t(0));
    assert_eq!(view(&m, t(0)).title, "", "until stopped");

    // Stepping by 2 s across a 3-minute session, the title changes only at whole minutes left.
    let mut m = started("", None);
    update(&mut m, Event::Command(Cmd::StartFor(Some(secs(180)))), t(0));
    let mut last = view(&m, t(0)).title;
    assert_eq!(last, "3m");
    for at in (2..180).step_by(2) {
        let title = view(&m, t(at)).title;
        if title != last {
            assert_eq!((180 - at) % 60, 0, "changed at {at} s");
            last = title;
        }
    }
    assert_eq!(last, "1m");
}

#[test]
fn v_t_countdown_jumps_at_did_wake() {
    let mut m = started("", None);
    update(
        &mut m,
        Event::Command(Cmd::StartFor(Some(secs(3600)))),
        t(0),
    );
    let mut woke = t(60);
    woke.cont = secs(60 + 1800);
    update(&mut m, Event::DidWake, woke);
    assert_eq!(view(&m, woke).title, "29m");
}

#[test]
fn v_tooltip_is_the_header_and_attention() {
    let mut m = started(WATCH, Some(Verdict::NotInstalled));
    assert_eq!(
        view(&m, t(0)).tooltip,
        "caffeinate2: Mac sleeps normally. Needs attention. Click to keep awake"
    );
    update(&mut m, Event::Command(Cmd::SetWatch(false)), t(0));
    assert_eq!(
        view(&m, t(0)).tooltip,
        "caffeinate2: Mac sleeps normally. Click to keep awake"
    );
}

// Filled while the Mac is kept awake, by your session, by a Lid-Closed Mode hold or by sleep
// being off, all alike; an outline otherwise, also for a session that holds nothing on battery.
#[test]
fn v_icon_is_filled_while_the_mac_is_kept_awake() {
    let mut m = started("", None);
    let awake = |m: &Model| view(m, t(0)).icon.awake;
    assert!(!awake(&m));
    m.sys.sleep_disabled = true;
    assert!(awake(&m), "sleep off, whoever turned it off");
    m.sys.sleep_disabled = false;
    update(&mut m, Event::LeftClick, t(0));
    assert!(awake(&m), "your session");
    let mut m = started("[options]\nplugged_in_only = true\n", None);
    m.sys.on_ac = false;
    update(&mut m, Event::LeftClick, t(0));
    assert!(!awake(&m), "a session that holds nothing on battery");
    let mut m = started(WATCH, Some(Verdict::Current));
    let e = polled(&m, vec![(holder("make", None, 70), Kind::IdleSystemSleep)]);
    run(&mut m, e, t(0));
    assert!(awake(&m), "a program in Lid-Closed Mode");
    update(
        &mut m,
        Event::Hold(
            prog("make"),
            HoldUpdate::Event(HoldEvent::Paused(Limit::Battery)),
        ),
        t(1),
    );
    assert!(!awake(&m), "a paused hold keeps nothing awake");
}

// The dot's colour is the most serious problem's: red for a failure or sleep left off, amber
// for something to set up.
#[test]
fn v_badge_is_the_most_serious_problem() {
    let m = started(WATCH, Some(Verdict::NotInstalled));
    assert_eq!(view(&m, t(0)).icon.badge, Some(Badge::Attention));
    let mut m = started(WATCH, Some(Verdict::NotInstalled));
    m.sys.sleep_disabled = true;
    assert_eq!(view(&m, t(0)).icon.badge, Some(Badge::Alert));
    assert_eq!(button(&m, t(0)).icon, view(&m, t(0)).icon);
}

// ───────────── Custom… parsing ─────────────

#[test]
fn v_custom_parsing() {
    let zone = zone();
    let now = i64::try_from(BASE).unwrap(); // 14:05 local
    for (text, hour, minute) in [
        ("17:30", 17, 30),
        ("until 17:30", 17, 30),
        ("UNTIL 0:00", 0, 0),
        ("5:30pm", 17, 30),
        ("until 9am", 9, 0),
    ] {
        let p = parse_custom(text);
        assert_eq!(
            p,
            CustomParse::Clock(duration::Clock { hour, minute }),
            "{text}"
        );
        let target = p.target(now, &zone);
        let expected = local(u64::from(hour), u64::from(minute));
        let expected = if expected > now {
            expected
        } else {
            expected + 86_400
        };
        assert_eq!(target, Some(expected), "{text}");
        let preview = custom_preview(p, target, now, &zone, false);
        let day = if expected >= local(24, 0) {
            " tomorrow"
        } else {
            ""
        };
        assert_eq!(preview.text, format!("Until {hour:02}:{minute:02}{day}"));
        assert!(!preview.error);
        assert_eq!(
            custom_command(p, text, target, false),
            Some(Cmd::StartUntil(Timestamp::from_unix_secs(expected)))
        );
        assert_eq!(
            custom_command(p, text, target, true),
            Some(Cmd::ChangeUntil(Timestamp::from_unix_secs(expected)))
        );
    }
    for (text, secs, canonical) in [
        ("45m", 2700, "45m"),
        ("90m", 5400, "1h30m"),
        ("1h30m", 5400, "1h30m"),
        ("1h 30m", 5400, "1h30m"),
        ("1 hour 30 minutes", 5400, "1h30m"),
    ] {
        let p = parse_custom(text);
        assert_eq!(p, CustomParse::Duration(secs), "{text}");
        assert_eq!(duration::When::Duration(secs).to_string(), canonical);
        let preview = custom_preview(p, p.target(now, &zone), now, &zone, true);
        assert_eq!(
            preview,
            Preview {
                text: format!("Until {}", if secs == 2700 { "2:50 PM" } else { "3:35 PM" }),
                error: false
            },
            "{text}"
        );
        assert_eq!(
            custom_command(p, text, None, false),
            Some(Cmd::CustomEntered(text.to_owned()))
        );
    }
    assert_eq!(
        custom_preview(
            parse_custom("45m"),
            parse_custom("45m").target(now, &zone),
            now,
            &zone,
            false
        )
        .text,
        "Until 14:50"
    );
}

#[test]
fn v_custom_parsing_rejects_what_it_cannot_read() {
    let zone = zone();
    let now = i64::try_from(BASE).unwrap();
    assert_eq!(parse_custom("45"), CustomParse::NeedsUnit);
    let p = custom_preview(CustomParse::NeedsUnit, None, now, &zone, false);
    assert_eq!(
        p,
        Preview {
            text: "Add a unit, like 45m".to_owned(),
            error: true
        }
    );
    // The WHEN parser's own errors, said as they are.
    for (text, want) in [
        ("0s", "At least 1 second"),
        ("0m 0.4s", "At least 1 second"),
        ("366d", "At most 365 days"),
        ("1h 1h", "Give hours only once"),
        ("5 min 2 minutes", "Give minutes only once"),
    ] {
        let p = parse_custom(text);
        assert!(matches!(p, CustomParse::Unusable(_)), "{text}: {p:?}");
        for clock12 in [false, true] {
            assert_eq!(
                custom_preview(p, p.target(now, &zone), now, &zone, clock12),
                Preview {
                    text: want.to_owned(),
                    error: true
                },
                "{text}"
            );
        }
        assert_eq!(custom_command(p, text, None, false), None);
    }
    for text in ["until 5", "25:00", "until", "", "1h banana"] {
        let p = parse_custom(text);
        assert_eq!(p, CustomParse::Invalid, "{text}");
        assert_eq!(
            custom_preview(p, p.target(now, &zone), now, &zone, false),
            Preview {
                text: "Try 45m, 1h 30m or 17:30".to_owned(),
                error: true
            },
            "{text}"
        );
        assert_eq!(
            custom_preview(p, p.target(now, &zone), now, &zone, true).text,
            "Try 45m, 1h 30m or 5:30pm",
            "{text}"
        );
        assert_eq!(custom_command(p, text, None, false), None);
    }
}

#[test]
fn v_custom_preview_shows_where_a_dst_gap_time_lands() {
    // New York springs forward at 2026-03-08 02:00; 02:30 local does not exist.
    let zone = jiff::tz::TimeZone::get("America/New_York").expect("tzdb");
    let now = 1_772_949_600; // 01:00 EST
    let p = parse_custom("2:30");
    let target = p.target(now, &zone).unwrap();
    let preview = custom_preview(p, Some(target), now, &zone, false);
    assert_eq!(preview.text, "Until 03:30");
}

#[test]
fn v_custom_strings() {
    assert_eq!(CUSTOM_LABEL, "Keep awake for");
    assert_eq!(custom_placeholder(false), "45m, 1h 30m, 17:30");
    assert_eq!(custom_placeholder(true), "45m, 1h 30m, 5:30pm");
    assert_eq!(
        (custom_button(false), custom_button(true)),
        ("Start", "Change")
    );
}

#[test]
fn v_value_warnings_row() {
    let mut m = started("", None);
    let w = |key: &str| ValueWarning {
        key: key.to_owned(),
        line: Some(3),
        error: "expected true or false".to_owned(),
    };
    m.config_problem = Some(ConfigProblem::Values {
        warnings: vec![w("options.screen_on")],
        unknown_keys: vec![],
    });
    let v = view(&m, t(0));
    assert_eq!(
        warnings(&v),
        vec!["Settings File Has a Bad Value".to_owned()]
    );
    assert_eq!(
        subtitle_of(&v, "problem.values").as_deref(),
        Some("options.screen_on: expected true or false. Using the default.")
    );
}

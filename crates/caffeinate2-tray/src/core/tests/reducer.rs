//! Table tests for every row of the reducer's transition tables (`r_t_*`: your session, holds,
//! helper presence, programs, errors), the desired-hold rule, the `HoldOptions` a hold opens with,
//! ignores, modes, and the reducer side of settings reload and writes (`r_m_*`). Expectations are
//! written out.

use std::time::Duration;

use libcaff::Kind;

use super::*;
use caffeinate2_core::sessions::Record;
use caffeinate2_core::settings::{ConfigEdit, Floor, Opt, Until};
use caffeinate2_ipc::client::{ClientError, EndReason, HoldEvent, InstallError};

const LID: &str = "[options]\nlid_closed = true\n";
const WATCH: &str = "[watch]\nenabled = true\n";
const LID_WATCH: &str = "[options]\nlid_closed = true\n[watch]\nenabled = true\n";

fn session_on(m: &mut Model, now: Now) {
    run(m, Event::LeftClick, now);
    assert!(m.session.is_some());
}

/// `claude` asserting idle sleep and seen by a poll, its hold answered Active.
fn claude_watched(m: &mut Model, now: Now) {
    let e = polled(
        m,
        vec![(holder("claude", None, 500), Kind::IdleSystemSleep)],
    );
    run(m, e, now);
    assert_eq!(m.holds[&prog("claude")].state, HoldState::Active);
}

fn hold_event(key: HoldKey, e: HoldEvent) -> Event {
    Event::Hold(key, HoldUpdate::Event(e))
}

fn open_failed(key: HoldKey, e: ClientError) -> Event {
    Event::Hold(key, HoldUpdate::OpenFailed(e))
}

fn login_failed(present: bool, msg: &str) -> Event {
    Event::LoginItemDone {
        present,
        error: Some(msg.to_owned()),
    }
}

fn refused(code: u32, name: &str) -> ClientError {
    ClientError::Refused {
        code,
        name: name.to_owned(),
    }
}

// ───────────── Your session ─────────────

#[test]
fn r_t_session_1_off_left_click_starts_until_stopped() {
    let mut m = started("", Some(Verdict::Current));
    let fx = update(&mut m, Event::LeftClick, t(5));
    assert_eq!(
        m.session,
        Some(Session {
            started_wall: t(5).wall,
            deadline: None
        })
    );
    // The local assertions follow by reconcile: idle system sleep only.
    assert!(has(&fx, |e| matches!(e, Effect::SetLocal { want, .. }
        if *want == KindSet::from([Kind::IdleSystemSleep]))));
}

#[test]
fn r_t_session_2_off_start_for_and_start_until() {
    let mut m = started("", Some(Verdict::Current));
    update(
        &mut m,
        Event::Command(Cmd::StartFor(Some(secs(1800)))),
        t(10),
    );
    assert_eq!(
        m.session.unwrap().deadline,
        Some(Deadline {
            cont: secs(1810),
            wall: Timestamp(secs(BASE + 1810))
        })
    );

    // StartUntil: L = max(1 s, ceil(t − now.wall)), then an ordinary timed session.
    let mut m = started("", Some(Verdict::Current));
    let mut now = t(10);
    now.wall = Timestamp(Duration::new(BASE + 10, 400_000_000));
    let until = Timestamp(secs(BASE + 100));
    update(&mut m, Event::Command(Cmd::StartUntil(until)), now);
    let d = m.session.unwrap().deadline.unwrap();
    assert_eq!(d.cont, secs(10 + 90)); // ceil(89.6 s) = 90 s
    assert_eq!(d.wall, Timestamp(Duration::new(BASE + 100, 400_000_000)));

    // A target already past still gives at least 1 s.
    let mut m = started("", Some(Verdict::Current));
    let past = Timestamp(secs(BASE));
    update(&mut m, Event::Command(Cmd::StartUntil(past)), t(10));
    assert_eq!(m.session.unwrap().deadline.unwrap().cont, secs(11));
}

#[test]
fn r_t_session_3_on_left_click_or_stop_turns_off() {
    for e in [Event::LeftClick, Event::Command(Cmd::Stop)] {
        let mut m = started("", Some(Verdict::Current));
        session_on(&mut m, t(0));
        let fx = update(&mut m, e, t(60));
        assert_eq!(m.session, None);
        assert!(has(
            &fx,
            |e| matches!(e, Effect::SetLocal { want, .. } if want.is_empty())
        ));
    }
}

#[test]
fn r_t_session_4_on_change_time_restarts_from_now_and_reopens_the_hold() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::Command(Cmd::StartFor(Some(secs(900)))), t(0));
    assert_eq!(m.holds[&HoldKey::Session].state, HoldState::Active);
    let started_wall = m.session.unwrap().started_wall;

    let fx = update(
        &mut m,
        Event::Command(Cmd::ChangeTime(Some(secs(3600)))),
        t(300),
    );
    let s = m.session.unwrap();
    assert_eq!(s.started_wall, started_wall);
    assert_eq!(s.deadline.unwrap().cont, secs(3900));
    // Reconcile changes the session hold in place to the new spec: no reopen, no close.
    assert_eq!(changes(&fx), vec![HoldKey::Session]);
    assert_eq!(opens(&fx), []);
    assert_eq!(closes(&fx), []);
    assert!(has(&fx, |e| matches!(e, Effect::HoldChange { opts, .. }
        if opts.deadline == Some(secs(3600)))));

    let until = Timestamp(secs(BASE + 1000));
    update(&mut m, Event::Command(Cmd::ChangeUntil(until)), t(400));
    assert_eq!(m.session.unwrap().deadline.unwrap().cont, secs(1000));

    // Until Stopped drops the deadline.
    update(&mut m, Event::Command(Cmd::ChangeTime(None)), t(500));
    assert_eq!(m.session.unwrap().deadline, None);
}

#[test]
fn r_t_session_5_deadline_on_tick_or_did_wake_ends_the_session() {
    for (e, at) in [(Event::Tick, 600), (Event::DidWake, 4000)] {
        let mut m = started("", Some(Verdict::Current));
        run(&mut m, Event::Command(Cmd::StartFor(Some(secs(600)))), t(0));
        update(&mut m, Event::Tick, t(598));
        assert!(m.session.is_some(), "before the deadline");
        let fx = update(&mut m, e, t(at));
        assert_eq!(m.session, None);
        assert!(fx.contains(&Effect::Log(
            Level::Info,
            "session ended at deadline".to_owned()
        )));
    }
}

#[test]
fn r_t_session_6_custom_entered_starts_or_changes_and_keeps_recent() {
    let mut m = started("", Some(Verdict::Current));
    let fx = update(
        &mut m,
        Event::Command(Cmd::CustomEntered("45 minutes".to_owned())),
        t(0),
    );
    assert_eq!(m.session.unwrap().deadline.unwrap().cont, secs(2700));
    // Canonical text, newest first.
    assert_eq!(m.config.recent, vec!["45m".to_owned()]);
    assert!(fx.contains(&Effect::SaveConfig(ConfigEdit::SetRecent(vec![
        "45m".to_owned()
    ]))));

    // On: it changes the time; duplicates move to the front; at most 2.
    update(
        &mut m,
        Event::Command(Cmd::CustomEntered("1h30m".to_owned())),
        t(10),
    );
    assert_eq!(m.session.unwrap().deadline.unwrap().cont, secs(10 + 5400));
    update(
        &mut m,
        Event::Command(Cmd::CustomEntered("2h".to_owned())),
        t(20),
    );
    assert_eq!(m.config.recent, vec!["2h".to_owned(), "1h30m".to_owned()]);
    update(
        &mut m,
        Event::Command(Cmd::CustomEntered("90m".to_owned())),
        t(30),
    );
    assert_eq!(m.config.recent, vec!["1h30m".to_owned(), "2h".to_owned()]);

    // What it writes reads back with no warning.
    let text = settings::apply(
        None,
        &[ConfigEdit::SetRecent(m.config.recent.clone())],
        0,
        &zone(),
    )
    .unwrap();
    let read = settings::parse(&text).unwrap();
    assert_eq!(read.warnings, []);
    assert_eq!(read.config.recent, m.config.recent);

    // Text that is not a duration does nothing.
    let before = m.clone();
    let fx = update(
        &mut m,
        Event::Command(Cmd::CustomEntered("45".to_owned())),
        t(40),
    );
    assert_eq!(m.session, before.session);
    assert_eq!(m.config.recent, before.config.recent);
    assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))));
}

/// `recent` is deduplicated by length, not text, so a hand-written `90m` and a typed `1h30m` are
/// one row.
#[test]
fn r_t_session_6c_recent_is_deduplicated_by_length_not_text() {
    let mut m = started("recent = [\"90m\", \"2h\"]\n", Some(Verdict::Current));
    update(
        &mut m,
        Event::Command(Cmd::CustomEntered("1h30m".to_owned())),
        t(0),
    );
    assert_eq!(m.config.recent, vec!["1h30m".to_owned(), "2h".to_owned()]);
}

#[test]
fn r_t_session_6b_custom_entered_while_writes_blocked_saves_nothing() {
    let mut m = started("", Some(Verdict::Current));
    update(&mut m, Event::ConfigChanged(cfg("x = [")), t(0));
    assert!(m.writes_blocked);
    let fx = update(
        &mut m,
        Event::Command(Cmd::CustomEntered("45m".to_owned())),
        t(1),
    );
    assert!(m.session.is_some());
    assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))));
    assert!(
        m.config.recent.is_empty(),
        "recent stays as the file had it"
    );
}

#[test]
fn r_t_session_7_start_until_and_change_until_never_change_recent() {
    let mut m = started("recent = [\"45m\"]\n", Some(Verdict::Current));
    let fx = update(
        &mut m,
        Event::Command(Cmd::StartUntil(Timestamp(secs(BASE + 3600)))),
        t(0),
    );
    let fx2 = update(
        &mut m,
        Event::Command(Cmd::ChangeUntil(Timestamp(secs(BASE + 7200)))),
        t(1),
    );
    assert_eq!(m.config.recent, vec!["45m".to_owned()]);
    assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))));
    assert!(!has(&fx2, |e| matches!(e, Effect::SaveConfig(_))));
}

#[test]
fn r_t_session_8_start_never_installs_and_runs_locally_without_a_helper() {
    let mut m = started(LID, Some(Verdict::NotInstalled));
    let fx = update(&mut m, Event::LeftClick, t(0));
    assert!(!fx.contains(&Effect::RunInstall));
    assert!(m.holds.is_empty());
    assert!(has(
        &fx,
        |e| matches!(e, Effect::SetLocal { want, .. } if !want.is_empty())
    ));
    assert_eq!(
        warnings(&view(&m, t(0))),
        vec!["Install Helper…".to_owned()]
    );
}

// ───────────── local_want and modes ─────────────

#[test]
fn r_t_local_want_follows_section_5_modes() {
    use Kind::{DiskIdle, IdleDisplaySleep, IdleSystemSleep, SystemSleep, UserActive};
    let cases: [(&str, &[Kind]); 6] = [
        ("", &[IdleSystemSleep]),
        ("screen_on = true", &[IdleSystemSleep, IdleDisplaySleep]),
        ("screen_unlocked = true", &[IdleSystemSleep, UserActive]),
        ("disks = true", &[IdleSystemSleep, DiskIdle]),
        ("plugged_in_only = true", &[SystemSleep]),
        (
            "plugged_in_only = true\nscreen_on = true\nscreen_unlocked = true\ndisks = true",
            &[SystemSleep, IdleDisplaySleep, UserActive, DiskIdle],
        ),
    ];
    for (options, kinds) in cases {
        let mut m = started(&format!("[options]\n{options}\n"), None);
        assert!(local_want(&m).is_empty(), "nothing without a session");
        m.session = Some(Session {
            started_wall: t(0).wall,
            deadline: None,
        });
        assert_eq!(local_want(&m), kinds.iter().copied().collect(), "{options}");
    }
}

// Bug 6: Only When Plugged In gates every session kind on AC, not just system sleep, so on
// battery the screen, unlock and disk assertions go too; plugging back in brings them back.
#[test]
fn r_t_local_want_holds_nothing_on_battery_when_plugged_in_only() {
    use Kind::{DiskIdle, IdleDisplaySleep, SystemSleep, UserActive};
    let text = "[options]\nplugged_in_only = true\nscreen_on = true\nscreen_unlocked = true\n\
                disks = true\n";
    let mut m = started(text, None);
    m.session = Some(Session {
        started_wall: t(0).wall,
        deadline: None,
    });
    m.sys.on_ac = false;
    assert_eq!(local_want(&m), KindSet::new());
    m.sys.on_ac = true;
    let all: KindSet = [SystemSleep, IdleDisplaySleep, UserActive, DiskIdle]
        .into_iter()
        .collect();
    assert_eq!(local_want(&m), all);
    // Without the option, battery changes nothing.
    let mut m = started("[options]\nscreen_on = true\n", None);
    m.session = Some(Session {
        started_wall: t(0).wall,
        deadline: None,
    });
    m.sys.on_ac = false;
    assert!(local_want(&m).contains(&IdleDisplaySleep));
}

#[test]
fn r_t_local_want_drops_screen_kinds_behind_a_closed_lid() {
    use Kind::{DiskIdle, IdleDisplaySleep, IdleSystemSleep, UserActive};
    let all = "[options]\nscreen_on = true\nscreen_unlocked = true\ndisks = true\n";
    let mut m = started(all, None);
    m.session = Some(Session {
        started_wall: t(0).wall,
        deadline: None,
    });
    let full: KindSet = [IdleSystemSleep, IdleDisplaySleep, UserActive, DiskIdle]
        .into_iter()
        .collect();
    let short: KindSet = [IdleSystemSleep, DiskIdle].into_iter().collect();
    let set_local = |fx: &[Effect], kinds: &KindSet| {
        has(
            fx,
            |e| matches!(e, Effect::SetLocal { want, .. } if want == kinds),
        )
    };
    let mut sys = m.sys;
    let fx = update(&mut m, Event::Polled { sys, holders: None }, t(0));
    assert!(set_local(&fx, &full));
    update(&mut m, Event::LocalDone(Ok(full.clone())), t(0));
    // An external display on power keeps the Mac awake with the lid closed: nothing changes.
    sys.lid_closed = true;
    let fx = update(&mut m, Event::Polled { sys, holders: None }, t(1));
    assert!(!has(&fx, |e| matches!(e, Effect::SetLocal { .. })));
    // Without one, the screen kinds go ...
    sys.clamshell_causes_sleep = true;
    let fx = update(&mut m, Event::Polled { sys, holders: None }, t(2));
    assert!(set_local(&fx, &short));
    update(&mut m, Event::LocalDone(Ok(short)), t(2));
    // ... and come back when the lid opens.
    sys.lid_closed = false;
    let fx = update(&mut m, Event::Polled { sys, holders: None }, t(3));
    assert!(set_local(&fx, &full));
}

#[test]
fn r_t_local_details_name_the_deadline() {
    let mut m = started("", None);
    let fx = update(&mut m, Event::LeftClick, t(0));
    assert!(fx.contains(&Effect::SetLocal {
        want: KindSet::from([Kind::IdleSystemSleep]),
        details: "Kept awake from the menu bar".to_owned()
    }));
    update(
        &mut m,
        Event::LocalDone(Ok(KindSet::from([Kind::IdleSystemSleep]))),
        t(0),
    );
    // 14:05 + 25 min.
    let fx = update(
        &mut m,
        Event::Command(Cmd::ChangeTime(Some(secs(1500)))),
        t(0),
    );
    assert!(fx.contains(&Effect::SetLocal {
        want: KindSet::from([Kind::IdleSystemSleep]),
        details: "Kept awake from the menu bar until 14:30".to_owned()
    }));
}

// ───────────── want and may_open ─────────────

#[test]
fn r_t_want_session_needs_lid_closed_and_ac_when_plugged_in_only() {
    let mut m = started(LID, Some(Verdict::Current));
    assert!(want(&m, t(0)).is_empty());
    session_on(&mut m, t(0));
    assert!(m.holds.contains_key(&HoldKey::Session));

    let mut m = started(
        "[options]\nlid_closed = true\nplugged_in_only = true\n",
        Some(Verdict::Current),
    );
    m.sys.on_ac = false;
    session_on(&mut m, t(0));
    assert!(m.holds.is_empty(), "on battery with Only When Plugged In");
    let mut sys = m.sys;
    sys.on_ac = true;
    run(&mut m, Event::Polled { sys, holders: None }, t(2));
    assert!(m.holds.contains_key(&HoldKey::Session));
}

#[test]
fn r_t_want_every_sleep_preventing_kind_qualifies_and_others_do_not() {
    for kind in [
        Kind::IdleSystemSleep,
        Kind::IdleDisplaySleep,
        Kind::SystemSleep,
    ] {
        let mut m = started(WATCH, Some(Verdict::Current));
        let e = polled(&m, vec![(holder("x", None, 9), kind)]);
        update(&mut m, e, t(0));
        assert!(m.holds.contains_key(&prog("x")), "{kind:?}");
    }
    for kind in [Kind::UserActive, Kind::DiskIdle] {
        let mut m = started(WATCH, Some(Verdict::Current));
        let e = polled(&m, vec![(holder("x", None, 9), kind)]);
        update(&mut m, e, t(0));
        assert!(m.programs.is_empty(), "{kind:?} is not listed (§3.1)");
        assert!(m.holds.is_empty());
    }
}

#[test]
fn r_t_want_start_guard_and_dark_wake() {
    // Lid closed on battery power: a program's hold may not start ...
    let mut m = started(WATCH, Some(Verdict::Current));
    m.sys.lid_closed = true;
    m.sys.clamshell_causes_sleep = true;
    let e = polled(&m, vec![(holder("claude", None, 5), Kind::IdleSystemSleep)]);
    update(&mut m, e, t(0));
    assert!(m.holds.is_empty());
    // ... unless the helper keeps sleep off for a client ...
    let mut sys = m.sys;
    sys.sleep_disabled = true;
    sys.owned = true;
    let fx = update(&mut m, Event::Polled { sys, holders: None }, t(2));
    assert_eq!(opens(&fx), vec![prog("claude")]);
    // ... and never during a dark wake.
    let mut m = started(WATCH, Some(Verdict::Current));
    update(&mut m, Event::WillSleep, t(0));
    let e = polled(&m, vec![(holder("claude", None, 5), Kind::IdleSystemSleep)]);
    update(&mut m, e, t(1));
    assert!(m.holds.is_empty());
    // The session's hold is a user action, exempt from the guard.
    let mut m = started(LID, Some(Verdict::Current));
    update(&mut m, Event::WillSleep, t(0));
    m.sys.lid_closed = true;
    m.sys.clamshell_causes_sleep = true;
    let fx = update(&mut m, Event::LeftClick, t(1));
    assert_eq!(opens(&fx), vec![HoldKey::Session]);
}

#[test]
fn r_i9_companion_active_program_hold_survives_lid_close() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    let mut sys = m.sys;
    sys.lid_closed = true;
    sys.clamshell_causes_sleep = true;
    sys.sleep_disabled = true;
    let e = Event::Polled {
        sys,
        holders: Some(vec![(holder("claude", None, 500), Kind::IdleSystemSleep)]),
    };
    let fx = update(&mut m, e, t(2));
    assert_eq!(closes(&fx), []);
    assert_eq!(m.holds[&prog("claude")].state, HoldState::Active);
}

#[test]
fn r_t_hold_options_from_spec_and_entirely() {
    let text = "[options]\nlid_closed = true\n[watch]\nenabled = true\n\
                [lid_closed]\nbattery_floor = \"off\"\nsleep_when_hot = false\nresume = true\n";
    let mut m = started(text, Some(Verdict::Current));
    let e = polled(
        &m,
        vec![
            (holder("make", None, 700), Kind::IdleSystemSleep),
            (holder("make", None, 650), Kind::IdleSystemSleep),
        ],
    );
    let fx = update(&mut m, e, t(0));
    let fx2 = update(
        &mut m,
        Event::Command(Cmd::StartFor(Some(secs(600)))),
        t(100),
    );
    let mut all = fx;
    all.extend(fx2);
    let program = all.iter().find_map(|e| match e {
        Effect::HoldOpen { key, opts } if *key == prog("make") => Some(opts.clone()),
        _ => None,
    });
    let session = all.iter().find_map(|e| match e {
        Effect::HoldOpen {
            key: HoldKey::Session,
            opts,
        } => Some(opts.clone()),
        _ => None,
    });
    let expected = HoldOptions {
        deadline: None,
        battery_floor: 0,
        thermal: false,
        resume: true,
        on_behalf_of: Some(650),
        name: Some("menu bar: make".to_owned()),
        program: Some("cmd:make".to_owned()),
    };
    assert_eq!(program, Some(expected));
    let session = session.unwrap();
    assert_eq!(session.name.as_deref(), Some("menu bar"));
    assert_eq!((session.on_behalf_of, session.program), (None, None));
    assert_eq!(session.deadline, Some(secs(600)));

    // A floor N is `floor=N`; the defaults are HoldOptions' defaults.
    let mut m = started(
        "[options]\nlid_closed = true\n[lid_closed]\nbattery_floor = 40\n",
        Some(Verdict::Current),
    );
    let fx = update(&mut m, Event::LeftClick, t(0));
    assert!(has(&fx, |e| matches!(e, Effect::HoldOpen { opts, .. }
        if opts.battery_floor == 40 && opts.thermal && opts.resume)));

    // A deadline already reached by the open (it is judged on the tick) still asks for 1 s, the
    // helper's least.
    let spec = HoldSpec {
        deadline: Some(Deadline {
            cont: secs(10),
            wall: t(10).wall,
        }),
        limits: LidClosedLimits::default(),
    };
    let opts = hold_options(&m, &HoldKey::Session, &spec, t(12));
    assert_eq!(opts.deadline, Some(secs(1)));
}

// ───────────── Holds ─────────────

#[test]
fn r_t_hold_1_reconcile_opens_absent_or_changed_holds() {
    let mut m = started(LID, Some(Verdict::Current));
    let fx = update(&mut m, Event::LeftClick, t(0));
    assert_eq!(opens(&fx), vec![HoldKey::Session]);
    assert_eq!(m.holds[&HoldKey::Session].state, HoldState::Connecting);
    // Nothing changes: no second open.
    assert_eq!(opens(&update(&mut m, Event::Tick, t(2))), []);
}

#[test]
fn r_t_hold_2_active_from_connecting_reconnecting_or_paused_clears_the_retry() {
    for before in [
        None,
        Some(HoldEvent::Reconnecting),
        Some(HoldEvent::Paused(Limit::Battery)),
    ] {
        let mut m = started(LID, Some(Verdict::Current));
        update(&mut m, Event::LeftClick, t(0));
        if let Some(e) = before {
            update(&mut m, hold_event(HoldKey::Session, e), t(1));
        }
        m.hold_retry_at = Some(secs(50));
        update(&mut m, active(HoldKey::Session), t(2));
        assert_eq!(m.holds[&HoldKey::Session].state, HoldState::Active);
        assert_eq!(m.hold_retry_at, None);
    }
}

#[test]
fn r_t_hold_3_and_4_paused_and_reconnecting_are_mirrored() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Paused(Limit::Thermal)),
        t(1),
    );
    assert_eq!(
        m.holds[&HoldKey::Session].state,
        HoldState::Paused(Limit::Thermal)
    );
    assert!(opens(&fx).is_empty() && closes(&fx).is_empty());
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Reconnecting),
        t(2),
    );
    assert_eq!(m.holds[&HoldKey::Session].state, HoldState::Reconnecting);
    assert!(opens(&fx).is_empty() && closes(&fx).is_empty());
}

// A refusal is the same whether `hold()` returned it or the first event carried it.
fn refusals(key: &HoldKey, e: &ClientError) -> [Event; 2] {
    [
        open_failed(key.clone(), e.clone()),
        hold_event(key.clone(), HoldEvent::Refused(e.clone())),
    ]
}

#[test]
fn r_t_hold_5_refused_battery_or_thermal_latches() {
    for (code, name, reason) in [
        (3, "battery", StopReason::Battery),
        (4, "thermal", StopReason::Thermal),
    ] {
        for refusal in refusals(&HoldKey::Session, &refused(code, name)) {
            let mut m = started(LID, Some(Verdict::Current));
            update(&mut m, Event::LeftClick, t(0));
            let fx = update(&mut m, refusal, t(1));
            assert!(m.holds.is_empty());
            assert_eq!(m.stopped, Some(reason.clone()));
            assert!(has(&fx, |e| matches!(e, Effect::Log(Level::Warn, _))));
            assert_eq!(opens(&fx), []);
        }
    }
}

#[test]
fn r_t_hold_6_other_open_failures_retry_after_retry_and_probe() {
    for e in [
        ClientError::NotRunning,
        ClientError::Timeout,
        refused(8, "unavailable"),
        ClientError::Io("broken pipe".to_owned()),
    ]
    .iter()
    .flat_map(|e| refusals(&HoldKey::Session, e))
    {
        let mut m = started(LID, Some(Verdict::Current));
        update(&mut m, Event::LeftClick, t(0));
        let fx = update(&mut m, e, t(1));
        assert!(m.holds.is_empty());
        assert_eq!(m.stopped, None);
        assert_eq!(m.hold_retry_at, Some(secs(1) + RETRY));
        assert_eq!(m.probe_at, Some(secs(1) + RETRY));
        assert!(fx.contains(&Effect::ProbeHelper));
        assert_eq!(opens(&fx), []);
        assert_eq!(opens(&update(&mut m, Event::Tick, t(10))), []);
        assert_eq!(
            opens(&update(&mut m, Event::Tick, t(11))),
            vec![HoldKey::Session]
        );
    }
}

#[test]
fn r_t_hold_7_helper_gone_retries_and_probes() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::HelperGone)),
        t(5),
    );
    assert!(m.holds.is_empty());
    assert_eq!(m.hold_retry_at, Some(secs(5) + RETRY));
    assert_eq!(m.probe_at, Some(secs(5) + RETRY));
    assert!(fx.contains(&Effect::ProbeHelper));
    assert_eq!(m.stopped, None);
}

#[test]
fn r_t_hold_8_ended_deadline_removes_the_hold_and_the_session_ends() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::Command(Cmd::StartFor(Some(secs(60)))), t(0));
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::Deadline)),
        t(60),
    );
    assert!(m.holds.is_empty());
    assert_eq!(m.stopped, None);
    assert_eq!(m.session, None);
    assert_eq!(opens(&fx), []);
}

/// The time changed while a program's failed open blocks the reopen, so the old hold (helper
/// deadline 900 s) is still the session's. Its deadline is not the session's any more.
#[test]
fn r_t_hold_8b_an_old_hold_deadline_does_not_end_a_changed_session() {
    let mut m = started(LID_WATCH, Some(Verdict::Current));
    run(&mut m, Event::Command(Cmd::StartFor(Some(secs(900)))), t(0));
    let e = polled(&m, vec![(holder("make", None, 7), Kind::IdleSystemSleep)]);
    update(&mut m, e, t(894));
    update(
        &mut m,
        open_failed(prog("make"), ClientError::Timeout),
        t(895),
    );
    let fx = update(
        &mut m,
        Event::Command(Cmd::ChangeTime(Some(secs(7200)))),
        t(897),
    );
    assert_eq!(opens(&fx), [], "the retry wait runs to 905 s");
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::Deadline)),
        t(900),
    );
    let deadline = m.session.and_then(|s| s.deadline).map(|d| d.cont);
    assert_eq!(deadline, Some(secs(897 + 7200)), "the session goes on");
    assert_eq!(closes(&fx), vec![HoldKey::Session]);
    // The reopen waits for the retry, then carries the new deadline.
    assert_eq!(opens(&update(&mut m, Event::Tick, t(904))), []);
    let fx = update(&mut m, Event::Tick, t(906));
    let opts = fx.iter().find_map(|e| match e {
        Effect::HoldOpen {
            key: HoldKey::Session,
            opts,
        } => Some(opts.deadline),
        _ => None,
    });
    assert_eq!(opts, Some(Some(secs(897 + 7200 - 906))));
}

/// The old deadline's ending crosses the change that moved it. The session goes on, and the key
/// is closed and opened again with the new deadline.
#[test]
fn r_t_hold_8c_an_old_deadline_crossing_a_change_closes_and_reopens() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::Command(Cmd::StartFor(Some(secs(900)))), t(0));
    let fx = update(
        &mut m,
        Event::Command(Cmd::ChangeTime(Some(secs(7200)))),
        t(899),
    );
    assert_eq!(changes(&fx), vec![HoldKey::Session]);
    assert_eq!(opens(&fx), []);
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::Deadline)),
        t(900),
    );
    assert!(m.session.is_some());
    assert_eq!(closes(&fx), vec![HoldKey::Session]);
    assert_eq!(opens(&fx), vec![HoldKey::Session]);
    let close_at = fx
        .iter()
        .position(|e| matches!(e, Effect::HoldClose { .. }));
    let open_at = fx.iter().position(|e| matches!(e, Effect::HoldOpen { .. }));
    assert!(close_at < open_at, "the close must not drop the new open");
    update(&mut m, active(HoldKey::Session), t(900));
    assert_eq!(m.holds[&HoldKey::Session].state, HoldState::Active);
    assert_eq!(
        closes(&update(&mut m, Event::LeftClick, t(901))),
        vec![HoldKey::Session]
    );
}

/// Ended(Deadline) within one tick of the session's own deadline ends the session, so the hold is
/// not reopened for its last moment.
#[test]
fn r_t_hold_8d_a_due_deadline_ends_the_session_without_a_reopen() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::Command(Cmd::StartFor(Some(secs(60)))), t(0));
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::Deadline)),
        t(59),
    );
    assert_eq!(m.session, None);
    assert_eq!(opens(&fx), []);
}

/// Refusal 11 (this macOS cannot write the setting) latches with its own reason instead of
/// retrying every few seconds, and the menu says why.
#[test]
fn r_t_hold_9b_an_unsupported_refusal_latches() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    let refused = ClientError::Refused {
        code: 11,
        name: "unsupported".to_owned(),
    };
    update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Refused(refused)),
        t(1),
    );
    assert_eq!(m.stopped, Some(StopReason::Unsupported));
    assert_eq!(m.hold_retry_at, None);
    assert_eq!(opens(&update(&mut m, Event::Tick, t(60))), []);
}

#[test]
fn r_t_hold_9_battery_thermal_override_error_endings_latch() {
    let cases = [
        (EndReason::Battery, StopReason::Battery),
        (EndReason::Thermal, StopReason::Thermal),
        (EndReason::Override, StopReason::Override),
        (
            EndReason::Error("set-failed".to_owned()),
            StopReason::Error("set-failed".to_owned()),
        ),
    ];
    for (end, reason) in cases {
        let mut m = started(LID_WATCH, Some(Verdict::Current));
        run(&mut m, Event::LeftClick, t(0));
        claude_watched(&mut m, t(0));
        let fx = update(
            &mut m,
            hold_event(HoldKey::Session, HoldEvent::Ended(end)),
            t(5),
        );
        assert!(!m.holds.contains_key(&HoldKey::Session));
        assert_eq!(m.stopped, Some(reason));
        assert!(has(&fx, |e| matches!(e, Effect::Log(Level::Warn, _))));
        // No hold opens while latched, whatever power and heat do.
        let mut sys = m.sys;
        sys.on_ac = true;
        sys.thermal = Some(ThermalLevel::Nominal);
        assert_eq!(
            opens(&update(&mut m, Event::Polled { sys, holders: None }, t(30))),
            []
        );
        assert_eq!(opens(&update(&mut m, Event::Tick, t(60))), []);
    }
}

#[test]
fn r_t_hold_10_unwanted_holds_close() {
    let mut m = started(LID, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    let fx = update(
        &mut m,
        Event::Command(Cmd::SetOption(Opt::LidClosed, false)),
        t(5),
    );
    assert_eq!(closes(&fx), vec![HoldKey::Session]);
    assert!(m.holds.is_empty());
}

#[test]
fn r_t_hold_11_opens_before_closes() {
    let text = "[options]\nlid_closed = true\nplugged_in_only = true\n[watch]\nenabled = true\n";
    let mut m = started(text, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    assert!(m.holds.contains_key(&HoldKey::Session));
    // Unplugged in the same poll that first sees claude: the program opens, then the session
    // closes.
    let mut sys = m.sys;
    sys.on_ac = false;
    let e = Event::Polled {
        sys,
        holders: Some(vec![(holder("claude", None, 5), Kind::IdleSystemSleep)]),
    };
    let fx = update(&mut m, e, t(2));
    let open_at = fx
        .iter()
        .position(|e| matches!(e, Effect::HoldOpen { .. }))
        .unwrap();
    let close_at = fx
        .iter()
        .position(|e| matches!(e, Effect::HoldClose { .. }))
        .unwrap();
    assert!(open_at < close_at);
}

#[test]
fn r_t_hold_12_the_latch_clears_only_on_a_lid_closed_user_command() {
    let latched = |text: &str| {
        let mut m = started(text, Some(Verdict::Current));
        m.stopped = Some(StopReason::Override);
        m
    };
    let clearing: [(&str, Event); 4] = [
        (LID, Event::Command(Cmd::ResumeLidClosed)),
        ("", Event::Command(Cmd::SetWatch(true))),
        ("", Event::Command(Cmd::SetOption(Opt::LidClosed, true))),
        (LID, Event::LeftClick),
    ];
    for (text, e) in clearing {
        let mut m = latched(text);
        let label = format!("{e:?}");
        update(&mut m, e, t(1));
        assert_eq!(m.stopped, None, "{label}");
    }
    let keeping: [(&str, Event); 7] = [
        ("", Event::LeftClick),
        ("", Event::Command(Cmd::StartFor(Some(secs(60))))),
        (LID, Event::Command(Cmd::SetOption(Opt::ScreenOn, true))),
        (LID, Event::Command(Cmd::SetWatch(false))),
        (LID, Event::Command(Cmd::RetryHelper)),
        ("", Event::ConfigChanged(cfg(LID_WATCH))),
        (LID, Event::DidWake),
    ];
    for (text, e) in keeping {
        let mut m = latched(text);
        let label = format!("{e:?}");
        update(&mut m, e, t(1));
        assert_eq!(m.stopped, Some(StopReason::Override), "{label}");
    }
    // Changing the time of a running session is not a start.
    let mut m = latched(LID);
    m.session = Some(Session {
        started_wall: t(0).wall,
        deadline: None,
    });
    update(
        &mut m,
        Event::Command(Cmd::ChangeTime(Some(secs(60)))),
        t(1),
    );
    assert!(m.stopped.is_some());
}

/// A hold changed in place by a limits change, then ended or refused. Every hold an event removes
/// is closed, so no guard outlives the model's record.
#[test]
fn r_t_hold_13_a_hold_its_event_removes_is_closed() {
    let removing = [
        hold_event(prog("claude"), HoldEvent::Ended(EndReason::HelperGone)),
        hold_event(prog("claude"), HoldEvent::Ended(EndReason::Deadline)),
        hold_event(prog("claude"), HoldEvent::Ended(EndReason::Override)),
        open_failed(prog("claude"), ClientError::Timeout),
        open_failed(prog("claude"), refused(3, "battery")),
    ];
    for e in removing {
        let label = format!("{e:?}");
        let mut m = started(LID_WATCH, Some(Verdict::Current));
        claude_watched(&mut m, t(0));
        let limits = format!("{LID_WATCH}[lid_closed]\nbattery_floor = 30\n");
        let fx = update(&mut m, Event::ConfigChanged(cfg(&limits)), t(2));
        assert_eq!(changes(&fx), vec![prog("claude")]);
        assert_eq!(opens(&fx), []);
        let fx = update(&mut m, e, t(3));
        assert!(closes(&fx).contains(&prog("claude")), "{label}");
    }
    // The whole sequence: the reopened hold's Active is not lost, and turning the watcher off
    // closes it.
    let mut m = started(LID_WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    let limits = format!("{LID_WATCH}[lid_closed]\nbattery_floor = 30\n");
    update(&mut m, Event::ConfigChanged(cfg(&limits)), t(2));
    update(
        &mut m,
        hold_event(prog("claude"), HoldEvent::Ended(EndReason::HelperGone)),
        t(3),
    );
    let fx = update(&mut m, Event::Tick, t(13));
    assert_eq!(opens(&fx), vec![prog("claude")], "reopened after RETRY");
    update(&mut m, active(prog("claude")), t(14));
    let fx = update(&mut m, Event::Command(Cmd::SetWatch(false)), t(15));
    assert_eq!(closes(&fx), vec![prog("claude")]);
}

#[test]
fn r_t_hold_events_for_unknown_keys_are_ignored() {
    let mut m = started(LID, Some(Verdict::Current));
    update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::Override)),
        t(1),
    );
    assert_eq!(m.stopped, None);
    assert!(m.holds.is_empty());
}

// ───────────── Helper presence ─────────────

#[test]
fn r_t_helper_1_started_probes() {
    let mut m = Model::default();
    let fx = update(
        &mut m,
        Event::Started {
            config: cfg(""),
            login_item: true,
            show_login_item: false,
            sys: System::default(),
            settings_path: "/tmp/config.toml".into(),
            zone: zone(),
            clock12: false,
        },
        t(0),
    );
    assert!(fx.contains(&Effect::ProbeHelper));
    assert!(m.login_item && !m.show_login_item);
}

#[test]
fn r_t_helper_2_tick_probes_while_lid_requested_and_not_usable() {
    let mut m = started(WATCH, Some(Verdict::NotRunning));
    let fx = update(&mut m, Event::Tick, t(2));
    assert!(fx.contains(&Effect::ProbeHelper));
    assert_eq!(m.probe_at, Some(secs(2) + RETRY));
    assert_eq!(m.hold_retry_at, None, "a probe never delays an open");
    assert!(!update(&mut m, Event::Tick, t(4)).contains(&Effect::ProbeHelper));
    assert!(update(&mut m, Event::Tick, t(12)).contains(&Effect::ProbeHelper));

    // Not while nothing asks for lid-closed mode, nor while the helper is usable.
    let mut m = started("", Some(Verdict::NotRunning));
    assert!(!update(&mut m, Event::Tick, t(2)).contains(&Effect::ProbeHelper));
    for v in [Verdict::Stale, Verdict::Current, Verdict::Unknown] {
        let mut m = started(WATCH, Some(v));
        assert!(!update(&mut m, Event::Tick, t(2)).contains(&Effect::ProbeHelper));
    }
}

#[test]
fn r_t_helper_3_probed_sets_the_verdict() {
    let mut m = started("", None);
    assert_eq!(m.verdict, None);
    update(&mut m, Event::HelperProbed(Verdict::Stale), t(1));
    assert_eq!(m.verdict, Some(Verdict::Stale));
}

#[test]
fn r_t_helper_4_install_runs_once_and_only_when_offered() {
    for v in [Verdict::NotInstalled, Verdict::Incompatible, Verdict::Stale] {
        let mut m = started(LID, Some(v));
        let fx = update(&mut m, Event::Command(Cmd::InstallHelper), t(0));
        assert_eq!(fx.iter().filter(|e| **e == Effect::RunInstall).count(), 1);
        assert!(m.installing);
        assert!(
            !update(&mut m, Event::Command(Cmd::InstallHelper), t(1)).contains(&Effect::RunInstall)
        );
    }
    for v in [
        Verdict::NotRunning,
        Verdict::NotAdmin,
        Verdict::Current,
        Verdict::Unknown,
    ] {
        let mut m = started(LID, Some(v));
        assert!(
            !update(&mut m, Event::Command(Cmd::InstallHelper), t(0)).contains(&Effect::RunInstall)
        );
    }
}

#[test]
fn r_t_helper_5_to_7_install_done() {
    let installing = || {
        let mut m = started(LID, Some(Verdict::NotInstalled));
        update(&mut m, Event::Command(Cmd::InstallHelper), t(0));
        m
    };
    let mut m = installing();
    let fx = update(&mut m, Event::InstallDone(Ok(())), t(5));
    assert!(!m.installing);
    assert!(fx.contains(&Effect::ProbeHelper));

    let mut m = installing();
    update(
        &mut m,
        Event::InstallDone(Err(InstallError::Cancelled)),
        t(5),
    );
    assert!(!m.installing);
    assert!(m.errors.is_empty(), "the user said no");

    let mut m = installing();
    let message = "caffeinate2-helper not found next to /x/caffeinate2-tray; reinstall caffeinate2";
    let e = InstallError::Failed {
        status: 1,
        message: message.to_owned(),
    };
    update(&mut m, Event::InstallDone(Err(e)), t(5));
    assert!(!m.installing);
    assert_eq!(
        m.errors,
        vec![UiError {
            kind: ErrorKind::Install,
            detail: message.to_owned()
        }]
    );
}

#[test]
fn r_t_helper_8_retry_clears_the_wait_and_probes() {
    let mut m = started(LID, Some(Verdict::NotRunning));
    m.hold_retry_at = Some(secs(100));
    m.probe_at = Some(secs(100));
    let fx = update(&mut m, Event::Command(Cmd::RetryHelper), t(1));
    assert_eq!(m.hold_retry_at, None);
    assert_eq!(m.probe_at, None);
    assert!(fx.contains(&Effect::ProbeHelper));
}

#[test]
fn r_t_helper_9_a_tick_probe_never_delays_an_open() {
    // The probe timer and the open-retry timer are separate: a helper found usable by the probe
    // right after a tick probe is held at once.
    let mut m = started(LID, Some(Verdict::NotRunning));
    run(&mut m, Event::LeftClick, t(0));
    assert!(update(&mut m, Event::Tick, t(2)).contains(&Effect::ProbeHelper));
    let fx = update(&mut m, Event::HelperProbed(Verdict::Current), t(3));
    assert_eq!(opens(&fx), vec![HoldKey::Session]);
}

#[test]
fn r_t_helper_10_a_successful_install_holds_at_once() {
    // After a tick probe.
    let mut m = started(LID, Some(Verdict::NotInstalled));
    run(&mut m, Event::LeftClick, t(0));
    assert!(update(&mut m, Event::Tick, t(2)).contains(&Effect::ProbeHelper));
    update(&mut m, Event::Command(Cmd::InstallHelper), t(3));
    assert!(update(&mut m, Event::InstallDone(Ok(())), t(5)).contains(&Effect::ProbeHelper));
    let fx = update(&mut m, Event::HelperProbed(Verdict::Current), t(6));
    assert_eq!(opens(&fx), vec![HoldKey::Session]);

    // After a failed open: the install is a user action and clears the open retry, as
    // RetryHelper does.
    let mut m = started(LID, Some(Verdict::Current));
    update(&mut m, Event::LeftClick, t(0));
    update(
        &mut m,
        open_failed(HoldKey::Session, ClientError::NotInstalled),
        t(1),
    );
    update(&mut m, Event::HelperProbed(Verdict::NotInstalled), t(2));
    update(&mut m, Event::Command(Cmd::InstallHelper), t(3));
    update(&mut m, Event::InstallDone(Ok(())), t(4));
    let fx = update(&mut m, Event::HelperProbed(Verdict::Current), t(5));
    assert_eq!(opens(&fx), vec![HoldKey::Session]);

    // A cancelled or failed install leaves the open retry running.
    for e in [
        InstallError::Cancelled,
        InstallError::Failed {
            status: 1,
            message: "no".to_owned(),
        },
    ] {
        let mut m = started(LID, Some(Verdict::Current));
        update(&mut m, Event::LeftClick, t(0));
        update(
            &mut m,
            open_failed(HoldKey::Session, ClientError::NotInstalled),
            t(1),
        );
        update(&mut m, Event::Command(Cmd::InstallHelper), t(2));
        update(&mut m, Event::InstallDone(Err(e)), t(3));
        assert_eq!(
            opens(&update(&mut m, Event::HelperProbed(Verdict::Current), t(4))),
            []
        );
        assert_eq!(
            opens(&update(&mut m, Event::Tick, t(11))),
            vec![HoldKey::Session]
        );
    }
}

#[test]
fn r_t_hold_battery_endings_do_not_latch_with_the_floor_off() {
    // With the floor off no battery limit can trip: an ending from a hold opened with an older
    // floor reopens the hold with the current limits instead of latching.
    let off = format!("{LID}[lid_closed]\nbattery_floor = \"off\"\n");
    let ends = [
        open_failed(HoldKey::Session, refused(3, "battery")),
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::Battery)),
    ];
    for e in ends {
        let mut m = started(&off, Some(Verdict::Current));
        run(&mut m, Event::LeftClick, t(0));
        let fx = update(&mut m, e, t(1));
        assert_eq!(m.stopped, None);
        assert_eq!(closes(&fx), vec![HoldKey::Session]);
        assert_eq!(opens(&fx), vec![HoldKey::Session]);
        let opened = fx.iter().find_map(|e| match e {
            Effect::HoldOpen { opts, .. } => Some(opts.battery_floor),
            _ => None,
        });
        assert_eq!(opened, Some(0));
    }
    // A thermal ending still latches.
    let mut m = started(&off, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Ended(EndReason::Thermal)),
        t(1),
    );
    assert_eq!(m.stopped, Some(StopReason::Thermal));
}

// ───────────── Programs, grace and ignores ─────────────

#[test]
fn r_t_programs_1_tick_polls_holders_only_while_watching() {
    let mut m = started("", None);
    assert!(update(&mut m, Event::Tick, t(2)).contains(&Effect::Poll { holders: false }));
    let mut m = started(WATCH, None);
    assert!(update(&mut m, Event::Tick, t(2)).contains(&Effect::Poll { holders: true }));
}

#[test]
fn r_t_programs_2_polled_upserts_merges_and_keeps_full_wake() {
    let mut m = started(WATCH, Some(Verdict::Current));
    update(&mut m, Event::WillSleep, t(0));
    let mut sys = m.sys;
    sys.full_wake = true; // the poll's own value is ignored
    sys.on_ac = false;
    let system = Attribution {
        system: true,
        ..holder("powerd", None, 1)
    };
    let e = Event::Polled {
        sys,
        holders: Some(vec![
            (
                holder("Google Chrome", Some("com.google.Chrome"), 300),
                Kind::IdleSystemSleep,
            ),
            (
                holder("Google Chrome", Some("com.google.Chrome"), 301),
                Kind::IdleDisplaySleep,
            ),
            (system, Kind::SystemSleep),
        ]),
    };
    update(&mut m, e, t(10));
    assert!(!m.sys.full_wake);
    assert!(!m.sys.on_ac);
    assert_eq!(m.programs.len(), 1, "system programs are not listed");
    let p = &m.programs[&ProgramKey::app("com.google.Chrome")];
    assert_eq!(p.name, "Google Chrome");
    assert_eq!(
        p.bundle_path.as_deref(),
        Some(std::path::Path::new("/Applications/Google Chrome.app"))
    );
    assert_eq!(p.pids, [300, 301].into());
    assert_eq!(
        p.kinds,
        KindSet::from([Kind::IdleSystemSleep, Kind::IdleDisplaySleep])
    );
    assert_eq!(
        (p.episode_start, p.last_seen, p.seen_last_poll),
        (secs(10), secs(10), true)
    );

    // Seen again: the episode continues.
    let e = polled(
        &m,
        vec![(
            holder("Google Chrome", Some("com.google.Chrome"), 300),
            Kind::IdleSystemSleep,
        )],
    );
    update(&mut m, e, t(12));
    let p = &m.programs[&ProgramKey::app("com.google.Chrome")];
    assert_eq!((p.episode_start, p.last_seen), (secs(10), secs(12)));
    assert_eq!(p.pids, [300].into());

    // A watcher-off poll (holders None) leaves programs alone.
    update(&mut m, Event::Polled { sys, holders: None }, t(14));
    assert!(m.programs[&ProgramKey::app("com.google.Chrome")].seen_last_poll);
}

#[test]
fn r_t_programs_3_grace_is_10_s_of_awake_time_from_the_last_sighting() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("other"), IgnoreFor::ThisTime)),
        t(0),
    );
    let quiet = |m: &Model| polled(m, vec![]);
    let e = quiet(&m);
    let fx = update(&mut m, e, t(2));
    assert!(!m.programs[&cmd_key("claude")].seen_last_poll, "releasing");
    assert!(closes(&fx).is_empty(), "still wanted during grace");
    let e = quiet(&m);
    assert!(
        closes(&update(&mut m, e, t(10))).is_empty(),
        "10 s is not more than GRACE"
    );
    // Asleep for an hour: awake time does not move, so grace is not used up.
    let mut asleep = t(10);
    asleep.cont = secs(3610);
    asleep.wall = Timestamp(secs(BASE + 3610));
    let e = quiet(&m);
    assert_eq!(closes(&update(&mut m, e, asleep)), []);
    let mut later = asleep;
    later.awake = secs(11);
    let e = quiet(&m);
    let fx = update(&mut m, e, later);
    assert_eq!(closes(&fx), vec![prog("claude")]);
    assert!(m.programs.is_empty());
}

/// `s` seconds awake after an hour asleep: `cont` and `wall` are an hour ahead of `awake`.
fn after_sleep(s: u64) -> Now {
    Now {
        awake: secs(s),
        cont: secs(3600 + s),
        wall: Timestamp(secs(BASE + 3600 + s)),
    }
}

/// First seen after a sleep, where the clocks differ: the episode is on `cont` (for "· 25 min")
/// and grace on awake time.
#[test]
fn r_t_programs_3c_a_program_first_seen_after_a_sleep() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, after_sleep(100));
    let p = &m.programs[&cmd_key("claude")];
    assert_eq!((p.episode_start, p.last_seen), (secs(3700), secs(100)));
    let e = polled(&m, vec![]);
    assert_eq!(closes(&update(&mut m, e, after_sleep(110))), []);
    let e = polled(&m, vec![]);
    assert_eq!(
        closes(&update(&mut m, e, after_sleep(111))),
        vec![prog("claude")],
        "released 10 s of awake time after the last sighting"
    );
}

#[test]
fn r_t_programs_3b_dropping_a_program_ends_its_this_time_ignore() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::ThisTime)),
        t(1),
    );
    let e = polled(&m, vec![]);
    update(&mut m, e, t(20));
    assert!(m.this_time.is_empty());
}

#[test]
fn r_t_programs_4_did_wake_and_will_sleep() {
    let mut m = started(WATCH, None);
    update(&mut m, Event::WillSleep, t(0));
    assert!(!m.sys.full_wake);
    let fx = update(&mut m, Event::DidWake, t(1));
    assert!(m.sys.full_wake);
    assert!(fx.contains(&Effect::Poll { holders: true }));
}

#[test]
fn r_t_programs_5_set_watch_false_clears_programs_and_this_time() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::ThisTime)),
        t(1),
    );
    let fx = update(&mut m, Event::Command(Cmd::SetWatch(false)), t(2));
    assert!(m.programs.is_empty() && m.this_time.is_empty());
    assert!(fx.contains(&Effect::SaveConfig(ConfigEdit::SetWatch(false))));
}

#[test]
fn r_t_programs_6_this_time_ignore_closes_the_hold_at_once() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    let fx = update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::ThisTime)),
        t(1),
    );
    assert!(m.this_time.contains(&cmd_key("claude")));
    assert_eq!(closes(&fx), vec![prog("claude")]);
    assert!(
        !has(&fx, |e| matches!(e, Effect::SaveConfig(_))),
        "memory only"
    );
}

#[test]
fn r_t_programs_7_timed_and_always_ignores_go_to_the_model_then_the_file() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    let fx = update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::For(secs(3600)))),
        t(100),
    );
    let rule = IgnoreRule {
        program: cmd_key("claude"),
        name: Some("claude".to_owned()),
        until: Until::At(i64::try_from(BASE).unwrap() + 3700),
    };
    assert_eq!(m.config.ignore, vec![rule.clone()]);
    assert!(fx.contains(&Effect::SaveConfig(ConfigEdit::Ignore(rule))));
    assert_eq!(closes(&fx), vec![prog("claude")]);
    // The rule lapses on the wall clock.
    let e = polled(
        &m,
        vec![(holder("claude", None, 500), Kind::IdleSystemSleep)],
    );
    assert_eq!(opens(&update(&mut m, e, t(3699))), []);
    let e = polled(
        &m,
        vec![(holder("claude", None, 500), Kind::IdleSystemSleep)],
    );
    assert_eq!(opens(&update(&mut m, e, t(3700))), vec![prog("claude")]);

    // Always replaces the earlier rule for the program.
    update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::Always)),
        t(3800),
    );
    assert_eq!(m.config.ignore.len(), 1);
    assert_eq!(m.config.ignore[0].until, Until::Always);
}

#[test]
fn r_t_programs_8_unignore_removes_both_kinds_and_saves() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::Always)),
        t(1),
    );
    update(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::ThisTime)),
        t(1),
    );
    let fx = update(
        &mut m,
        Event::Command(Cmd::Unignore(cmd_key("claude"))),
        t(2),
    );
    assert!(m.config.ignore.is_empty() && m.this_time.is_empty());
    assert!(fx.contains(&Effect::SaveConfig(ConfigEdit::Unignore(cmd_key("claude")))));
    assert_eq!(opens(&fx), vec![prog("claude")]);
}

#[test]
fn r_t_programs_9_writes_blocked_keeps_changes_in_memory_only() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    update(&mut m, Event::ConfigChanged(cfg("[options")), t(1));
    for c in [
        Cmd::Ignore(cmd_key("claude"), IgnoreFor::Always),
        Cmd::Unignore(cmd_key("claude")),
        Cmd::SetOption(Opt::ScreenOn, true),
        Cmd::SetWatch(true),
    ] {
        let fx = update(&mut m, Event::Command(c), t(2));
        assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))));
    }
    assert!(m.config.options.screen_on);
}

#[test]
fn r_t_programs_9b_unignore_while_writes_blocked_keeps_the_rule() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    run(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("claude"), IgnoreFor::Always)),
        t(1),
    );
    run(
        &mut m,
        Event::Command(Cmd::Ignore(cmd_key("make"), IgnoreFor::ThisTime)),
        t(1),
    );
    update(&mut m, Event::ConfigChanged(cfg("[options")), t(2));
    let fx = update(
        &mut m,
        Event::Command(Cmd::Unignore(cmd_key("claude"))),
        t(3),
    );
    assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))));
    assert!(
        m.config
            .ignore
            .iter()
            .any(|r| r.program == cmd_key("claude"))
    );
    // This Time is memory only, and ends.
    update(&mut m, Event::Command(Cmd::Unignore(cmd_key("make"))), t(3));
    assert!(!m.this_time.contains(&cmd_key("make")));
}

// ───────────── Click Also Stops Programs ─────────────

const CLICK_WATCH: &str = "[options]\nclick_stops_programs = true\n[watch]\nenabled = true\n";

/// `claude` and `make` asserting idle sleep, both held Active.
fn two_watched(m: &mut Model, now: Now) {
    let e = polled(
        m,
        vec![
            (holder("claude", None, 500), Kind::IdleSystemSleep),
            (holder("make", None, 700), Kind::SystemSleep),
        ],
    );
    run(m, e, now);
    assert_eq!(m.holds[&prog("claude")].state, HoldState::Active);
    assert_eq!(m.holds[&prog("make")].state, HoldState::Active);
}

#[test]
fn r_t_click_1_off_the_click_only_toggles_your_session() {
    let mut m = started(WATCH, Some(Verdict::Current));
    assert!(!m.config.options.click_stops_programs, "off by default");
    claude_watched(&mut m, t(0));
    for on in [true, false] {
        let fx = update(&mut m, Event::LeftClick, t(1));
        assert_eq!(m.session.is_some(), on);
        assert_eq!(closes(&fx), []);
        assert!(m.holds.contains_key(&prog("claude")));
        assert!(m.this_time.is_empty());
    }
}

#[test]
fn r_t_click_2_with_only_programs_held_ignores_them_this_time() {
    let mut m = started(CLICK_WATCH, Some(Verdict::Current));
    two_watched(&mut m, t(0));
    let fx = update(&mut m, Event::LeftClick, t(1));
    assert_eq!(m.session, None, "the click does not start a session");
    assert_eq!(
        m.this_time,
        BTreeSet::from([cmd_key("claude"), cmd_key("make")])
    );
    // Both holds close in the same update, so sleep comes back on.
    assert_eq!(closes(&fx), vec![prog("claude"), prog("make")]);
    assert!(m.holds.is_empty());
    assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))));
}

#[test]
fn r_t_click_3_ends_your_session_and_the_programs_together() {
    let text = CLICK_WATCH.replace("[options]\n", "[options]\nlid_closed = true\n");
    let mut m = started(&text, Some(Verdict::Current));
    session_on(&mut m, t(0));
    claude_watched(&mut m, t(1));
    assert_eq!(m.holds[&HoldKey::Session].state, HoldState::Active);
    let fx = update(&mut m, Event::LeftClick, t(2));
    assert_eq!(m.session, None);
    assert_eq!(m.this_time, BTreeSet::from([cmd_key("claude")]));
    assert_eq!(closes(&fx), vec![HoldKey::Session, prog("claude")]);
    assert!(m.holds.is_empty());
}

#[test]
fn r_t_click_4_the_next_click_starts_your_session_and_the_programs_stay_ignored() {
    let mut m = started(CLICK_WATCH, Some(Verdict::Current));
    two_watched(&mut m, t(0));
    run(&mut m, Event::LeftClick, t(1));
    let fx = update(&mut m, Event::LeftClick, t(2));
    assert!(m.session.is_some());
    assert_eq!(opens(&fx), []);
    assert_eq!(
        m.this_time,
        BTreeSet::from([cmd_key("claude"), cmd_key("make")])
    );
    // Still asserting: still ignored. The next click stops only your session.
    let still = |m: &Model| {
        polled(
            m,
            vec![
                (holder("claude", None, 500), Kind::IdleSystemSleep),
                (holder("make", None, 700), Kind::SystemSleep),
            ],
        )
    };
    let e = still(&m);
    assert_eq!(opens(&update(&mut m, e, t(4))), []);
    update(&mut m, Event::LeftClick, t(5));
    assert_eq!(m.session, None);
    assert_eq!(m.this_time.len(), 2);
    // This Time ends with the episode, as from the menu: a later run is watched again.
    let e = polled(&m, vec![]);
    update(&mut m, e, t(20));
    assert!(m.this_time.is_empty());
    let e = still(&m);
    assert_eq!(
        opens(&update(&mut m, e, t(22))),
        vec![prog("claude"), prog("make")]
    );
}

#[test]
fn r_t_click_5_never_changes_the_ignore_rules() {
    let text = format!(
        "{CLICK_WATCH}[[watch.ignore]]\nprogram = \"cmd:make\"\nuntil = \"always\"\n\n\
         [[watch.ignore]]\nprogram = \"cmd:claude\"\nuntil = \"2026-11-23T00:00:00-06:00\"\n"
    );
    let mut m = started(&text, Some(Verdict::Current));
    let rules = m.config.ignore.clone();
    assert_eq!(rules.len(), 2);
    // `claude`'s rule has lapsed, so it is held; `make` is ignored by its rule and has no hold.
    let e = polled(
        &m,
        vec![
            (holder("claude", None, 500), Kind::IdleSystemSleep),
            (holder("make", None, 700), Kind::SystemSleep),
        ],
    );
    run(&mut m, e, t(86_400));
    assert_eq!(m.holds.keys().collect::<Vec<_>>(), [&prog("claude")]);
    for s in 1..=3 {
        let fx = update(&mut m, Event::LeftClick, t(86_400 + s));
        assert_eq!(m.config.ignore, rules);
        assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))));
    }
    assert_eq!(m.this_time, BTreeSet::from([cmd_key("claude")]));
}

#[test]
fn r_t_click_6_a_program_without_a_hold_or_sleep_off_outside_does_not_count() {
    // Waiting for the helper: the program keeps nothing awake yet, so the click starts a session.
    let mut m = started(CLICK_WATCH, Some(Verdict::NotInstalled));
    let e = polled(
        &m,
        vec![(holder("claude", None, 500), Kind::IdleSystemSleep)],
    );
    run(&mut m, e, t(0));
    assert!(m.programs.contains_key(&cmd_key("claude")) && m.holds.is_empty());
    update(&mut m, Event::LeftClick, t(1));
    assert!(m.session.is_some());
    assert!(m.this_time.is_empty());

    // Sleep turned off by pmset: the click cannot change it, so it starts a session as usual.
    let mut m = started(CLICK_WATCH, Some(Verdict::Current));
    m.sys.sleep_disabled = true;
    update(&mut m, Event::LeftClick, t(1));
    assert!(m.session.is_some());
}

// ───────────── Errors ─────────────

#[test]
fn r_t_errors_1_local_failure_keeps_the_session_and_retries_on_the_tick() {
    let mut m = started("[options]\nscreen_on = true\n", None);
    update(&mut m, Event::LeftClick, t(0));
    let failed = LocalError {
        kind: Kind::IdleDisplaySleep,
        code: Some(libcaff::IoReturn::NOT_PRIVILEGED),
    };
    let fx = update(&mut m, Event::LocalDone(Err(failed)), t(1));
    assert!(m.session.is_some());
    assert_eq!(m.local.retry_at, Some(secs(1) + RETRY));
    assert_eq!(m.errors[0].kind, ErrorKind::Local(Kind::IdleDisplaySleep));
    assert_eq!(m.errors[0].detail, "kIOReturnNotPrivileged (0xe00002c1)");
    assert!(!has(&fx, |e| matches!(e, Effect::SetLocal { .. })));
    assert!(!has(&update(&mut m, Event::Tick, t(10)), |e| matches!(
        e,
        Effect::SetLocal { .. }
    )));
    let fx = update(&mut m, Event::Tick, t(11));
    assert!(has(&fx, |e| matches!(e, Effect::SetLocal { .. })));
    // A later success removes the error.
    let want = local_want(&m);
    update(&mut m, Event::LocalDone(Ok(want)), t(11));
    assert_eq!(m.errors, []);
}

#[test]
fn r_t_errors_2_one_row_per_kind_newest_first_and_click_dismisses() {
    let mut m = started("", None);
    let io = |s: &str| SaveError::Io(std::io::Error::other(s.to_owned()));
    update(&mut m, Event::SaveDone(Err(io("disk full"))), t(0));
    update(&mut m, login_failed(true, "permission denied"), t(1));
    update(&mut m, Event::SaveDone(Err(io("read-only"))), t(2));
    let kinds: Vec<ErrorKind> = m.errors.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, vec![ErrorKind::ConfigWrite, ErrorKind::LoginItem]);
    assert_eq!(m.errors[0].detail, "read-only");
    update(
        &mut m,
        Event::Command(Cmd::DismissError(ErrorKind::ConfigWrite)),
        t(3),
    );
    assert_eq!(m.errors.len(), 1);
}

#[test]
fn r_t_errors_3_logged_at_most_once_per_kind_per_minute() {
    let mut m = started("", None);
    let io = || SaveError::Io(std::io::Error::other("disk full"));
    let logs = |fx: &[Effect]| {
        fx.iter()
            .filter(|e| matches!(e, Effect::Log(Level::Error, _)))
            .count()
    };
    assert_eq!(logs(&update(&mut m, Event::SaveDone(Err(io())), t(0))), 1);
    assert_eq!(logs(&update(&mut m, Event::SaveDone(Err(io())), t(59))), 0);
    let other = login_failed(false, "x");
    assert_eq!(logs(&update(&mut m, other, t(59))), 1, "another kind");
    assert_eq!(logs(&update(&mut m, Event::SaveDone(Err(io())), t(60))), 1);
}

#[test]
fn r_t_errors_4_login_item_failure_restores_the_checkbox() {
    let mut m = started("", None);
    let fx = update(&mut m, Event::Command(Cmd::SetLoginItem(true)), t(0));
    assert!(fx.contains(&Effect::WriteLoginItem(true)));
    assert!(m.login_item);
    update(&mut m, login_failed(false, "denied"), t(1));
    assert!(!m.login_item);
    assert_eq!(m.errors[0].kind, ErrorKind::LoginItem);
}

/// On, then off, then the first write fails: the checkbox shows what is on disk.
#[test]
fn r_t_errors_4b_login_item_results_carry_the_state_on_disk() {
    let mut m = started("", None);
    update(&mut m, Event::Command(Cmd::SetLoginItem(true)), t(0));
    update(&mut m, Event::Command(Cmd::SetLoginItem(false)), t(0));
    update(&mut m, login_failed(false, "denied"), t(1));
    assert!(!m.login_item);
    let done = Event::LoginItemDone {
        present: false,
        error: None,
    };
    update(&mut m, done, t(1));
    assert!(!m.login_item);
    assert_eq!(m.errors, [], "a later success clears the row");
}

// ───────────── Settings reload and writes ─────────────

#[test]
fn r_m_1_a_changed_file_applies_and_reconciles_at_once() {
    let mut m = started("", Some(Verdict::Current));
    session_on(&mut m, t(0));
    let fx = update(&mut m, Event::ConfigChanged(cfg(LID)), t(2));
    assert!(m.config.options.lid_closed);
    assert_eq!(opens(&fx), vec![HoldKey::Session]);
    assert!(
        !has(&fx, |e| matches!(e, Effect::SaveConfig(_))),
        "reading is not writing"
    );
}

#[test]
fn r_m_2_a_syntax_error_blocks_writes_and_keeps_the_last_good_settings() {
    let text = "recent = [\"45m\"]\n[options]\nscreen_on = true\n[watch]\nenabled = true\n\
                [lid_closed]\nbattery_floor = 40\n[[watch.ignore]]\nprogram = \"cmd:make\"\nuntil = \"always\"\n";
    let mut m = started(text, Some(Verdict::Current));
    let broken = cfg("[options\n");
    let Err(syntax) = broken.clone() else {
        panic!("must not parse")
    };
    update(&mut m, Event::ConfigChanged(broken), t(2));
    assert!(m.writes_blocked);
    assert_eq!(m.config_problem, Some(ConfigProblem::Syntax(syntax)));
    assert!(m.config.options.screen_on && m.config.watch.enabled);
    assert_eq!(m.config.recent, vec!["45m".to_owned()]);
    assert_eq!(m.config.ignore.len(), 1);
    assert_eq!(
        m.config.lid_closed,
        LidClosedLimits::default(),
        "[lid_closed] takes its defaults"
    );
    // A later good read unblocks.
    update(&mut m, Event::ConfigChanged(cfg("")), t(4));
    assert!(!m.writes_blocked);
    assert_eq!(m.config_problem, None);
}

#[test]
fn r_m_3_a_bad_value_is_its_default_with_a_warning_and_writes_stay_allowed() {
    let mut m = started("", Some(Verdict::Current));
    update(
        &mut m,
        Event::ConfigChanged(cfg("[lid_closed]\nbattery_floor = 0\n")),
        t(1),
    );
    assert!(!m.writes_blocked);
    assert_eq!(m.config.lid_closed.battery_floor, Floor::Percent(15));
    let Some(ConfigProblem::Values {
        warnings,
        unknown_keys,
    }) = &m.config_problem
    else {
        panic!("{:?}", m.config_problem)
    };
    assert_eq!(warnings[0].key, "lid_closed.battery_floor");
    assert_eq!(unknown_keys, &Vec::<String>::new());
    let fx = update(
        &mut m,
        Event::Command(Cmd::SetOption(Opt::Disks, true)),
        t(2),
    );
    assert!(fx.contains(&Effect::SaveConfig(ConfigEdit::SetOption(Opt::Disks, true))));
}

#[test]
fn r_m_4_unknown_keys_and_bad_ignore_or_recent_entries() {
    let text = "ignored_apps = [\"x\"]\nrecent = [\"45\"]\n[[watch.ignore]]\nprogram = \"nope\"\nuntil = \"always\"\n";
    let m = started(text, None);
    let Some(ConfigProblem::Values {
        warnings,
        unknown_keys,
    }) = &m.config_problem
    else {
        panic!("{:?}", m.config_problem)
    };
    assert_eq!(unknown_keys, &vec!["ignored_apps".to_owned()]);
    let keys: Vec<&str> = warnings.iter().map(|w| w.key.as_str()).collect();
    assert!(
        keys.contains(&"recent") && keys.contains(&"watch.ignore[1].program"),
        "{keys:?}"
    );
    assert!(m.config.recent.is_empty() && m.config.ignore.is_empty());
}

#[test]
fn r_m_5_a_deleted_file_is_defaults_with_problems_cleared() {
    let mut m = started("ignored_apps = 1\n[options]\nscreen_on = true\n", None);
    assert!(m.config_problem.is_some());
    update(
        &mut m,
        Event::ConfigChanged(Ok(ConfigRead::default())),
        t(2),
    );
    assert_eq!(m.config, settings::Config::default());
    assert_eq!(m.config_problem, None);
}

#[test]
fn r_m_6_new_limits_change_lid_closed_holds_and_the_session_keeps_its_deadline() {
    let mut m = started(LID_WATCH, Some(Verdict::Current));
    run(
        &mut m,
        Event::Command(Cmd::StartFor(Some(secs(3600)))),
        t(0),
    );
    claude_watched(&mut m, t(0));
    let deadline = m.session.unwrap().deadline;
    let text = format!("{LID_WATCH}[lid_closed]\nresume = false\n");
    let fx = update(&mut m, Event::ConfigChanged(cfg(&text)), t(10));
    assert_eq!(changes(&fx), vec![HoldKey::Session, prog("claude")]);
    assert_eq!(opens(&fx), []);
    assert_eq!(closes(&fx), []);
    // The holds keep working: their state is untouched.
    assert!(m.holds.values().all(|h| h.state == HoldState::Active));
    assert_eq!(m.session.unwrap().deadline, deadline);
    assert!(m.holds.values().all(|h| !h.spec.limits.resume));
}

#[test]
fn r_m_7_turning_the_watcher_off_in_the_file_clears_programs() {
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    let fx = update(&mut m, Event::ConfigChanged(cfg("")), t(2));
    assert!(m.programs.is_empty());
    assert_eq!(closes(&fx), vec![prog("claude")]);
}

#[test]
fn r_m_8_a_blocked_save_blocks_writes_and_an_io_failure_is_an_error_row() {
    let mut m = started("", None);
    let syntax = Syntax {
        line: Some(2),
        msg: "invalid table header".to_owned(),
    };
    update(
        &mut m,
        Event::SaveDone(Err(SaveError::Blocked(syntax.clone()))),
        t(1),
    );
    assert!(m.writes_blocked);
    assert_eq!(m.config_problem, Some(ConfigProblem::Syntax(syntax)));
    assert_eq!(m.errors, []);

    let mut m = started("", None);
    update(
        &mut m,
        Event::Command(Cmd::SetOption(Opt::ScreenOn, true)),
        t(0),
    );
    let io = SaveError::Io(std::io::Error::other("Read-only file system"));
    update(&mut m, Event::SaveDone(Err(io)), t(1));
    assert!(m.config.options.screen_on, "the change lasts until quit");
    assert_eq!(m.errors[0].kind, ErrorKind::ConfigWrite);
}

/// Lid-Closed Safety ▸: each limit row changes the model and writes its key, and an open Lid-Closed
/// Mode hold is changed in place to the new limits; while writes are blocked nothing changes.
#[test]
fn r_m_9_safety_rows_write_the_limits_and_change_open_holds() {
    let cases = [
        (
            Cmd::SetBatteryFloor(Floor::Percent(25)),
            ConfigEdit::SetBatteryFloor(Floor::Percent(25)),
        ),
        (
            Cmd::SetBatteryFloor(Floor::Off),
            ConfigEdit::SetBatteryFloor(Floor::Off),
        ),
        (
            Cmd::SetSleepWhenHot(false),
            ConfigEdit::SetSleepWhenHot(false),
        ),
        (Cmd::SetResume(false), ConfigEdit::SetResume(false)),
    ];
    for (cmd, edit) in cases {
        let label = format!("{cmd:?}");
        let mut m = started(LID_WATCH, Some(Verdict::Current));
        claude_watched(&mut m, t(0));
        let fx = update(&mut m, Event::Command(cmd.clone()), t(1));
        assert!(fx.contains(&Effect::SaveConfig(edit)), "{label}");
        assert_eq!(changes(&fx), vec![prog("claude")], "{label}");
        assert_eq!(m.holds[&prog("claude")].spec.limits, m.config.lid_closed);

        let mut m = started(LID_WATCH, Some(Verdict::Current));
        update(&mut m, Event::ConfigChanged(cfg("x = [")), t(0));
        let before = m.config.lid_closed;
        let fx = update(&mut m, Event::Command(cmd), t(1));
        assert_eq!(m.config.lid_closed, before, "{label}");
        assert!(!has(&fx, |e| matches!(e, Effect::SaveConfig(_))), "{label}");
    }
    let mut m = started("", None);
    assert_eq!(
        update(&mut m, Event::Command(Cmd::OpenFloorCustom), t(0)),
        vec![Effect::ShowCustomPopover(Ask::Floor)]
    );
}

fn session_record(id: u32, pid: i32) -> Record {
    Record {
        id,
        pid,
        started_us: 1,
        since: i64::try_from(BASE).unwrap(),
        ends: None,
        wait: None,
        keeps: Vec::new(),
        command: Some("make test".to_owned()),
    }
}

/// Stop Session signals the session the menu listed, by id; an id no longer listed does nothing.
#[test]
fn r_t_others_stop_session_signals_the_listed_session() {
    let mut m = started("", None);
    let record = session_record(3, 4242);
    update(
        &mut m,
        Event::Others(others(&[], vec![record.clone()], 1, 501)),
        t(0),
    );
    let fx = update(&mut m, Event::Command(Cmd::StopSession(3)), t(1));
    assert!(fx.contains(&Effect::StopSession(record)));
    let fx = update(&mut m, Event::Command(Cmd::StopSession(4)), t(1));
    assert!(!has(&fx, |e| matches!(e, Effect::StopSession(_))));
}

/// Turning Lid-Closed Mode or App Watcher on with no helper that can serve it starts the install
/// at once; a helper from another build is only replaced on Update Helper….
#[test]
fn r_t_helper_turning_lid_closed_on_installs_the_helper() {
    let on = [Cmd::SetOption(Opt::LidClosed, true), Cmd::SetWatch(true)];
    for cmd in on {
        for (verdict, installs) in [
            (Verdict::NotInstalled, true),
            (Verdict::Incompatible, true),
            (Verdict::Stale, false),
            (Verdict::NotAdmin, false),
            (Verdict::Current, false),
        ] {
            let mut m = started("", Some(verdict));
            let fx = update(&mut m, Event::Command(cmd.clone()), t(0));
            let label = format!("{cmd:?} {verdict:?}");
            assert_eq!(fx.contains(&Effect::RunInstall), installs, "{label}");
            assert_eq!(m.installing, installs, "{label}");
        }
    }
    let mut m = started("", Some(Verdict::NotInstalled));
    update(
        &mut m,
        Event::Command(Cmd::SetOption(Opt::LidClosed, true)),
        t(0),
    );
    let fx = update(&mut m, Event::Command(Cmd::SetWatch(true)), t(0));
    assert!(!fx.contains(&Effect::RunInstall), "one install at a time");
}

/// Uninstall Helper… runs once, reports a failure as an error row, and probes after.
#[test]
fn r_t_helper_uninstall() {
    let mut m = started("", Some(Verdict::Current));
    let fx = update(&mut m, Event::Command(Cmd::UninstallHelper), t(0));
    assert_eq!(fx, [Effect::RunUninstall]);
    assert!(m.uninstalling);
    assert_eq!(
        update(&mut m, Event::Command(Cmd::UninstallHelper), t(0)),
        []
    );
    let fx = update(
        &mut m,
        Event::UninstallDone(Err(InstallError::Cancelled)),
        t(1),
    );
    assert!(!m.uninstalling);
    assert!(fx.contains(&Effect::ProbeHelper));
    assert_eq!(m.errors, []);
    update(&mut m, Event::Command(Cmd::UninstallHelper), t(2));
    update(
        &mut m,
        Event::UninstallDone(Err(InstallError::Client(ClientError::Io("no".to_owned())))),
        t(3),
    );
    assert_eq!(m.errors[0].kind, ErrorKind::Uninstall);
    let mut m = started("", Some(Verdict::NotInstalled));
    assert_eq!(
        update(&mut m, Event::Command(Cmd::UninstallHelper), t(0)),
        []
    );
}

fn notes(fx: &[Effect]) -> Vec<String> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Notify { title, body } => Some(format!("{title}: {body}")),
            _ => None,
        })
        .collect()
}

/// A limit that pauses Lid-Closed Mode notifies once however many holds pause with it; a limit
/// that stops it notifies once as it latches; a timed session notifies when it ends.
#[test]
fn r_t_notifications() {
    let mut m = started(LID_WATCH, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    claude_watched(&mut m, t(0));
    update(&mut m, active(HoldKey::Session), t(0));
    let paused = |k: HoldKey| hold_event(k, HoldEvent::Paused(Limit::Battery));
    let fx = update(&mut m, paused(HoldKey::Session), t(1));
    assert_eq!(
        notes(&fx),
        [
            "Lid-Closed Mode Paused: The battery is at 15%. It resumes when your Mac is plugged in or back at 20%."
        ]
    );
    assert_eq!(
        notes(&update(&mut m, paused(prog("claude")), t(1))),
        [] as [&str; 0]
    );
    assert_eq!(
        notes(&update(&mut m, paused(HoldKey::Session), t(1))),
        [] as [&str; 0]
    );

    let ended = |k: HoldKey| hold_event(k, HoldEvent::Ended(EndReason::Thermal));
    let fx = update(&mut m, ended(HoldKey::Session), t(2));
    assert_eq!(
        notes(&fx),
        [
            "Lid-Closed Mode Stopped: Your Mac got too hot, so it can sleep. Resume it from the menu."
        ]
    );
    assert_eq!(
        notes(&update(&mut m, ended(prog("claude")), t(2))),
        [] as [&str; 0]
    );

    let mut m = started("", Some(Verdict::Current));
    run(&mut m, Event::Command(Cmd::StartFor(Some(secs(60)))), t(0));
    let fx = update(&mut m, Event::Tick, t(61));
    assert!(m.session.is_none());
    assert_eq!(
        notes(&fx),
        ["Keep Awake Ended: The time you set is up. Your Mac can sleep again."]
    );
    // Stopping it yourself says nothing.
    run(&mut m, Event::Command(Cmd::StartFor(Some(secs(60)))), t(70));
    assert_eq!(
        notes(&update(&mut m, Event::Command(Cmd::Stop), t(71))),
        [] as [&str; 0]
    );
}

// ───────────── Quit and other commands ─────────────

#[test]
fn r_t_quit_releases_everything_then_exits() {
    let mut m = started(LID_WATCH, Some(Verdict::Current));
    run(&mut m, Event::LeftClick, t(0));
    claude_watched(&mut m, t(0));
    let fx = update(&mut m, Event::Command(Cmd::Quit), t(5));
    let mut closed = closes(&fx);
    closed.sort();
    assert_eq!(closed, vec![HoldKey::Session, prog("claude")]);
    assert!(fx.contains(&Effect::SetLocal {
        want: KindSet::new(),
        details: String::new()
    }));
    assert_eq!(fx.last(), Some(&Effect::Exit));
    assert_eq!(opens(&update(&mut m, Event::Tick, t(6))), []);
}

#[test]
fn r_t_commands_open_things() {
    let mut m = started("", None);
    assert_eq!(
        update(&mut m, Event::Command(Cmd::OpenSettingsFile), t(0)),
        vec![Effect::OpenFile(
            "/Users/u/Library/Application Support/caffeinate2/config.toml".into()
        )]
    );
    assert_eq!(
        update(&mut m, Event::Command(Cmd::OpenAbout), t(0)),
        vec![Effect::ShowAbout]
    );
    assert_eq!(REPOSITORY, "https://github.com/randomblock1/caffeinate2");
    assert_eq!(
        update(&mut m, Event::Command(Cmd::OpenCustom), t(0)),
        vec![Effect::ShowCustomPopover(Ask::Time)]
    );
    assert_eq!(
        update(&mut m, Event::Command(Cmd::OpenLoginItems), t(0)),
        vec![Effect::OpenUrl(
            "x-apple.systempreferences:com.apple.LoginItems-Settings.extension"
        )]
    );
    assert_eq!(
        update(&mut m, Event::Command(Cmd::CopyUndoSleepOff), t(0)),
        vec![Effect::CopyText("sudo pmset -a disablesleep 0".to_owned())]
    );
}

#[test]
fn sec9_timing_constants() {
    assert_eq!(POLL, secs(2));
    assert_eq!(GRACE, secs(10));
    assert_eq!(RETRY, secs(10));
    assert_eq!(settings::RECENT_MAX, 2);
    let presets: Vec<u64> = PRESETS.iter().map(|(d, _)| d.as_secs()).collect();
    assert_eq!(presets, [900, 1800, 3600, 7200, 14_400, 28_800]);
}

// ───────────── Event sources and the timer ─────────────

#[test]
fn lid_close_drops_the_screen_kinds_at_once() {
    let mut m = started(
        "[options]\nscreen_on = true\nscreen_unlocked = true\n",
        None,
    );
    session_on(&mut m, t(0));
    assert!(m.local.held.contains(&Kind::IdleDisplaySleep));
    let fx = update(
        &mut m,
        Event::Lid {
            closed: true,
            causes_sleep: true,
        },
        t(1),
    );
    let want: KindSet = [Kind::IdleSystemSleep].into();
    assert!(fx.contains(&Effect::SetLocal {
        want,
        details: strings::LOCAL_DETAILS.to_owned(),
    }));
    assert!(fx.contains(&Effect::Poll { holders: false }));
    // A closed lid that does not sleep the Mac (a display on power) keeps them.
    let mut m = started("[options]\nscreen_on = true\n", None);
    session_on(&mut m, t(0));
    let fx = update(
        &mut m,
        Event::Lid {
            closed: true,
            causes_sleep: false,
        },
        t(1),
    );
    assert!(!has(&fx, |e| matches!(e, Effect::SetLocal { .. })));
}

#[test]
fn notifications_poll_and_only_assertions_read_holders() {
    let mut m = started(WATCH, None);
    let fx = update(&mut m, Event::Changed { assertions: false }, t(1));
    assert_eq!(fx, [Effect::Poll { holders: false }]);
    let fx = update(&mut m, Event::Changed { assertions: true }, t(2));
    assert_eq!(fx, [Effect::Poll { holders: true }]);
    let mut m = started("", None);
    let fx = update(&mut m, Event::Changed { assertions: true }, t(1));
    assert_eq!(fx, [Effect::Poll { holders: false }]);
}

#[test]
fn opening_the_menu_polls_and_refreshes_while_open() {
    let mut m = started("", None);
    assert_eq!(next_wake(&m, t(0)), None);
    let fx = update(&mut m, Event::MenuOpened, t(10));
    // The holders even with App Watcher off: the menu lists the apps keeping the Mac awake.
    assert_eq!(
        fx,
        [
            Effect::Poll { holders: true },
            Effect::ReadLoginItem,
            Effect::ReadOthers,
            Effect::WatchOthers(true),
            Effect::ProbeHelper
        ]
    );
    assert!(m.menu_open);
    update(&mut m, Event::LoginItemRead { present: true }, t(10));
    assert!(m.login_item, "turned on in System Settings meanwhile");
    assert_eq!(next_wake(&m, t(10)), Some(MENU_REFRESH + WAKE_MARGIN));
    assert_eq!(next_wake(&m, t(13)), Some(secs(2) + WAKE_MARGIN));
    assert_eq!(
        update(&mut m, Event::MenuClosed, t(14)),
        [Effect::WatchOthers(false)],
        "Also Keeping Awake stops refreshing"
    );
    assert!(!m.menu_open);
    assert_eq!(next_wake(&m, t(14)), None);
    assert_eq!(
        update(&mut m, Event::Changed { assertions: true }, t(15)),
        [Effect::Poll { holders: false }],
        "closed, with App Watcher off, nobody needs the holders"
    );
}

/// With App Watcher off the open menu lists the apps keeping the Mac awake, holds nothing for
/// them, and forgets them when it closes or the watcher turns on.
#[test]
fn r_t_programs_preventing_apps_are_listed_with_the_watcher_off() {
    let mut m = started("", Some(Verdict::Current));
    update(&mut m, Event::MenuOpened, t(0));
    let e = polled(
        &m,
        vec![
            (holder("claude", None, 500), Kind::IdleSystemSleep),
            (
                holder("Music", Some("com.apple.Music"), 600),
                Kind::IdleDisplaySleep,
            ),
            (holder("backupd", None, 700), Kind::DiskIdle),
        ],
    );
    let fx = update(&mut m, e, t(1));
    let names: Vec<&str> = m.preventing.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["Music", "claude"], "qualifying kinds only, by key");
    assert!(m.programs.is_empty());
    assert_eq!(opens(&fx), []);
    update(&mut m, Event::MenuClosed, t(2));
    assert_eq!(m.preventing, []);

    update(&mut m, Event::MenuOpened, t(3));
    let e = polled(
        &m,
        vec![(holder("claude", None, 500), Kind::IdleSystemSleep)],
    );
    update(&mut m, e, t(4));
    assert_eq!(m.preventing.len(), 1);
    update(&mut m, Event::Command(Cmd::SetWatch(true)), t(5));
    assert_eq!(m.preventing, []);
}

// ───────────── The helper's state ─────────────

#[test]
fn the_helper_is_probed_again_when_it_may_have_changed() {
    let mut m = started("", Some(Verdict::Current));
    // Menu opens: at most one probe per RETRY.
    assert!(update(&mut m, Event::MenuOpened, t(20)).contains(&Effect::ProbeHelper));
    update(&mut m, Event::MenuClosed, t(21));
    assert!(!update(&mut m, Event::MenuOpened, t(25)).contains(&Effect::ProbeHelper));
    // A wake.
    assert!(update(&mut m, Event::DidWake, t(26)).contains(&Effect::ProbeHelper));
    // The record appearing or going.
    let sys = System {
        owned: true,
        sleep_disabled: true,
        ..m.sys
    };
    let fx = update(&mut m, Event::Polled { sys, holders: None }, t(27));
    assert!(fx.contains(&Effect::ProbeHelper));
    let fx = update(&mut m, Event::Polled { sys, holders: None }, t(28));
    assert!(!fx.contains(&Effect::ProbeHelper));
    // A hold back after a reconnect: the helper restarted, perhaps upgraded.
    let mut m = started(LID, Some(Verdict::Current));
    session_on(&mut m, t(0));
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Reconnecting),
        t(1),
    );
    assert!(!fx.contains(&Effect::ProbeHelper));
    let fx = update(
        &mut m,
        hold_event(HoldKey::Session, HoldEvent::Active),
        t(2),
    );
    assert!(fx.contains(&Effect::ProbeHelper));
}

#[test]
fn a_stranded_record_is_told_from_caff_holding() {
    let mut m = started("", Some(Verdict::Current));
    let sys = System {
        owned: true,
        sleep_disabled: true,
        ..m.sys
    };
    run(&mut m, Event::Polled { sys, holders: None }, t(1));
    // caff holds: the helper has holds.
    update(&mut m, Event::HelperHolds(Some(1)), t(2));
    assert!(!stranded(&m));
    assert_eq!(
        header_of(&view(&m, t(2))),
        "caff is keeping your Mac awake, even with the lid closed"
    );
    // Nothing holds, yet the record and the setting stay.
    update(&mut m, Event::HelperHolds(Some(0)), t(3));
    assert!(stranded(&m));
    let v = view(&m, t(3));
    assert_eq!(
        header_of(&v),
        "Sleep was left turned off by caffeinate2's helper"
    );
    assert!(v.icon.badge.is_some());
    // The helper not running at all.
    update(&mut m, Event::HelperHolds(None), t(4));
    update(&mut m, Event::HelperProbed(Verdict::NotRunning), t(4));
    assert!(stranded(&m));
    // The tray's own hold may be the one a probe missed.
    let mut m = started(LID, Some(Verdict::Current));
    session_on(&mut m, t(0));
    let sys = System {
        owned: true,
        sleep_disabled: true,
        ..m.sys
    };
    update(&mut m, Event::Polled { sys, holders: None }, t(1));
    update(&mut m, Event::HelperHolds(Some(0)), t(1));
    assert!(!stranded(&m));
}

#[test]
fn idle_sets_no_timer_and_the_watcher_a_slow_one() {
    let m = started("", Some(Verdict::Current));
    assert_eq!(next_wake(&m, t(100)), None);
    let mut m = started(WATCH, Some(Verdict::Current));
    update(&mut m, Event::Tick, t(100));
    assert_eq!(next_wake(&m, t(100)), Some(SAFETY_NET + WAKE_MARGIN));
    // A notification's poll pushes the safety net back.
    update(&mut m, Event::Changed { assertions: true }, t(120));
    assert_eq!(next_wake(&m, t(121)), Some(secs(29) + WAKE_MARGIN));
}

#[test]
fn a_timed_session_wakes_on_each_minute_of_its_countdown() {
    let mut m = started("", None);
    run(
        &mut m,
        Event::Command(Cmd::StartFor(Some(secs(15 * 60)))),
        t(0),
    );
    // 15:00 left shows 15m until 14:00 left.
    assert_eq!(next_wake(&m, t(0)), Some(secs(60) + WAKE_MARGIN));
    // 14:59.5 left shows 15m until 0.5 s from now.
    let now = Now {
        cont: Duration::from_millis(500),
        awake: Duration::from_millis(500),
        ..t(0)
    };
    assert_eq!(
        next_wake(&m, now),
        Some(Duration::from_millis(59_500) + WAKE_MARGIN)
    );
    // The last seconds: the deadline itself.
    assert_eq!(next_wake(&m, t(15 * 60 - 20)), Some(secs(20) + WAKE_MARGIN));
    // Untimed: nothing to wait for.
    run(&mut m, Event::Command(Cmd::ChangeTime(None)), t(5));
    assert_eq!(next_wake(&m, t(5)), None);
}

#[test]
fn retries_grace_and_ignore_ends_set_the_timer() {
    // A failed local assertion retries after RETRY.
    let mut m = started("", None);
    update(&mut m, Event::LeftClick, t(0));
    let e = LocalError {
        kind: Kind::IdleSystemSleep,
        code: None,
    };
    update(&mut m, Event::LocalDone(Err(e)), t(1));
    assert_eq!(next_wake(&m, t(1)), Some(RETRY + WAKE_MARGIN));
    // A releasing program is dropped just after its grace.
    let mut m = started(WATCH, Some(Verdict::Current));
    claude_watched(&mut m, t(0));
    let e = polled(&m, vec![]);
    run(&mut m, e, t(4));
    let wake = next_wake(&m, t(4)).expect("grace");
    assert_eq!(wake, secs(6) + Duration::from_millis(1) + WAKE_MARGIN);
    // A timed ignore ends at its wall time.
    let mut m = started(WATCH, Some(Verdict::Current));
    update(&mut m, Event::Tick, t(0));
    m.config.ignore.push(IgnoreRule {
        name: None,
        program: cmd_key("make"),
        until: Until::At(i64::try_from(BASE).unwrap() + 3),
    });
    assert_eq!(next_wake(&m, t(0)), Some(secs(3) + WAKE_MARGIN));
}

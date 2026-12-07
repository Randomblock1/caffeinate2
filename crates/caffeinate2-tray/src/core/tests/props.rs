//! Property tests R-I1-R-I12: random sequences of 1 to 199 events against a simulated shell that
//! answers the reducer's effects late, wrongly or not at all, on a clock that jumps for sleep.
//! Every invariant is checked after every step.

use std::collections::BTreeMap;
use std::time::Duration;

use libcaff::Kind;
use proptest::prelude::*;

use super::*;
use caffeinate2_core::settings::Opt;
use caffeinate2_ipc::client::{ClientError, EndReason, HoldEvent, InstallError};

const CONFIGS: [&str; 8] = [
    "",
    "[options]\nlid_closed = true\n",
    "[watch]\nenabled = true\n",
    "[options]\nlid_closed = true\n[watch]\nenabled = true\n",
    "[options]\nlid_closed = true\nplugged_in_only = true\nscreen_on = true\n\
     [watch]\nenabled = true\n[lid_closed]\nresume = true\n",
    "[options\n",
    "[watch]\nenabled = true\n[lid_closed]\nbattery_floor = 0\nfoo = 1\n",
    "[options]\nlid_closed = true\nclick_stops_programs = true\n[watch]\nenabled = true\n",
];
const PROGRAMS: [(&str, Option<&str>, i32); 3] = [
    ("claude", None, 500),
    ("Google Chrome", Some("com.google.Chrome"), 300),
    ("make", None, 700),
];
const KINDS: [Kind; 4] = [
    Kind::IdleSystemSleep,
    Kind::IdleDisplaySleep,
    Kind::SystemSleep,
    Kind::UserActive,
];
const VERDICTS: [Verdict; 7] = [
    Verdict::NotInstalled,
    Verdict::NotRunning,
    Verdict::NotAdmin,
    Verdict::Incompatible,
    Verdict::Stale,
    Verdict::Current,
    Verdict::Unknown,
];

#[derive(Debug, Clone, Copy)]
enum Action {
    /// Advance all clocks by this many seconds, then tick.
    Tick(u8),
    /// `WillSleep`; or, while asleep, this many tens of seconds pass on the clocks that count
    /// sleep, then `DidWake`. Events in between are a dark wake.
    Sleep(u16),
    /// Move the wall clock (a clock change).
    WallJump(i16),
    Poll {
        present: u8,
        kinds: u8,
        sys: u8,
    },
    Config(u8),
    Click,
    Cmd(u8, u8),
    /// Answer one pending effect with the given outcome.
    Answer(u8, u8),
    /// An unsolicited client event from one answered guard.
    HoldEvent(u8, u8),
    /// An event from a replaced guard the shell still holds.
    OldGuard(u8, u8),
    /// The lid's notification: bit 0 closed, bit 1 causes sleep.
    Lid(u8),
    /// A power, thermal or (true) assertion notification.
    Changed(bool),
    /// The menu opens, or closes when open.
    Menu,
    Quit,
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        6 => (0u8..=30).prop_map(Action::Tick),
        2 => (1u16..=400).prop_map(Action::Sleep),
        1 => any::<i16>().prop_map(Action::WallJump),
        4 => (any::<u8>(), any::<u8>(), any::<u8>()).prop_map(|(present, kinds, sys)| Action::Poll { present, kinds, sys }),
        1 => any::<u8>().prop_map(Action::Config),
        2 => Just(Action::Click),
        5 => (any::<u8>(), any::<u8>()).prop_map(|(c, p)| Action::Cmd(c, p)),
        8 => (any::<u8>(), any::<u8>()).prop_map(|(i, o)| Action::Answer(i, o)),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(i, o)| Action::HoldEvent(i, o)),
        2 => (any::<u8>(), any::<u8>()).prop_map(|(i, o)| Action::OldGuard(i, o)),
        2 => any::<u8>().prop_map(Action::Lid),
        2 => any::<bool>().prop_map(Action::Changed),
        2 => Just(Action::Menu),
        1 => Just(Action::Quit),
    ]
}

#[derive(Debug, Clone)]
enum Pending {
    Local(KindSet),
    Open(HoldKey),
    Probe,
    Install,
    Save,
    Login,
}

/// The guards the shell holds for one key.
#[derive(Debug, Default)]
struct Guards {
    /// The newest guard: `Some(false)` while its open is unanswered, `Some(true)` once answered.
    current: Option<bool>,
    /// A replaced guard, dropped at the newest one's first event or by `HoldClose`.
    old: bool,
}

struct Sim {
    m: Model,
    shell: BTreeMap<HoldKey, Guards>,
    now: Now,
    pending: Vec<Pending>,
    /// Awake time of the last failed open not yet followed by an `Active` or a retry click.
    last_fail: Option<Duration>,
    /// A latching ending happened and no lid-closed user command followed.
    latched: bool,
    asleep: bool,
}

fn key_of(i: u8) -> ProgramKey {
    let (name, id, _) = PROGRAMS[usize::from(i) % PROGRAMS.len()];
    id.map_or_else(|| ProgramKey::cmd(name), ProgramKey::app)
}

fn command(c: u8, p: u8, now: Now) -> Cmd {
    let mins = Duration::from_secs(u64::from(p) * 60 + 1);
    let later = now.wall + Duration::from_secs(u64::from(p) * 100);
    match c % 17 {
        0 => Cmd::StartFor((!p.is_multiple_of(3)).then_some(mins)),
        1 => Cmd::StartUntil(later),
        2 => Cmd::Stop,
        3 => Cmd::ChangeTime((!p.is_multiple_of(3)).then_some(mins)),
        4 => Cmd::ChangeUntil(later),
        5 => Cmd::CustomEntered(
            ["45m", "1h30m", "45", "2h", "until 5"][usize::from(p) % 5].to_owned(),
        ),
        6 => Cmd::SetOption(Opt::ALL[usize::from(p) % Opt::ALL.len()], p & 8 != 0),
        7 => Cmd::SetWatch(p & 1 != 0),
        8 => {
            let choice = [
                IgnoreFor::ThisTime,
                IgnoreFor::For(Duration::from_secs(3600)),
                IgnoreFor::For(Duration::from_secs(60)),
                IgnoreFor::Always,
            ][usize::from(p / 3) % 4];
            Cmd::Ignore(key_of(p), choice)
        }
        9 => Cmd::Unignore(key_of(p)),
        10 => Cmd::InstallHelper,
        11 => Cmd::RetryHelper,
        12 => Cmd::ResumeLidClosed,
        13 => Cmd::DismissError(ErrorKind::ConfigWrite),
        14 => Cmd::SetLoginItem(p & 1 != 0),
        15 => Cmd::OpenCustom,
        _ => Cmd::OpenSettingsFile,
    }
}

fn hold_answer(key: HoldKey, o: u8) -> Event {
    let u = match o % 10 {
        0..=3 => HoldUpdate::Event(HoldEvent::Active),
        4 => HoldUpdate::Event(HoldEvent::Paused(Limit::Battery)),
        5 => HoldUpdate::OpenFailed(ClientError::Refused {
            code: 3,
            name: "battery".to_owned(),
        }),
        6 => HoldUpdate::OpenFailed(ClientError::Refused {
            code: 4,
            name: "thermal".to_owned(),
        }),
        7 => HoldUpdate::OpenFailed(ClientError::NotRunning),
        8 => HoldUpdate::OpenFailed(ClientError::Timeout),
        _ => HoldUpdate::Event(HoldEvent::Ended(EndReason::HelperGone)),
    };
    Event::Hold(key, u)
}

fn live_event(key: HoldKey, o: u8) -> Event {
    let e = match o % 11 {
        0 | 1 => HoldEvent::Active,
        2 => HoldEvent::Paused(Limit::Battery),
        3 => HoldEvent::Paused(Limit::Thermal),
        4 => HoldEvent::Reconnecting,
        5 => HoldEvent::Ended(EndReason::Deadline),
        6 => HoldEvent::Ended(EndReason::Battery),
        7 => HoldEvent::Ended(EndReason::Thermal),
        8 => HoldEvent::Ended(EndReason::Override),
        9 => HoldEvent::Ended(EndReason::Error("set-failed".to_owned())),
        _ => HoldEvent::Ended(EndReason::HelperGone),
    };
    Event::Hold(key, HoldUpdate::Event(e))
}

/// The guard is gone after this update.
fn ends(u: &HoldUpdate) -> bool {
    matches!(
        u,
        HoldUpdate::OpenFailed(_) | HoldUpdate::Event(HoldEvent::Ended(_) | HoldEvent::Refused(_))
    )
}

fn answer(p: Pending, o: u8) -> Event {
    match p {
        Pending::Local(want) => {
            if o.is_multiple_of(4) {
                let kind = want.first().copied().unwrap_or(Kind::IdleSystemSleep);
                Event::LocalDone(Err(LocalError {
                    kind,
                    code: Some(libcaff::IoReturn::new(-536_870_207)),
                }))
            } else {
                Event::LocalDone(Ok(want))
            }
        }
        Pending::Open(key) => hold_answer(key, o),
        Pending::Probe => Event::HelperProbed(VERDICTS[usize::from(o) % VERDICTS.len()]),
        Pending::Install => Event::InstallDone(match o % 3 {
            0 => Ok(()),
            1 => Err(InstallError::Cancelled),
            _ => Err(InstallError::Failed {
                status: 1,
                message: "failed".to_owned(),
            }),
        }),
        Pending::Save => Event::SaveDone(match o % 3 {
            0 | 1 => Ok(()),
            _ => Err(SaveError::Io(std::io::Error::other("disk full"))),
        }),
        Pending::Login => Event::LoginItemDone {
            present: o & 2 != 0,
            error: (!o.is_multiple_of(2)).then(|| "no".to_owned()),
        },
    }
}

/// A lid-closed user command: the only events that clear the latch.
fn clears_latch(e: &Event, before: &Model) -> bool {
    let starts = before.session.is_none() && before.config.options.lid_closed;
    match e {
        Event::Command(
            Cmd::ResumeLidClosed | Cmd::SetWatch(true) | Cmd::SetOption(Opt::LidClosed, true),
        ) => true,
        Event::LeftClick
        | Event::Command(
            Cmd::StartFor(_)
            | Cmd::StartUntil(_)
            | Cmd::ChangeTime(_)
            | Cmd::ChangeUntil(_)
            | Cmd::CustomEntered(_),
        ) => starts,
        _ => false,
    }
}

impl Sim {
    fn new(config: u8) -> Sim {
        let mut m = Model::default();
        let now = t(0);
        let fx = update(
            &mut m,
            Event::Started {
                config: cfg(CONFIGS[usize::from(config) % CONFIGS.len()]),
                login_item: false,
                show_login_item: true,
                sys: System::default(),
                settings_path: "/tmp/config.toml".into(),
                zone: jiff::tz::TimeZone::UTC,
                clock12: false,
            },
            now,
        );
        let mut sim = Sim {
            m,
            shell: BTreeMap::new(),
            now,
            pending: Vec::new(),
            last_fail: None,
            latched: false,
            asleep: false,
        };
        sim.record(&fx);
        sim
    }

    fn advance(&mut self, awake: u64, cont: u64) {
        self.now.awake += Duration::from_secs(awake);
        self.now.cont += Duration::from_secs(cont);
        self.now.wall = self.now.wall + Duration::from_secs(cont);
    }

    fn record(&mut self, fx: &[Effect]) {
        for e in fx {
            let p = match e {
                Effect::SetLocal { want, .. } => Pending::Local(want.clone()),
                Effect::HoldOpen { key, .. } => {
                    // An unanswered open is abandoned: its answer never comes. An answered guard
                    // lives on as the old one.
                    self.pending
                        .retain(|p| !matches!(p, Pending::Open(k) if k == key));
                    let g = self.shell.entry(key.clone()).or_default();
                    g.old |= g.current == Some(true);
                    g.current = Some(false);
                    Pending::Open(key.clone())
                }
                Effect::HoldClose { key } => {
                    self.pending
                        .retain(|p| !matches!(p, Pending::Open(k) if k == key));
                    self.shell.remove(key);
                    continue;
                }
                Effect::ProbeHelper => Pending::Probe,
                Effect::RunInstall => Pending::Install,
                Effect::SaveConfig(_) => Pending::Save,
                Effect::WriteLoginItem(_) => Pending::Login,
                _ => continue,
            };
            self.pending.push(p);
        }
    }

    fn event_for(&mut self, a: Action) -> Option<Event> {
        Some(match a {
            Action::Tick(s) => {
                self.advance(u64::from(s), u64::from(s));
                Event::Tick
            }
            Action::Sleep(tens) => {
                self.asleep = !self.asleep;
                if self.asleep {
                    Event::WillSleep
                } else {
                    self.advance(0, u64::from(tens) * 10);
                    Event::DidWake
                }
            }
            Action::WallJump(d) => {
                let by = Duration::from_secs(u64::from(d.unsigned_abs()));
                self.now.wall = if d < 0 {
                    Timestamp(self.now.wall.0.saturating_sub(by))
                } else {
                    self.now.wall + by
                };
                return None;
            }
            Action::Poll {
                present,
                kinds,
                sys,
            } => {
                let s = System {
                    sleep_disabled: sys & 1 != 0,
                    owned: sys & 2 != 0,
                    on_ac: sys & 4 != 0,
                    battery: (sys & 64 != 0).then_some(sys / 2),
                    thermal: (sys & 128 != 0).then_some(ThermalLevel::Heavy),
                    lid_closed: sys & 8 != 0,
                    clamshell_causes_sleep: sys & 16 != 0,
                    full_wake: sys & 32 != 0,
                };
                let holders: Vec<(Attribution, Kind)> = PROGRAMS
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| present & (1 << i) != 0)
                    .map(|(i, (name, id, pid))| {
                        (
                            holder(name, *id, *pid),
                            KINDS[usize::from(kinds >> (2 * i)) % KINDS.len()],
                        )
                    })
                    .collect();
                let holders =
                    (self.m.config.watch.enabled || present & 128 != 0).then_some(holders);
                Event::Polled { sys: s, holders }
            }
            Action::Config(i) => Event::ConfigChanged(cfg(CONFIGS[usize::from(i) % CONFIGS.len()])),
            Action::Click => Event::LeftClick,
            Action::Cmd(c, p) => Event::Command(command(c, p, self.now)),
            Action::Answer(i, o) => {
                if self.pending.is_empty() {
                    return None;
                }
                let p = self.pending.remove(usize::from(i) % self.pending.len());
                let event = answer(p, o);
                if let Event::Hold(key, u) = &event {
                    // The new hold's first event drops the old guard.
                    let guards = self.shell.entry(key.clone()).or_default();
                    guards.old = false;
                    guards.current = (!ends(u)).then_some(true);
                }
                event
            }
            Action::HoldEvent(i, o) => self.guard_event(i, o, false)?,
            Action::OldGuard(i, o) => self.guard_event(i, o, true)?,
            Action::Lid(bits) => Event::Lid {
                closed: bits & 1 != 0,
                causes_sleep: bits & 2 != 0,
            },
            Action::Changed(assertions) => Event::Changed { assertions },
            Action::Menu if self.m.menu_open => Event::MenuClosed,
            Action::Menu => Event::MenuOpened,
            Action::Quit => Event::Quit,
        })
    }

    /// A client event from an answered guard, or from a replaced one (`old`), of the key chosen
    /// by `pick`; an ending removes that guard.
    fn guard_event(&mut self, pick: u8, outcome: u8, old: bool) -> Option<Event> {
        let from = |guards: &Guards| {
            if old {
                guards.old
            } else {
                guards.current == Some(true)
            }
        };
        let keys: Vec<HoldKey> = self
            .shell
            .iter()
            .filter(|(_, guards)| from(guards))
            .map(|(key, _)| key.clone())
            .collect();
        let key = keys.get(usize::from(pick) % keys.len().max(1))?.clone();
        let event = live_event(key.clone(), outcome);
        if let Event::Hold(_, change) = &event
            && ends(change)
            && let Some(guards) = self.shell.get_mut(&key)
        {
            if old {
                guards.old = false;
            } else {
                guards.current = None;
            }
        }
        Some(event)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one block per invariant, R-I1 to R-I11 in order"
    )]
    fn step(&mut self, e: Event) -> Result<(), TestCaseError> {
        let before = self.m.clone();
        let label = format!("{e:?}");
        // Turning Lid-Closed Mode or App Watcher on with no usable helper installs it at once.
        let install_cmd = matches!(
            e,
            Event::Command(
                Cmd::InstallHelper | Cmd::SetOption(Opt::LidClosed, true) | Cmd::SetWatch(true)
            )
        );
        let quit = matches!(e, Event::Quit | Event::Command(Cmd::Quit));
        let stop = matches!(e, Event::LeftClick | Event::Command(Cmd::Stop));
        let click_stops =
            matches!(e, Event::LeftClick) && before.config.options.click_stops_programs;
        let blocked_ok = matches!(e, Event::ConfigChanged(Ok(_)));
        let clears = clears_latch(&e, &before);
        let (failed, latches, became_active) = match &e {
            Event::Hold(k, u) if before.holds.contains_key(k) => (
                matches!(
                    u,
                    HoldUpdate::OpenFailed(ClientError::NotRunning | ClientError::Timeout)
                        | HoldUpdate::Event(HoldEvent::Ended(EndReason::HelperGone))
                ),
                matches!(
                    u,
                    HoldUpdate::OpenFailed(ClientError::Refused { code: 3 | 4, .. })
                        | HoldUpdate::Event(HoldEvent::Ended(
                            EndReason::Battery
                                | EndReason::Thermal
                                | EndReason::Override
                                | EndReason::Error(_)
                        ))
                ),
                matches!(u, HoldUpdate::Event(HoldEvent::Active)),
            ),
            _ => (false, false, false),
        };
        let now = self.now;
        let fx = update(&mut self.m, e, now);
        let m = &self.m;
        let open_keys = opens(&fx);

        // R-I1, R-I2: every wanted hold that may open is held with the wanted spec, and no unwanted
        // hold is.
        let wanted = want(m, now);
        for (key, spec) in &wanted {
            if may_open(key, m, now) {
                prop_assert_eq!(
                    m.holds.get(key).map(|h| h.spec),
                    Some(*spec),
                    "R-I1 {:?} after {}",
                    key,
                    label
                );
            }
        }
        for key in m.holds.keys() {
            prop_assert!(wanted.contains_key(key), "R-I2 {:?} after {}", key, label);
        }
        // R-I3: `RunInstall` only in the step of an Install Helper command, or of turning on what
        // needs the helper.
        if fx.contains(&Effect::RunInstall) {
            prop_assert!(install_cmd, "R-I3 after {}", label);
        }
        // R-I5: an open after a failed one waits `RETRY`, unless an `Active`, a Retry Helper or a
        // successful install came between.
        if became_active
            || matches!(
                label.as_str(),
                "Command(RetryHelper)" | "InstallDone(Ok(()))"
            )
        {
            self.last_fail = None;
        }
        if let Some(at) = self.last_fail
            && !open_keys.is_empty()
        {
            prop_assert!(
                now.awake >= at + RETRY,
                "R-I5 opened {:?} after {}",
                open_keys,
                label
            );
        }
        if failed {
            self.last_fail = Some(now.awake);
        }
        // R-I6: no save while writes are blocked.
        if has(&fx, |e| matches!(e, Effect::SaveConfig(_))) {
            prop_assert!(
                !m.writes_blocked && (!before.writes_blocked || blocked_ok),
                "R-I6 after {}",
                label
            );
        }
        // R-I7: Stop and the left click never change the ignore rules, nor This Time; only a
        // click with Click Also Stops Programs adds This Time for exactly the programs it held.
        if stop {
            prop_assert_eq!(&m.config.ignore, &before.config.ignore, "R-I7");
            let mut this_time = before.this_time.clone();
            if click_stops {
                this_time.extend(before.holds.keys().filter_map(|k| match k {
                    HoldKey::Program(p) => Some(p.clone()),
                    HoldKey::Session => None,
                }));
            }
            prop_assert_eq!(&m.this_time, &this_time, "R-I7");
        }
        // R-I8: Quit closes every hold, releases the local assertions and exits.
        if quit {
            for key in before.holds.keys() {
                prop_assert!(
                    fx.contains(&Effect::HoldClose { key: key.clone() }),
                    "R-I8 {:?}",
                    key
                );
            }
            prop_assert!(
                fx.contains(&Effect::SetLocal {
                    want: KindSet::new(),
                    details: String::new()
                }),
                "R-I8"
            );
            prop_assert!(fx.contains(&Effect::Exit), "R-I8");
        }
        // R-I9: the start guard; a program's hold opens only while the Mac is fully awake.
        if open_keys.iter().any(|k| matches!(k, HoldKey::Program(_))) {
            let s = m.sys;
            let active =
                before.holds.values().any(|h| h.state == HoldState::Active) || became_active;
            prop_assert!(
                s.full_wake
                    && (!s.lid_closed
                        || !s.clamshell_causes_sleep
                        || active
                        || (s.sleep_disabled && s.owned)),
                "R-I9 opened {:?} after {}",
                open_keys,
                label
            );
        }
        // R-I10: no open while latched, until a lid-closed user command.
        if clears {
            self.latched = false;
        }
        if latches {
            self.latched = true;
        }
        if self.latched {
            prop_assert!(
                open_keys.is_empty(),
                "R-I10 opened {:?} after {}",
                open_keys,
                label
            );
        }
        // R-I11: the header never says the Mac sleeps normally while sleep is disabled; and the
        // view never panics.
        let v = view(m, now);
        if m.sys.sleep_disabled {
            let h = header_of(&v);
            prop_assert!(
                h != "Mac sleeps normally" && h != "On battery: your Mac sleeps normally",
                "R-I11 {}",
                h
            );
        }

        // R-I12: the timer is never set to fire at once, comes at least every minute of a timed
        // session's countdown, and is off when nothing is waited for (zero idle wakeups).
        let wake = next_wake(m, now);
        prop_assert!(
            wake.is_none_or(|w| !w.is_zero()),
            "R-I12 zero after {}",
            label
        );
        if m.session.and_then(|s| s.deadline).is_some() {
            prop_assert!(
                wake.is_some_and(|w| w <= Duration::from_secs(61)),
                "R-I12 countdown {:?} after {}",
                wake,
                label
            );
        }
        let ahead = |t: Option<Duration>| t.is_some_and(|t| t > now.awake);
        let idle = m.session.and_then(|s| s.deadline).is_none()
            && !m.config.watch.enabled
            && !m.menu_open
            && m.programs.is_empty()
            && !ahead(m.hold_retry_at)
            && !ahead(m.probe_at)
            && !ahead(m.local.retry_at);
        if idle {
            prop_assert_eq!(wake, None, "R-I12 idle after {}", label);
        }

        self.record(&fx);
        // No guard the shell holds is missing from the model, which would leave it unclosed.
        self.shell.retain(|_, g| g.current.is_some() || g.old);
        for key in self.shell.keys() {
            prop_assert!(
                self.m.holds.contains_key(key),
                "orphaned guard {:?} after {}",
                key,
                label
            );
        }
        // R-I4: at most one install in flight.
        let installs = self
            .pending
            .iter()
            .filter(|p| matches!(p, Pending::Install))
            .count();
        prop_assert!(installs <= 1, "R-I4");
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn r_i1_to_r_i12_hold_after_every_step(config in any::<u8>(), actions in prop::collection::vec(action(), 1..200)) {
        let mut sim = Sim::new(config);
        for a in actions {
            if let Some(e) = sim.event_for(a) {
                sim.step(e)?;
            }
        }
    }
}

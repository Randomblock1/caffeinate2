//! The model check of the real `step` with `stateright`: a breadth-first search over an
//! abstracted state of the daemon and the world around it, with the write faults, the crash and
//! the read-back window, checking the invariants below in every state reached. Compiled only for
//! unit tests.
//!
//! The invariants; "quiescent" means nothing is pending after the ownership machine and telling:
//! - INV-1: in every quiescent state, sleep is not left disabled by us with no live hold, except
//!   in the grace period or while a failed clear waits for its retry.
//! - INV-1b: in every quiescent state, `want ∧ owned ⇒ real = On`.
//! - INV-2: `SetSleep(true)` only while the record is on disk, and the record on disk whenever
//!   the setting may be ours (a 1 of ours on, or still to land).
//! - INV-3: a setting the user made by hand is never undone, and ownership comes only from a
//!   record written over a confirmed 0, found at startup, or left by a failed removal. "By hand"
//!   includes a 1 typed while the only record on disk says `cleared` (a removal that failed after
//!   its stamp), and one typed after a reboot.
//! - INV-4: after an override, no `SetSleep(true)` until a hold that arrived later is granted.
//! - INV-5: in every quiescent state, no Active hold is low or hot.
//! - INV-6: every hold the daemon removes, other than with its connection, gets exactly one
//!   `Ended` and nothing after it; nothing is sent to a closed connection.
//! - INV-7: `Exit(0)` only when not owned; `Terminate` exits within its own chain, or the one
//!   that ends a read-back in flight; `Exit` is the last effect.
//! - INV-8: a restart from any crash state, with no reconnect and ticks past the grace period,
//!   ends not owned, with no record, and no 1 of ours on or still to land.
//! - INV-9: `Ended{override}` only after a read of 0 that followed a confirmed 1 cleared by hand.
//! - INV-10: `Sleep` only with the lid closed, no hold Active, no 1 of ours on or still to land,
//!   never in the `Terminate` chain, and (§4.1) never after a failed `SetSleep(true)` of this
//!   run that no confirmed one followed.
//! - INV-11 (§4.2): a hold paused for heat turns Active again only while the lid is open, or after
//!   the power source changed between AC and battery since the pause: never on time or a cool
//!   reading alone, so never in a dark wake in a bag or on an external display, and never on a
//!   lid read that failed.
//! - Telling: `State` active is never sent while a clear of ours has landed or may land.
//! - A due `next_tick` gives a tick that does something; otherwise the event loop spins.
//!
//! The world: the durable record (absent, `set` or `cleared`, and whether an earlier boot wrote
//! it) and setting, which a reboot keeps; a write still to land (a `SetSleep` that reported
//! `Err` and lands before the next write, as powerd applies writes in call order, or one being
//! read back); the lid (open, closed, or closed on an external display), which a read can fail to
//! see (`Lid::Unknown`, from a clamshell message's re-read or F7's read); power and thermal; and
//! the ghost facts the invariants need. Hand changes
//! of the setting come observed (with a read) and silent (seen by a later read). A `SetSleep`
//! whose value does not show at once leaves a read-back in flight, and every other input may
//! come before it ends: that window is new in this daemon.
//!
//! Each action is one input with its whole step chain, every fallible effect succeeding except
//! at most one, which gets one fault: an error, an error that applied anyway, a write that lands
//! late, or a crash right after it. Several faults still combine across inputs.
//!
//! An INV-8 counterexample names only the path to the down state; `MODEL_DEBUG=1` also prints
//! where each restart from it ended.

use std::collections::HashSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use stateright::{Model, Property};

use super::ownership::{Disabling, Real, SleepOwnership};
use super::record::Record;
use super::registry::{HoldState, Told};
use super::step::{Config, ConnId, Effect, Event, Lid, Mono, Now, Op, Power, State};
use caffeinate2_ipc::proto::{End, HoldId, HoldSpec, Limit, Message, Request};
use caffeinate2_sys::paths::Instance;
use caffeinate2_sys::system::{self, ThermalLevel};

pub(super) type StepFn = fn(State, Event, Now) -> (State, Vec<Effect>, Option<Mono>);

const CODE: u32 = 0xe000_02c1;
const MAX_CONNS: usize = 2;
/// Holds per connection, by client id 1 and 2.
const HOLD_IDS: [HoldId; 2] = [1, 2];
const MAX_HOLDS: usize = 3;

/// 80% on AC, 14% on battery, and a failed read.
const POWERS: [Result<system::Power, u32>; 3] = [
    Ok(system::Power {
        battery_percent: Some(80),
        on_ac: true,
    }),
    Ok(system::Power {
        battery_percent: Some(14),
        on_ac: false,
    }),
    Err(CODE),
];
const TICKS: [u64; 3] = [1, 5, 60];

/// The specs an `Acquire` asks for: the default, `resume`, and a 20 s deadline with no limits.
fn spec(variant: u8) -> HoldSpec {
    match variant {
        0 => HoldSpec::default(),
        1 => HoldSpec {
            resume: true,
            ..HoldSpec::default()
        },
        _ => HoldSpec {
            deadline: Some(20),
            floor: 0,
            thermal: false,
            ..HoldSpec::default()
        },
    }
}
const VARIANTS: u8 = 3;

/// The daemon and the world around it.
#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts of the model, each checked on its own"
)]
pub(super) struct World {
    /// `None` while the daemon is down, after a crash or an exit.
    s: Option<State>,
    /// The clock, in seconds.
    t: u64,
    record: RecordAt,
    /// The record was written in an earlier boot.
    record_old: bool,
    setting: bool,
    /// A `SetSleep` of ours still to land: one that reported `Err`, or one being read back.
    late: Option<bool>,
    /// Ghost: the setting is 1 because we wrote it.
    ours: bool,
    /// Ghost: the setting is 1 because the user typed it while no record was on disk.
    hand: bool,
    /// Ghost: the setting is 0 because the user cleared it by hand.
    hand_clear: bool,
    /// Ghost (INV-4): an override happened and no hold was granted since.
    yielded: bool,
    /// Ghost (INV-3): the last `WriteRecord` was emitted while the setting was 0.
    wrote_on_off: bool,
    /// Ghost (§4.1): the last `SetSleep(true)` of this run failed (it reported `Err`, or its
    /// read-back did not show it).
    set_failed: bool,
    power: usize,
    thermal: ThermalLevel,
    lid: LidAt,
    /// Ghost (INV-11): the AC state of the last power reading the daemon saw, `None` after a
    /// failed one or none.
    seen_ac: Option<bool>,
    /// Ghost (INV-11): when a reading the daemon saw last differed from the one before it in AC.
    ac_flip: Option<u64>,
    next_conn: u64,
    violation: Option<String>,
    /// `key` of this world, once it is reached; what `Eq` and `Hash` compare.
    key: Vec<u8>,
}

impl World {
    fn now(&self) -> Now {
        Now {
            mono: Mono(Duration::from_secs(self.t)),
            wall: 1_763_781_600 + self.t,
        }
    }

    fn lid(&self) -> Lid {
        match self.lid {
            LidAt::Open => Lid::Open,
            LidAt::Closed => Lid::Closed { causes_sleep: true },
            LidAt::Display => Lid::Closed {
                causes_sleep: false,
            },
        }
    }

    /// What a startup reads in the record.
    fn record_seen(&self) -> Record {
        match self.record {
            RecordAt::Absent => Record::Absent,
            RecordAt::Set => Record::Set {
                this_boot: !self.record_old,
            },
            RecordAt::Cleared => Record::Cleared,
        }
    }

    /// A `SetSleep` is being read back.
    fn reading_back(&self) -> bool {
        self.s.as_ref().is_some_and(State::writing)
    }
}

/// The record on disk in the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum RecordAt {
    Absent,
    Set,
    /// Stamped `cleared` by a removal whose unlink failed.
    Cleared,
}

/// The lid in the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum LidAt {
    Open,
    /// Closed, and closing it sleeps the Mac.
    Closed,
    /// Closed on an external display, which keeps the Mac awake (and may dark-wake).
    Display,
}

impl fmt::Debug for World {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("World");
        d.field("t", &self.t)
            .field("record", &self.record)
            .field("record_old", &self.record_old)
            .field("setting", &self.setting)
            .field("late", &self.late)
            .field("lid", &self.lid)
            .field("power", &self.power)
            .field("thermal", &self.thermal);
        if let Some(v) = &self.violation {
            d.field("violation", v);
        }
        match &self.s {
            Some(s) => d
                .field("own", &s.own.own)
                .field("real", &s.own.real)
                .field("pending", &s.pending)
                .field("conns", &s.reg.conns.len())
                .field("holds", &s.reg.hold_count()),
            None => d.field("daemon", &"down"),
        };
        d.finish_non_exhaustive()
    }
}

impl PartialEq for World {
    fn eq(&self, other: &World) -> bool {
        self.key == other.key
    }
}

impl Eq for World {}

impl Hash for World {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.key.hash(h);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Input {
    Start {
        read_ok: bool,
    },
    Accept,
    Acquire(ConnId, HoldId, u8),
    /// An `Update` to no limits and no resume: a paused hold ends, an Active one stays.
    Update(ConnId, HoldId),
    Release(ConnId, HoldId),
    BadFrame(ConnId),
    Eof(ConnId),
    Hand {
        v: bool,
        observed: bool,
    },
    Power(usize),
    Thermal(ThermalLevel),
    Tick(u64),
    /// To `step`'s `next_tick`.
    TickNext,
    Lid(LidAt),
    /// A clamshell message whose re-read failed: the daemon sees `Lid::Unknown`, whatever the
    /// lid is.
    LidUnread,
    Terminate,
    Crash,
    /// While down: the Mac restarts. The setting and the record stay; a write in flight is lost.
    Reboot,
    LateLands,
    /// The read-back in flight ends.
    ReadbackEnds,
}

/// Which fallible effect a fault hits: the first of its kind in the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Kind {
    Read,
    WriteRecord,
    Set(bool),
    RemoveRecord,
    ReadPower,
    ReadLid,
    Sleep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Fault {
    Err,
    /// `Err` reported, but the record was written or removed anyway.
    Applied,
    /// `Err` reported, and the write lands later.
    ErrLate,
    /// The write reports `Ok` but does not show yet: a read-back is in flight.
    Late,
    /// The daemon crashes right after the effect.
    Crash,
    /// `RemoveRecord` reports `Err`: the unlink failed after the `cleared` stamp landed.
    Stamped,
}

const fn kind(op: Op) -> Kind {
    match op {
        Op::ReadSetting => Kind::Read,
        Op::WriteRecord => Kind::WriteRecord,
        Op::SetSleep(v) => Kind::Set(v),
        Op::RemoveRecord => Kind::RemoveRecord,
        Op::ReadPower => Kind::ReadPower,
        Op::Sleep => Kind::Sleep,
        Op::ReadLid => Kind::ReadLid,
    }
}

const fn faults(k: Kind) -> &'static [Fault] {
    match k {
        Kind::Read | Kind::ReadPower | Kind::ReadLid | Kind::Sleep => &[Fault::Err],
        Kind::WriteRecord => &[Fault::Err, Fault::Applied, Fault::Crash],
        Kind::RemoveRecord => &[Fault::Err, Fault::Stamped, Fault::Applied, Fault::Crash],
        Kind::Set(_) => &[Fault::Err, Fault::ErrLate, Fault::Late, Fault::Crash],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Action {
    input: Input,
    fault: Option<(Kind, Fault)>,
}

/// One chain's walk: its fault, whether it was used, and the kinds it met.
struct Cx {
    fault: Option<(Kind, Fault)>,
    used: bool,
    kinds: Vec<Kind>,
    terminated: bool,
    /// The connection the input ends silently (its holds go without `Ended`).
    gone: Option<ConnId>,
}

/// What `step` saw before an event, for the per-step checks.
struct Before {
    owned: bool,
    real: Real,
    holds: Vec<(ConnId, HoldId)>,
    conns: Vec<ConnId>,
    /// The holds paused for heat, and since when (INV-11).
    hot: Vec<(ConnId, HoldId, Mono)>,
}

pub(super) struct Daemon {
    step: StepFn,
    inst: Instance,
    /// Down states whose restart already converged (INV-8).
    converged: Arc<Mutex<HashSet<Vec<u8>>>>,
}

impl Daemon {
    pub(super) fn new(step: StepFn) -> Daemon {
        Daemon {
            step,
            inst: Instance::dev(Path::new("/tmp/caffeinate2-model")),
            converged: Arc::default(),
        }
    }

    fn fresh(&self) -> State {
        State::new(Config::default(), &self.inst)
    }

    /// Every input the world allows now.
    fn inputs(w: &World) -> Vec<Input> {
        let mut v = Vec::new();
        if w.late.is_some() {
            v.push(Input::LateLands);
        }
        let Some(s) = &w.s else {
            v.push(Input::Start { read_ok: true });
            v.push(Input::Start { read_ok: false });
            if w.record != RecordAt::Absent && !w.record_old {
                v.push(Input::Reboot);
            }
            v.push(Input::Hand {
                v: !w.setting,
                observed: false,
            });
            return v;
        };
        if s.writing() {
            v.push(Input::ReadbackEnds);
        }
        if s.reg.conns.len() < MAX_CONNS && !s.stopping {
            v.push(Input::Accept);
        }
        let holds = s.reg.hold_count();
        for (&c, conn) in &s.reg.conns {
            if let Some(&free) = HOLD_IDS.iter().find(|h| !conn.holds.contains_key(h))
                && holds < MAX_HOLDS
            {
                v.extend((0..VARIANTS).map(|i| Input::Acquire(c, free, i)));
            }
            for &h in conn.holds.keys() {
                v.push(Input::Update(c, h));
                v.push(Input::Release(c, h));
            }
            v.push(Input::BadFrame(c));
            v.push(Input::Eof(c));
        }
        for observed in [true, false] {
            v.push(Input::Hand {
                v: !w.setting,
                observed,
            });
        }
        v.extend(
            (0..POWERS.len())
                .filter(|&i| i != w.power)
                .map(Input::Power),
        );
        v.push(Input::Thermal(if w.thermal == ThermalLevel::Nominal {
            ThermalLevel::Sleeping
        } else {
            ThermalLevel::Nominal
        }));
        v.extend(TICKS.map(Input::Tick));
        v.push(Input::TickNext);
        v.extend(
            [LidAt::Open, LidAt::Closed, LidAt::Display]
                .into_iter()
                .filter(|&l| l != w.lid)
                .map(Input::Lid),
        );
        if s.lid.lid != Lid::Unknown {
            v.push(Input::LidUnread);
        }
        v.push(Input::Terminate);
        v.push(Input::Crash);
        v
    }

    /// `input` with `fault`, and what its chain met.
    #[expect(clippy::too_many_lines, reason = "one arm per input, each short")]
    fn apply(&self, w: &World, input: Input, fault: Option<(Kind, Fault)>) -> (World, Cx) {
        let mut w = w.clone();
        let mut cx = Cx {
            fault,
            used: false,
            kinds: Vec::new(),
            terminated: false,
            gone: None,
        };
        match input {
            Input::Start { read_ok } => {
                w.s = Some(self.fresh());
                w.set_failed = false;
                let real = if read_ok { Ok(w.setting) } else { Err(CODE) };
                let e = Event::Startup {
                    record: w.record_seen(),
                    real,
                    power: POWERS[w.power],
                    thermal: w.thermal,
                    lid: w.lid(),
                    writable: true,
                };
                self.deliver(&mut w, e, &mut cx);
            }
            Input::Accept => {
                let conn = ConnId(w.next_conn);
                w.next_conn += 1;
                let e = Event::Accept {
                    conn,
                    uid: 501,
                    client_pid: 4242,
                    admitted: true,
                };
                self.deliver(&mut w, e, &mut cx);
            }
            Input::Acquire(conn, hold, i) => {
                let r = Request::Acquire {
                    hold,
                    spec: spec(i),
                };
                // Rule 2: a fresh read first, unless a write is being read back.
                if !w.reading_back() {
                    let read = if Daemon::faulted(&mut cx, Kind::Read) == Some(Fault::Err) {
                        Err(CODE)
                    } else {
                        Ok(w.setting)
                    };
                    self.deliver(&mut w, Event::Observed(read), &mut cx);
                }
                self.request(&mut w, conn, r, &mut cx);
            }
            Input::Update(conn, hold) => {
                let spec = HoldSpec {
                    floor: 0,
                    thermal: false,
                    ..HoldSpec::default()
                };
                self.request(&mut w, conn, Request::Update { hold, spec }, &mut cx);
            }
            Input::Release(conn, hold) => {
                self.request(&mut w, conn, Request::Release { hold }, &mut cx);
            }
            Input::BadFrame(conn) => {
                cx.gone = Some(conn);
                let e = Event::BadFrame {
                    conn,
                    why: "model".to_owned(),
                };
                self.deliver(&mut w, e, &mut cx);
            }
            Input::Eof(conn) => {
                cx.gone = Some(conn);
                self.deliver(&mut w, Event::Eof(conn), &mut cx);
            }
            Input::Hand { v, observed } => {
                Daemon::write_hand(&mut w, v);
                if observed && w.s.is_some() {
                    self.deliver(&mut w, Event::Observed(Ok(v)), &mut cx);
                }
            }
            Input::Power(i) => {
                w.power = i;
                self.deliver(&mut w, Event::Power(POWERS[i]), &mut cx);
            }
            Input::Thermal(t) => {
                w.thermal = t;
                self.deliver(&mut w, Event::Thermal(t), &mut cx);
            }
            Input::Tick(d) => {
                w.t += d;
                self.deliver(&mut w, Event::Tick, &mut cx);
            }
            Input::TickNext => {
                let now = w.now().mono;
                if let Some(at) = self.next_tick(&w).filter(|&at| at > now) {
                    w.t += at.since(now).as_secs().max(1);
                    self.deliver(&mut w, Event::Tick, &mut cx);
                }
            }
            Input::Lid(at) => {
                w.lid = at;
                let lid = w.lid();
                self.deliver(&mut w, Event::LidChanged(lid), &mut cx);
            }
            Input::LidUnread => {
                self.deliver(&mut w, Event::LidChanged(Lid::Unknown), &mut cx);
            }
            Input::Terminate => {
                cx.terminated = true;
                self.deliver(&mut w, Event::Terminate, &mut cx);
                if w.s.as_ref().is_some_and(|s| !s.writing()) {
                    violate(&mut w, "INV-7", "no Exit in the Terminate chain");
                }
            }
            Input::Crash => w.s = None,
            Input::Reboot => {
                w.late = None;
                w.record_old = true;
                check_durable(&mut w);
            }
            Input::LateLands => {
                if let Some(v) = w.late.take() {
                    Daemon::write_ours(&mut w, v);
                }
            }
            Input::ReadbackEnds => {
                let Some(Op::SetSleep(v)) = w.s.as_ref().and_then(|s| s.pending) else {
                    return (w, cx);
                };
                let result = if w.setting == v { Ok(()) } else { Err(CODE) };
                if v {
                    w.set_failed = result.is_err();
                }
                let stopping = w.s.as_ref().is_some_and(|s| s.stopping);
                cx.terminated = stopping;
                self.deliver(
                    &mut w,
                    Event::Done {
                        op: Op::SetSleep(v),
                        result,
                    },
                    &mut cx,
                );
                if stopping && w.s.as_ref().is_some_and(|s| !s.writing()) {
                    violate(&mut w, "INV-7", "no Exit after the read-back of a stop");
                }
            }
        }
        (w, cx)
    }

    fn request(&self, w: &mut World, conn: ConnId, r: Request, cx: &mut Cx) {
        if w.s
            .as_ref()
            .is_some_and(|s| s.reg.conns.contains_key(&conn))
        {
            let e = Event::Requests {
                conn,
                requests: vec![r],
                client_name: "model".to_owned(),
            };
            self.deliver(w, e, cx);
        }
    }

    fn next_tick(&self, w: &World) -> Option<Mono> {
        let s = w.s.clone()?;
        // A step that changes nothing but returns `next_tick`: an observed read of the current
        // value is one, outside of the machine's own reads.
        let (_, _, next) = (self.step)(s, Event::Thermal(w.thermal), w.now());
        next
    }

    /// The fault for the first effect of `k`, once.
    fn faulted(cx: &mut Cx, k: Kind) -> Option<Fault> {
        cx.kinds.push(k);
        match cx.fault {
            Some((fk, f)) if fk == k && !cx.used => {
                cx.used = true;
                Some(f)
            }
            _ => None,
        }
    }

    /// One `step` and its chain: every fallible result is the next event, except a read-back
    /// left in flight.
    fn deliver(&self, w: &mut World, first: Event, cx: &mut Cx) {
        let mut next = Some(first);
        while let Some(e) = next.take() {
            if w.violation.is_some() {
                return;
            }
            let Some(s) = w.s.take() else {
                return;
            };
            let before = Before {
                owned: s.own.owned(),
                real: s.own.real,
                holds: s.reg.holds().map(|(c, h, _)| (c, h)).collect(),
                conns: s.reg.conns.keys().copied().collect(),
                hot: s
                    .reg
                    .holds()
                    .filter_map(|(c, id, h)| match h.state {
                        HoldState::Paused {
                            reason: Limit::Thermal,
                            since,
                        } => Some((c, id, since)),
                        _ => None,
                    })
                    .collect(),
            };
            Daemon::see_power(w, &e);
            let pending = s.pending;
            let stepped =
                std::panic::catch_unwind(AssertUnwindSafe(|| (self.step)(s, e.clone(), w.now())));
            let Ok((s, fx, tick)) = stepped else {
                let why = format!("step panicked on {e:?} with {pending:?} pending");
                return violate(w, "contract", why);
            };
            w.s = Some(s);
            Daemon::check_step(w, &before, &e, &fx, cx);
            Daemon::check_resume(w, &before);
            if w.violation.is_some() {
                return;
            }
            for effect in &fx {
                if let Effect::Exit(_) = effect {
                    w.s = None;
                    return;
                }
                if let Some(op) = effect.op() {
                    next = Daemon::execute(w, op, cx);
                    if w.s.is_none() || w.violation.is_some() {
                        return;
                    }
                }
            }
            if next.is_none() {
                self.check_quiescent(w, tick);
            }
        }
    }

    /// Runs one fallible effect on the world; what the event loop feeds back, if anything now.
    fn execute(w: &mut World, op: Op, cx: &mut Cx) -> Option<Event> {
        let fault = Daemon::faulted(cx, kind(op));
        let done = |ok: bool| Event::Done {
            op,
            result: if ok { Ok(()) } else { Err(CODE) },
        };
        let crash = fault == Some(Fault::Crash);
        let event = match op {
            Op::WriteRecord => {
                w.wrote_on_off = !w.setting;
                if fault != Some(Fault::Err) {
                    w.record = RecordAt::Set;
                    w.record_old = false;
                }
                done(matches!(fault, None | Some(Fault::Crash)))
            }
            Op::RemoveRecord => {
                match fault {
                    Some(Fault::Err) => {}
                    Some(Fault::Stamped) => {
                        if w.record != RecordAt::Absent {
                            w.record = RecordAt::Cleared;
                        }
                        check_durable(w);
                    }
                    _ => {
                        w.record = RecordAt::Absent;
                        check_durable(w);
                    }
                }
                done(matches!(fault, None | Some(Fault::Crash)))
            }
            Op::SetSleep(v) => {
                if v && w.record != RecordAt::Set {
                    violate(w, "INV-2", "SetSleep(true) without the record on disk");
                    return None;
                }
                if let Some(l) = w.late.take() {
                    Daemon::write_ours(w, l);
                }
                match fault {
                    None | Some(Fault::Crash) => {
                        Daemon::write_ours(w, v);
                        if v {
                            w.set_failed = false;
                        }
                        done(true)
                    }
                    Some(Fault::ErrLate) => {
                        w.late = Some(v);
                        check_durable(w);
                        if v {
                            w.set_failed = true;
                        }
                        done(false)
                    }
                    Some(Fault::Late) => {
                        w.late = Some(v);
                        check_durable(w);
                        return None;
                    }
                    Some(_) => {
                        if v {
                            w.set_failed = true;
                        }
                        done(false)
                    }
                }
            }
            Op::ReadSetting => Event::Observed(if fault == Some(Fault::Err) {
                Err(CODE)
            } else {
                Ok(w.setting)
            }),
            Op::ReadPower => Event::Power(if fault == Some(Fault::Err) {
                Err(CODE)
            } else {
                POWERS[w.power]
            }),
            Op::ReadLid => Event::Lid(if fault == Some(Fault::Err) {
                Lid::Unknown
            } else {
                w.lid()
            }),
            Op::Sleep => {
                Daemon::check_sleep(w, cx);
                done(fault.is_none())
            }
        };
        if crash {
            w.s = None;
            return None;
        }
        Some(event)
    }

    /// INV-10 and §4.1.
    fn check_sleep(w: &mut World, cx: &Cx) {
        let Some(s) = &w.s else {
            return;
        };
        let why = if w.lid != LidAt::Closed {
            "with the lid open or on a display"
        } else if s.reg.want() {
            "with a hold Active"
        } else if (w.setting && w.ours) || w.late == Some(true) {
            "while a 1 of ours is on or still to land"
        } else if cx.terminated {
            "in the Terminate chain"
        } else if w.set_failed {
            "after a failed set (§4.1)"
        } else {
            return;
        };
        violate(w, "INV-10", format!("Sleep {why}"));
    }

    fn write_ours(w: &mut World, v: bool) {
        if !v && w.setting && w.hand {
            violate(
                w,
                "INV-3",
                "cleared a `pmset disablesleep 1` typed while no record was on disk",
            );
        }
        w.setting = v;
        w.ours = v;
        w.hand &= v;
        w.hand_clear = false;
        check_durable(w);
    }

    /// A hand write. powerd applies writes in call order, so one of ours still to land lands
    /// first.
    fn write_hand(w: &mut World, v: bool) {
        if let Some(l) = w.late.take() {
            Daemon::write_ours(w, l);
        }
        w.setting = v;
        w.ours = false;
        w.hand = v && w.record != RecordAt::Set;
        w.hand_clear = !v;
        check_durable(w);
    }

    /// Keeps the INV-11 ghosts: the power readings as the daemon receives them.
    fn see_power(w: &mut World, e: &Event) {
        let reading = match e {
            Event::Power(r) => r,
            Event::Startup { power, .. } => {
                w.seen_ac = None;
                power
            }
            _ => return,
        };
        let now = match reading {
            Ok(system::Power {
                battery_percent: Some(_),
                on_ac,
            }) => Some(*on_ac),
            _ => None,
        };
        if let (Some(was), Some(now)) = (w.seen_ac, now)
            && was != now
        {
            w.ac_flip = Some(w.t);
        }
        w.seen_ac = now;
    }

    /// INV-11: a heat pause ends in Active only with the lid open or an AC change since it began.
    fn check_resume(w: &mut World, before: &Before) {
        let Some(s) = &w.s else {
            return;
        };
        let open = w.lid == LidAt::Open;
        for &(c, id, since) in &before.hot {
            let active = s
                .reg
                .holds()
                .any(|(hc, hid, h)| (hc, hid) == (c, id) && h.state == HoldState::Active);
            let flipped = w
                .ac_flip
                .is_some_and(|t| Mono(Duration::from_secs(t)) >= since);
            if active && !open && !flipped {
                let why = format!("hold {id} resumed from heat with the lid {:?}", w.lid);
                return violate(w, "INV-11", why);
            }
        }
    }

    fn check_step(w: &mut World, before: &Before, event: &Event, fx: &[Effect], cx: &Cx) {
        let found = Daemon::ownership(w, before, event, fx)
            .or_else(|| Daemon::removed(w, before, fx, cx))
            .or_else(|| Daemon::sends(w, before, event, fx));
        if let Some((inv, why)) = found {
            violate(w, inv, why);
        }
    }

    /// INV-3, INV-4 and INV-9; keeps the `yielded` ghost.
    fn ownership(
        w: &mut World,
        before: &Before,
        event: &Event,
        fx: &[Effect],
    ) -> Option<(&'static str, String)> {
        let own = &w.s.as_ref()?.own;
        let owned = own.owned();
        if fx.contains(&Effect::SetSleep(false)) && !owned && !before.owned {
            return Some(("INV-3", "SetSleep(false) while not owned".to_owned()));
        }
        if !before.owned && owned {
            let by_record =
                matches!(event, Event::Startup { record, .. } if *record != Record::Absent);
            let wrote = Event::Done {
                op: Op::WriteRecord,
                result: Ok(()),
            };
            let by_write = *event == wrote && w.wrote_on_off;
            // The retry of a failed removal owns only the record it removes.
            let removing = own.own == SleepOwnership::Disabling(Disabling::Remove);
            if !by_record && !by_write && !removing {
                return Some(("INV-3", format!("owned became true on {event:?}")));
            }
        }
        let acquired = matches!(event, Event::Requests { requests, .. }
            if requests.iter().any(|r| matches!(r, Request::Acquire { .. })));
        if acquired
            && fx
                .iter()
                .any(|f| matches!(f, Effect::Send(_, Message::Ok { .. })))
        {
            w.yielded = false;
        }
        if w.yielded && fx.contains(&Effect::SetSleep(true)) {
            return Some(("INV-4", "SetSleep(true) after an override".to_owned()));
        }
        let overridden = fx.iter().any(|f| {
            matches!(f, Effect::Send(_, Message::Ended { reason, .. }) if *reason == End::Override)
        });
        let hand_clear =
            matches!(event, Event::Observed(Ok(false))) && before.real == Real::On && w.hand_clear;
        if overridden && !hand_clear {
            return Some((
                "INV-9",
                format!("Ended override on {event:?}, not a hand clear"),
            ));
        }
        w.yielded |= overridden;
        None
    }

    /// INV-6: a hold removed other than with its connection gets exactly one `Ended`.
    fn removed(
        w: &World,
        before: &Before,
        fx: &[Effect],
        cx: &Cx,
    ) -> Option<(&'static str, String)> {
        let reg = &w.s.as_ref()?.reg;
        for &(conn, hold) in &before.holds {
            let kept = reg
                .conns
                .get(&conn)
                .is_some_and(|c| c.holds.contains_key(&hold));
            if kept || cx.gone == Some(conn) {
                continue;
            }
            let ends = fx
                .iter()
                .filter(|f| {
                    matches!(f, Effect::Send(to, Message::Ended { hold: h, .. })
                        if *to == conn && *h == hold)
                })
                .count();
            if ends != 1 {
                return Some((
                    "INV-6",
                    format!("hold {hold} of {conn:?} removed with {ends} Ended"),
                ));
            }
        }
        None
    }

    /// INV-6 on the messages, INV-7's `Exit`, and telling.
    fn sends(
        w: &World,
        before: &Before,
        event: &Event,
        fx: &[Effect],
    ) -> Option<(&'static str, String)> {
        let owned = w.s.as_ref().is_some_and(|s| s.own.owned());
        let accepted = match event {
            Event::Accept { conn, .. } => Some(*conn),
            _ => None,
        };
        let clearing = w.late == Some(false) || (!w.setting && !w.hand_clear);
        let mut closed = Vec::new();
        let mut ended = Vec::new();
        for (i, effect) in fx.iter().enumerate() {
            match effect {
                Effect::Send(conn, msg) => {
                    let open = before.conns.contains(conn) || accepted == Some(*conn);
                    if !open || closed.contains(conn) {
                        return Some(("INV-6", format!("sent {msg:?} to closed {conn:?}")));
                    }
                    match msg {
                        Message::Ended { hold, .. } => ended.push((*conn, *hold)),
                        Message::State { hold, .. } if ended.contains(&(*conn, *hold)) => {
                            return Some(("INV-6", format!("State after Ended of {hold}")));
                        }
                        Message::State { paused: None, .. } if clearing => {
                            let why = "State active while a clear of ours has landed or may land";
                            return Some(("telling", why.to_owned()));
                        }
                        _ => {}
                    }
                }
                Effect::Close(conn) => closed.push(*conn),
                Effect::Exit(0) if owned => {
                    return Some(("INV-7", "Exit(0) while owned".to_owned()));
                }
                Effect::Exit(_) if i + 1 < fx.len() => {
                    return Some(("contract", format!("effects after Exit: {fx:?}")));
                }
                _ => {}
            }
        }
        None
    }

    fn check_quiescent(&self, w: &mut World, next: Option<Mono>) {
        if let Some(why) = self.quiescent(w, next) {
            violate(w, why.0, why.1);
        }
    }

    /// INV-1, INV-1b, INV-5 and the `next_tick` check, after a chain.
    fn quiescent(&self, w: &World, next: Option<Mono>) -> Option<(&'static str, String)> {
        let s = w.s.as_ref()?;
        let now = w.now().mono;
        if let Some(t) = next.filter(|&t| t <= now) {
            let (_, fx, again) = (self.step)(s.clone(), Event::Tick, w.now());
            if fx.iter().all(|f| matches!(f, Effect::Log(..))) && again.is_some_and(|a| a <= now) {
                let why = format!("due at {t:?} (now {now:?}), and a tick does nothing");
                return Some(("next_tick", why));
            }
        }
        for (_, _, h) in s.reg.holds() {
            let low = h.floor > 0
                && matches!(s.power, Power::Battery { pct, on_ac: false } if pct <= h.floor);
            let hot = h.thermal && s.thermal == ThermalLevel::Sleeping;
            if h.state == HoldState::Active && (low || hot) {
                return Some(("INV-5", format!("hold {} active while low or hot", h.id)));
            }
        }
        if s.pending.is_some() {
            return None;
        }
        let (want, owned) = (s.reg.want(), s.own.owned());
        let excused = matches!(
            s.own.own,
            SleepOwnership::Recovering { .. }
                | SleepOwnership::Disabling(Disabling::Clear {
                    retry_at: Some(_),
                    ..
                })
        );
        if owned && s.own.real != Real::Off && !want && !excused {
            let why = format!("owned and not off with no live hold: {:?}", s.own.own);
            return Some(("INV-1", why));
        }
        if want && owned && s.own.real != Real::On {
            return Some((
                "INV-1b",
                format!("want and owned with real {:?}", s.own.real),
            ));
        }
        None
    }

    /// INV-8: from a down world, a restart with no reconnect and ticks past the grace period
    /// reaches not owned, no record, and no 1 of ours on or still to land.
    fn converges(&self, w: &World) -> bool {
        if w.s.is_some() || w.violation.is_some() {
            return true;
        }
        let k = w.key.clone();
        if lock(&self.converged).contains(&k) {
            return true;
        }
        let mut w = w.clone();
        let mut cx = Cx {
            fault: None,
            used: false,
            kinds: Vec::new(),
            terminated: false,
            gone: None,
        };
        w.s = Some(self.fresh());
        w.set_failed = false;
        let startup = Event::Startup {
            record: w.record_seen(),
            real: Ok(w.setting),
            power: POWERS[w.power],
            thermal: w.thermal,
            lid: w.lid(),
            writable: true,
        };
        self.deliver(&mut w, startup, &mut cx);
        for _ in 0..60 {
            if w.s.is_none() || w.violation.is_some() {
                break;
            }
            if w.reading_back() {
                if let Some(v) = w.late.take() {
                    Daemon::write_ours(&mut w, v);
                }
                w = self.apply(&w, Input::ReadbackEnds, None).0;
                continue;
            }
            w.t += 5;
            self.deliver(&mut w, Event::Tick, &mut cx);
        }
        let owned = w.s.as_ref().is_some_and(|s| s.own.owned());
        let ok = w.violation.is_none()
            && !owned
            && w.record == RecordAt::Absent
            && (!w.setting || !w.ours)
            && w.late != Some(true);
        if !ok && std::env::var_os("MODEL_DEBUG").is_some() {
            eprintln!("no convergence: {w:?}");
        }
        if ok {
            lock(&self.converged).insert(k);
        }
        ok
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn violate(w: &mut World, inv: &str, what: impl Into<String>) {
    if w.violation.is_none() {
        w.violation = Some(format!("{inv}: {}", what.into()));
    }
}

/// INV-2 on the durable state: whenever the setting may be ours, the record is on disk.
fn check_durable(w: &mut World) {
    if w.record != RecordAt::Set && (w.late == Some(true) || (w.setting && w.ours)) {
        let what = format!(
            "the setting may be ours with no record on disk (setting={}, late={:?})",
            w.setting, w.late
        );
        violate(w, "INV-2", what);
    }
}

impl Model for Daemon {
    type State = World;
    type Action = Action;

    fn init_states(&self) -> Vec<World> {
        let down = World {
            s: None,
            t: 1_000,
            record: RecordAt::Absent,
            record_old: false,
            setting: false,
            late: None,
            ours: false,
            hand: false,
            hand_clear: false,
            yielded: false,
            wrote_on_off: false,
            set_failed: false,
            power: 0,
            thermal: ThermalLevel::Nominal,
            lid: LidAt::Closed,
            seen_ac: None,
            ac_flip: None,
            next_conn: 16,
            violation: None,
            key: Vec::new(),
        };
        let mut w = self.apply(&down, Input::Start { read_ok: true }, None).0;
        w.key = key(&w);
        vec![w]
    }

    fn actions(&self, w: &World, actions: &mut Vec<Action>) {
        if w.violation.is_some() {
            return;
        }
        for input in Daemon::inputs(w) {
            actions.push(Action { input, fault: None });
            // The faults that can hit this input's chain: the kinds its all-Ok run meets.
            let (_, cx) = self.apply(w, input, None);
            let mut seen = Vec::new();
            for k in cx.kinds {
                if seen.contains(&k) {
                    continue;
                }
                seen.push(k);
                for &f in faults(k) {
                    actions.push(Action {
                        input,
                        fault: Some((k, f)),
                    });
                }
            }
        }
    }

    fn next_state(&self, w: &World, a: Action) -> Option<World> {
        let (mut w2, cx) = self.apply(w, a.input, a.fault);
        w2.key = key(&w2);
        (a.fault.is_none() || cx.used).then_some(w2)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("no invariant broken", |_, w: &World| w.violation.is_none()),
            Property::always("INV-8 a restart converges", |m: &Daemon, w: &World| {
                m.converges(w)
            }),
        ]
    }
}

/// The abstract state. Each `Mono` becomes its distance from now, clamped at the threshold
/// `step` compares it with. Connections are a sorted multiset, and holds within one: with ids,
/// names, pids and wall times left out they are interchangeable. Also left out, as no decision
/// reads them: `last_error` (it shapes logs and status only), and `wrote_on_off` (read within
/// its own chain).
#[expect(clippy::too_many_lines, reason = "one entry per part of the state")]
fn key(w: &World) -> Vec<u8> {
    let cfg = Config::default();
    let now = Mono(Duration::from_secs(w.t));
    let secs = |d: Duration| u8::try_from(d.as_secs().min(61)).unwrap_or(61);
    let past = |m: Mono, threshold: Duration| secs(now.since(m).min(threshold));
    let future = |m: Mono| secs(m.since(now));
    let opt = |m: Option<Mono>| m.map_or(255, future);
    let mut out = vec![
        w.record as u8,
        u8::from(w.record_old),
        u8::from(w.setting),
        w.late.map_or(2, u8::from),
        u8::from(w.ours),
        u8::from(w.hand),
        u8::from(w.hand_clear),
        u8::from(w.yielded),
        u8::from(w.set_failed),
        u8::try_from(w.power).unwrap_or(255),
        w.thermal as u8,
        w.lid as u8,
        w.seen_ac.map_or(2, u8::from),
        u8::from(w.violation.is_some()),
    ];
    let Some(s) = &w.s else {
        out.push(255);
        return out;
    };
    let (own, timer) = match s.own.own {
        SleepOwnership::Unowned => (0, 255),
        SleepOwnership::Enabling(e) => (1 + e as u8, 255),
        SleepOwnership::Active => (4, 255),
        SleepOwnership::Disabling(Disabling::Clear { lid, retry_at }) => {
            (5 + u8::from(lid), opt(retry_at))
        }
        SleepOwnership::Disabling(Disabling::Remove) => (7, 255),
        SleepOwnership::Recovering { until, lid } => (8 + u8::from(lid), future(until)),
    };
    let pending = match s.pending {
        None => 0,
        Some(Op::SetSleep(v)) => 1 + u8::from(v),
        Some(_) => 3,
    };
    let daemon_power = match s.power {
        Power::Unknown => 254,
        Power::Absent => 253,
        Power::Battery { pct, on_ac } => pct ^ (u8::from(on_ac) << 7),
    };
    let holding = s.reg.hold_count() > 0;
    out.extend([
        u8::from(s.stopping),
        own,
        timer,
        s.own.real as u8,
        u8::from(s.own.last_read_ok),
        opt(s.own.remove_retry),
        pending,
        daemon_power,
        s.thermal as u8,
        match s.lid.lid {
            Lid::Open => 0,
            Lid::Closed { causes_sleep } => 1 + u8::from(causes_sleep),
            Lid::Unknown => 3,
        },
        opt(s.lid.due),
        past(s.last_activity, cfg.idle_exit),
        if s.own.owned() || holding {
            past(s.read_at, cfg.setting_poll)
        } else {
            255
        },
        if holding {
            past(s.power_at, cfg.power_poll)
        } else {
            255
        },
    ]);
    let mut conns: Vec<Vec<u8>> = s
        .reg
        .conns
        .values()
        .map(|conn| {
            let mut ck = vec![
                u8::from(conn.requested),
                if conn.requested {
                    255
                } else {
                    past(conn.accepted, cfg.request_timeout)
                },
            ];
            let mut holds: Vec<[u8; 9]> = conn
                .holds
                .values()
                .map(|h| {
                    let (state, since, ac) = match h.state {
                        HoldState::Active => (0, 255, 0),
                        HoldState::Paused { reason, since } => (
                            1 + reason as u8,
                            past(since, cfg.min_pause),
                            u8::from(s.lid.ac_changed_at.is_some_and(|t| t >= since)),
                        ),
                    };
                    let told = match h.told {
                        None => 0,
                        Some(Told::Active) => 1,
                        Some(Told::Paused(reason)) => 2 + reason as u8,
                    };
                    [
                        h.floor,
                        u8::from(h.thermal),
                        u8::from(h.resume),
                        opt(h.deadline),
                        state,
                        since,
                        ac,
                        told,
                        0,
                    ]
                })
                .collect();
            holds.sort_unstable();
            ck.extend(holds.into_iter().flatten());
            ck.push(254);
            ck
        })
        .collect();
    conns.sort_unstable();
    out.extend(conns.into_iter().flatten());
    out
}

#[cfg(test)]
mod tests {
    use stateright::{Checker, Model};

    use super::{Daemon, StepFn};
    use crate::daemon::record::Record;
    use crate::daemon::step::{Effect, Event, Lid, Mono, Now, Op, State, step};
    use caffeinate2_sys::clock;

    /// The depth every run reaches: inputs, each with its whole step chain. About 37 s in a
    /// debug build on an M-series Mac.
    const DEPTH: usize = 9;
    /// The teeth tests' depth: their counterexamples are 6 inputs long.
    const TEETH: usize = 7;
    /// The `#[ignore]`d deeper run.
    const DEEP: usize = 10;

    struct Report {
        states: usize,
        unique: usize,
        violation: Option<String>,
    }

    fn check(step_fn: StepFn, depth: usize) -> Report {
        let started = clock::monotonic();
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        let checker = Daemon::new(step_fn)
            .checker()
            .threads(threads)
            .target_max_depth(depth)
            .spawn_bfs()
            .join();
        let violation = checker
            .discoveries()
            .into_iter()
            .next()
            .map(|(name, path)| {
                let last = path.last_state().violation.clone();
                format!(
                    "{name}: {last:?}\n  {}",
                    path.into_actions()
                        .iter()
                        .map(|a| format!("{a:?}"))
                        .collect::<Vec<_>>()
                        .join("\n  ")
                )
            });
        let r = Report {
            states: checker.state_count(),
            unique: checker.unique_state_count(),
            violation,
        };
        eprintln!(
            "model: depth {depth}, {} states, {} unique, {:.1?}",
            r.states,
            r.unique,
            clock::monotonic().saturating_sub(started)
        );
        r
    }

    // INV-1-10 hold in every state reachable within the depth bound, under every fault.
    #[test]
    fn t2_model_check_of_step() {
        let r = check(step, DEPTH);
        assert!(r.violation.is_none(), "{}", r.violation.unwrap_or_default());
        assert!(r.unique > 1_000, "the search went nowhere: {}", r.unique);
        let _ = r.states;
    }

    #[test]
    #[ignore = "deeper: about 2 minutes in a debug build"]
    fn t2_model_check_of_step_deep() {
        let r = check(step, DEEP);
        assert!(r.violation.is_none(), "{}", r.violation.unwrap_or_default());
    }

    /// The broken variant the teeth test must catch: a failed `SetSleep(true)` also removes
    /// the record.
    fn set_err_removes_record(s: State, e: Event, now: Now) -> (State, Vec<Effect>, Option<Mono>) {
        let failed = matches!(
            e,
            Event::Done {
                op: Op::SetSleep(true),
                result: Err(_)
            }
        );
        let (s, mut fx, next) = step(s, e, now);
        if failed {
            fx.insert(0, Effect::RemoveRecord);
        }
        (s, fx, next)
    }

    // Teeth: the search reports it as an INV-2/INV-8 violation.
    #[test]
    fn t2_teeth_a_failed_set_removing_the_record_is_caught() {
        let r = check(set_err_removes_record, TEETH);
        let v = r.violation.expect("the search missed the broken variant");
        eprintln!("caught, as it must be:\n{v}");
        assert!(v.contains("INV-2") || v.contains("INV-8"), "{v}");
    }

    /// The broken variant for INV-10: the lid read is always closed.
    fn lid_always_closed(s: State, e: Event, now: Now) -> (State, Vec<Effect>, Option<Mono>) {
        let e = match e {
            Event::Lid(_) => Event::Lid(Lid::Closed { causes_sleep: true }),
            e => e,
        };
        step(s, e, now)
    }

    // Teeth: the search opens the lid before F7 and reports the sleep.
    #[test]
    fn t2_teeth_sleeping_with_the_lid_open_is_caught() {
        let r = check(lid_always_closed, TEETH);
        let v = r.violation.expect("the search missed the broken variant");
        eprintln!("caught, as it must be:\n{v}");
        // A restart runs its own steps, so INV-8 may be how the search first meets it.
        assert!(v.contains("INV-10") || v.contains("INV-8"), "{v}");
    }

    // A model sanity check: the initial state is one.
    /// The broken variant for INV-11, the rule before §4.2 was tightened: a lid closed on an
    /// external display reads as open, so a cool reading resumes a heat pause there.
    fn display_counts_as_open(s: State, e: Event, now: Now) -> (State, Vec<Effect>, Option<Mono>) {
        let open = |lid: Lid| {
            if lid
                == (Lid::Closed {
                    causes_sleep: false,
                })
            {
                Lid::Open
            } else {
                lid
            }
        };
        let e = match e {
            Event::Lid(l) => Event::Lid(open(l)),
            Event::LidChanged(l) => Event::LidChanged(open(l)),
            e => e,
        };
        step(s, e, now)
    }

    // Teeth: the search pauses a hold for heat on a display, cools it and reports the resume.
    #[test]
    fn t2_teeth_resuming_from_heat_on_a_display_is_caught() {
        let r = check(display_counts_as_open, TEETH + 1);
        let v = r.violation.expect("the search missed the broken variant");
        eprintln!("caught, as it must be:\n{v}");
        assert!(v.starts_with("no invariant broken: Some(\"INV-11"), "{v}");
    }

    /// The broken variant for an unread lid, the rule before it was tri-state: a failed read is
    /// an open lid.
    fn unknown_counts_as_open(s: State, e: Event, now: Now) -> (State, Vec<Effect>, Option<Mono>) {
        let open = |lid: Lid| if lid == Lid::Unknown { Lid::Open } else { lid };
        let e = match e {
            Event::Lid(l) => Event::Lid(open(l)),
            Event::LidChanged(l) => Event::LidChanged(open(l)),
            e => e,
        };
        step(s, e, now)
    }

    // Teeth: the search pauses a hold for heat in a bag, cools it, fails a lid re-read and
    // reports the resume.
    #[test]
    fn t2_teeth_resuming_from_heat_on_an_unread_lid_is_caught() {
        let r = check(unknown_counts_as_open, TEETH + 1);
        let v = r.violation.expect("the search missed the broken variant");
        eprintln!("caught, as it must be:\n{v}");
        assert!(v.starts_with("no invariant broken: Some(\"INV-11"), "{v}");
    }

    /// The broken variant for a stale record, the rule before the stamp: a record that says
    /// `cleared` is trusted as `set`.
    fn cleared_counts_as_set(s: State, e: Event, now: Now) -> (State, Vec<Effect>, Option<Mono>) {
        let e = match e {
            Event::Startup {
                record: Record::Cleared,
                real,
                power,
                thermal,
                lid,
                writable,
            } => Event::Startup {
                record: Record::Set { this_boot: true },
                real,
                power,
                thermal,
                lid,
                writable,
            },
            e => e,
        };
        step(s, e, now)
    }

    // Teeth: the search leaves a `cleared` record behind a failed removal, types a 1 by hand,
    // restarts the daemon and reports the clear of that 1.
    #[test]
    fn t2_teeth_clearing_a_later_1_over_a_cleared_record_is_caught() {
        let r = check(cleared_counts_as_set, TEETH + 1);
        let v = r.violation.expect("the search missed the broken variant");
        eprintln!("caught, as it must be:\n{v}");
        // A restart runs its own steps, so INV-8 may be how the search first meets it.
        assert!(v.contains("INV-3") || v.contains("INV-8"), "{v}");
    }

    #[test]
    fn the_model_starts_once() {
        assert_eq!(Daemon::new(step).init_states().len(), 1);
    }
}

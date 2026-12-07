//! `step`'s unit tests: one or more per rule of the composition, the ownership machine as `step`
//! drives it, the requests, the tick duties F1-F7, terminate and the limits through `step`. The
//! old row names (T1-T22, R1-R7) are kept as hints in the comments where a test ports one.

use std::path::Path;
use std::time::Duration;

use super::{
    Config, ConnId, Effect, Event, Level, Lid, Mono, Now, Op, Power, State, short_build, step,
};
use crate::daemon::ownership::{Disabling, Enabling, Real, SleepOwnership};
use crate::daemon::record::Record;
use crate::daemon::registry::HoldState;
use caffeinate2_ipc::proto::{self, End, HoldId, HoldSpec, Limit, Message, Refusal, Request};
use caffeinate2_sys::paths::Instance;
use caffeinate2_sys::system::{self, ThermalLevel};

const T0: u64 = 1_000;
const WALL0: u64 = 1_763_781_600;
const CODE: u32 = 0xe000_02c1;
/// The hold id the helpers use on every connection.
const H: HoldId = 1;
const CLOSED: Lid = Lid::Closed { causes_sleep: true };
const OPEN: Lid = Lid::Open;
/// Closed, with an external display keeping the Mac awake.
const DISPLAY: Lid = Lid::Closed {
    causes_sleep: false,
};
/// A lid read that failed.
const UNKNOWN: Lid = Lid::Unknown;

#[expect(
    clippy::unnecessary_wraps,
    reason = "it builds the `Result` payload of `Event::Power` and `Event::Startup`"
)]
fn power(pct: u8, on_ac: bool) -> Result<system::Power, u32> {
    Ok(system::Power {
        battery_percent: Some(pct),
        on_ac,
    })
}

/// A daemon driven by hand: one `step` per call, at a clock the test moves.
struct D {
    s: Option<State>,
    t: u64,
    next: Option<Mono>,
}

impl D {
    /// A start with no record (`false`) or one that says `set` in this boot (`true`).
    fn start(record: bool, real: Result<bool, u32>) -> (D, Vec<Effect>) {
        let record = if record {
            Record::Set { this_boot: true }
        } else {
            Record::Absent
        };
        D::start_with(record, real)
    }

    fn start_with(record: Record, real: Result<bool, u32>) -> (D, Vec<Effect>) {
        let inst = Instance::dev(Path::new("/tmp/caffeinate2-step"));
        let mut d = D {
            s: Some(State::new(Config::default(), &inst)),
            t: T0,
            next: None,
        };
        let fx = d.ev(Event::Startup {
            record,
            real,
            power: power(80, true),
            thermal: ThermalLevel::Nominal,
            lid: OPEN,
            writable: true,
        });
        (d, fx)
    }

    fn new() -> D {
        D::start(false, Ok(false)).0
    }

    /// Without DEV's 1 s tick, so `next` shows the real timers.
    fn prod() -> D {
        let mut d = D::new();
        d.s_mut().dev = false;
        d
    }

    fn now(&self) -> Now {
        Now {
            mono: Mono(Duration::from_secs(self.t)),
            wall: WALL0 + self.t - T0,
        }
    }

    fn ev(&mut self, e: Event) -> Vec<Effect> {
        let (s, fx, next) = step(self.s.take().unwrap(), e, self.now());
        self.s = Some(s);
        self.next = next;
        fx
    }

    fn s(&self) -> &State {
        self.s.as_ref().unwrap()
    }

    fn s_mut(&mut self) -> &mut State {
        self.s.as_mut().unwrap()
    }

    fn own_state(&self) -> SleepOwnership {
        self.s().own.own
    }

    fn holds(&self) -> usize {
        self.s().reg.hold_count()
    }

    fn wait(&mut self, secs: u64) -> Vec<Effect> {
        self.t += secs;
        self.ev(Event::Tick)
    }

    fn accept(&mut self, c: u64) -> Vec<Effect> {
        self.accept_from(c, 4242)
    }

    fn accept_from(&mut self, c: u64, client_pid: i32) -> Vec<Effect> {
        self.ev(Event::Accept {
            conn: ConnId(c),
            uid: 501,
            client_pid,
            admitted: true,
        })
    }

    /// A batch of requests from `c`, from a client named "tester", with no pre-read.
    fn send(&mut self, c: u64, requests: Vec<Request>) -> Vec<Effect> {
        self.send_named(c, requests, "tester")
    }

    fn send_named(&mut self, c: u64, requests: Vec<Request>, name: &str) -> Vec<Effect> {
        self.ev(Event::Requests {
            conn: ConnId(c),
            requests,
            client_name: name.to_owned(),
        })
    }

    /// The event loop's pre-read of `setting`, then the batch (rule 2). Only the batch's effects
    /// are returned; the pre-read's must be logs at most.
    fn read_then(&mut self, c: u64, requests: Vec<Request>, setting: bool) -> Vec<Effect> {
        let read = self.ev(Event::Observed(Ok(setting)));
        assert!(
            read.iter().all(|e| matches!(e, Effect::Log(..))),
            "{read:?}"
        );
        self.send(c, requests)
    }

    /// The pre-read, then `Acquire` of `hold` on `c`.
    fn acquire(&mut self, c: u64, hold: HoldId, spec: HoldSpec, setting: bool) -> Vec<Effect> {
        self.read_then(c, vec![Request::Acquire { hold, spec }], setting)
    }

    /// Accepts `c`, then acquires `H` on it.
    fn hold(&mut self, c: u64, spec: HoldSpec, setting: bool) -> Vec<Effect> {
        let fx = self.accept(c);
        assert_eq!(fx, [hello(c)]);
        self.acquire(c, H, spec, setting)
    }

    fn done(&mut self, op: Op, ok: bool) -> Vec<Effect> {
        let result = if ok { Ok(()) } else { Err(CODE) };
        self.ev(Event::Done { op, result })
    }

    /// A default hold on `c` that reads, writes the record and disables sleep.
    fn own(&mut self, c: u64) {
        self.own_with(c, HoldSpec::default());
    }

    fn own_with(&mut self, c: u64, spec: HoldSpec) {
        self.up_to_set(c, spec);
        let fx = self.done(Op::SetSleep(true), true);
        assert_eq!(fx.last(), Some(&active(c, H)));
        assert_eq!(self.own_state(), SleepOwnership::Active);
    }

    /// A hold on `c` up to its `SetSleep(true)`, still pending.
    fn up_to_set(&mut self, c: u64, spec: HoldSpec) {
        let fx = self.hold(c, spec, false);
        assert_eq!(fx.last(), Some(&Effect::ReadSetting));
        assert_eq!(self.ev(Event::Observed(Ok(false))), [Effect::WriteRecord]);
        assert_eq!(self.done(Op::WriteRecord, true), [Effect::SetSleep(true)]);
        assert_eq!(self.s().pending, Some(Op::SetSleep(true)));
    }

    /// A hold on `c` while the setting is already on by hand.
    fn foreign(&mut self, c: u64, spec: HoldSpec) -> Vec<Effect> {
        self.hold(c, spec, true)
    }

    /// An owned hold on `c` that the client closes: cleared, and the record removed.
    fn own_and_release(&mut self, c: u64) {
        self.own(c);
        self.ev(Event::Eof(ConnId(c)));
        assert_eq!(self.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
        self.done(Op::RemoveRecord, true);
        assert_eq!(self.own_state(), SleepOwnership::Unowned);
    }

    /// The tick is not one that `next` asks for in the past while a tick can do nothing.
    fn assert_no_spin(&self) {
        let now = self.now().mono;
        assert!(
            self.next.is_none_or(|t| t > now),
            "next tick {:?} is not after now {now:?}",
            self.next
        );
    }

    /// Answers the read that `fx` ends with: the setting with `setting`, power with 80 % on AC.
    fn answer(&mut self, fx: &[Effect], setting: bool) -> Vec<Effect> {
        match fx.last() {
            Some(Effect::ReadSetting) => self.ev(Event::Observed(Ok(setting))),
            Some(Effect::ReadPower) => self.ev(Event::Power(power(80, true))),
            _ => Vec::new(),
        }
    }

    /// Ticks while `next` is due, answering the reads; a due tick that does nothing would spin
    /// the event loop.
    fn settle(&mut self, setting: bool) -> Vec<Effect> {
        let mut all = Vec::new();
        for _ in 0..10 {
            if self.next.is_none_or(|t| t > self.now().mono) {
                return all;
            }
            let fx = self.ev(Event::Tick);
            assert!(!fx.is_empty(), "a due tick did nothing at {:?}", self.next);
            let answer = self.answer(&fx, setting);
            all.extend(fx);
            all.extend(answer);
        }
        panic!("ticks do not settle: {all:?}");
    }
}

/// `secs` after startup.
fn at(secs: u64) -> Mono {
    Mono(Duration::from_secs(T0 + secs))
}

fn hello(c: u64) -> Effect {
    let inst = Instance::dev(Path::new("/tmp/caffeinate2-step"));
    let s = State::new(Config::default(), &inst);
    Effect::Send(ConnId(c), Message::Hello(s.greeting().clone()))
}

fn send(c: u64, m: Message) -> Effect {
    Effect::Send(ConnId(c), m)
}

fn ok(c: u64, hold: HoldId) -> Effect {
    send(c, Message::Ok { hold })
}

fn active(c: u64, hold: HoldId) -> Effect {
    send(c, Message::State { hold, paused: None })
}

fn paused(c: u64, hold: HoldId, l: Limit) -> Effect {
    send(
        c,
        Message::State {
            hold,
            paused: Some(l),
        },
    )
}

fn ended(c: u64, hold: HoldId, reason: End) -> Effect {
    send(c, Message::Ended { hold, reason })
}

fn refused(c: u64, hold: Option<HoldId>, r: Refusal) -> Effect {
    send(c, r.message(hold))
}

fn close(c: u64) -> Effect {
    Effect::Close(ConnId(c))
}

fn log(line: &str) -> Effect {
    Effect::Log(Level::Info, line.to_owned())
}

fn error(line: &str) -> Effect {
    Effect::Log(Level::Error, line.to_owned())
}

fn quiet(fx: Vec<Effect>) -> Vec<Effect> {
    fx.into_iter()
        .filter(|e| !matches!(e, Effect::Log(..)))
        .collect()
}

fn fallible(fx: &[Effect]) -> Vec<Op> {
    fx.iter().filter_map(Effect::op).collect()
}

fn resume() -> HoldSpec {
    HoldSpec {
        resume: true,
        ..HoldSpec::default()
    }
}

fn stopping() -> HoldSpec {
    HoldSpec {
        resume: false,
        ..HoldSpec::default()
    }
}

fn floor(floor: u8) -> HoldSpec {
    HoldSpec {
        floor,
        ..HoldSpec::default()
    }
}

fn deadline(secs: u32) -> HoldSpec {
    HoldSpec {
        deadline: Some(secs),
        ..HoldSpec::default()
    }
}

fn acquire(hold: HoldId, spec: HoldSpec) -> Request {
    Request::Acquire { hold, spec }
}

fn update(hold: HoldId, spec: HoldSpec) -> Request {
    Request::Update { hold, spec }
}

fn release(hold: HoldId) -> Request {
    Request::Release { hold }
}

fn clear(lid: bool) -> SleepOwnership {
    SleepOwnership::Disabling(Disabling::Clear {
        lid,
        retry_at: None,
    })
}

// ---- the ownership machine through step (old reconcile R)

// Enabling(Read → Record → Set) (old R1): a hold reads the setting right before the record is
// written; a 0 writes the record; Done(Ok) sets the setting.
#[test]
fn enabling_reads_then_writes_record_then_sets() {
    let mut d = D::new();
    assert_eq!(
        quiet(d.hold(1, HoldSpec::default(), false)),
        [ok(1, H), Effect::ReadSetting]
    );
    assert_eq!(d.own_state(), SleepOwnership::Enabling(Enabling::Read));
    assert!(!d.s().own.owned());
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::WriteRecord]);
    assert_eq!(d.own_state(), SleepOwnership::Enabling(Enabling::Record));
    assert_eq!(d.done(Op::WriteRecord, true), [Effect::SetSleep(true)]);
    assert_eq!(d.own_state(), SleepOwnership::Enabling(Enabling::Set));
    assert!(d.s().own.owned());
}

// Enabling(Read): a 1 read right before the record is written is the user's (`pmset
// disablesleep 1` since the last poll): foreign, no record, and the release writes nothing.
#[test]
fn enabling_read_of_1_is_foreign_and_writes_no_record() {
    let mut d = D::new();
    d.hold(1, HoldSpec::default(), false);
    assert_eq!(d.ev(Event::Observed(Ok(true))), [active(1, H)]);
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
    assert!(!d.s().own.owned());
    assert_eq!(quiet(d.ev(Event::Eof(ConnId(1)))), [close(1)]);
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
    assert_eq!(d.s().pending, None);
}

// Enabling(Read) whose read fails: no record is written; the hold waits, and the next poll that
// reads a 0 starts over with a read right before the write.
#[test]
fn enabling_read_failure_writes_nothing_until_a_read_succeeds() {
    let mut d = D::new();
    d.hold(1, HoldSpec::default(), false);
    assert_eq!(
        d.ev(Event::Observed(Err(5))),
        [error("error: read-failed 0x00000005")]
    );
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
    assert_eq!(d.wait(5), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::WriteRecord]);
}

// WriteRecord Done(Err) (old R1 Err): record-write-failed; every Active hold ends with
// `error:record-write-failed` and its connection stays open; paused holds stay.
#[test]
fn record_write_failure_ends_active_holds() {
    let mut d = D::new();
    d.ev(Event::Power(power(14, false)));
    assert_eq!(
        quiet(d.hold(1, resume(), false)),
        [ok(1, H), paused(1, H, Limit::Battery)]
    );
    let fx = d.hold(2, floor(0), false);
    assert_eq!(fx.last(), Some(&Effect::ReadSetting));
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::WriteRecord]);
    assert_eq!(
        d.done(Op::WriteRecord, false),
        [
            error("error: record-write-failed 0xe00002c1"),
            ended(2, H, End::Error("record-write-failed".to_owned())),
            log("hold 2 ended reason=error"),
        ]
    );
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
    assert!(!d.s().own.owned());
    assert_eq!(d.holds(), 1);
    assert!(d.s().reg.conns.contains_key(&ConnId(2)), "not closed");
    assert_eq!(
        d.s().last_error.map(super::Failure::token),
        Some("record-write-failed")
    );
}

// SetSleep(true) Done(Ok) (old R2): real := On, then `active` is told.
#[test]
fn set_done_ok_tells_active() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    assert_eq!(
        d.done(Op::SetSleep(true), true),
        [log("sleep disabled (record written)"), active(1, H)]
    );
    assert_eq!(d.s().own.real, Real::On);
}

// SetSleep(true) Done(Err) (old R2 Err): set-failed, Active holds end, and the record stays until
// a confirmed clear; the clear never arms the explicit sleep (§4.1).
#[test]
fn set_failure_ends_holds_and_clears_before_removing() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    assert_eq!(
        d.done(Op::SetSleep(true), false),
        [
            error("error: set-failed 0xe00002c1"),
            ended(1, H, End::Error("set-failed".to_owned())),
            log("hold 1 ended reason=error"),
            Effect::SetSleep(false),
        ]
    );
    assert_eq!(d.s().own.real, Real::Unknown);
    assert_eq!(d.own_state(), clear(false));
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(d.s().lid.due, None);
    d.done(Op::RemoveRecord, true);
    d.ev(Event::LidChanged(CLOSED));
    for _ in 0..5 {
        let fx = d.wait(1);
        assert!(
            !fx.contains(&Effect::ReadLid) && !fx.contains(&Effect::Sleep),
            "{fx:?}"
        );
    }
}

// Foreign (old R3): the setting on without a record of ours: no write, `active` at once, and the
// release leaves it alone.
#[test]
fn foreign_setting_is_left_alone() {
    let mut d = D::new();
    assert_eq!(
        quiet(d.foreign(1, HoldSpec::default())),
        [ok(1, H), active(1, H)]
    );
    assert_eq!(quiet(d.ev(Event::Eof(ConnId(1)))), [close(1)]);
    assert!(!d.s().own.owned());
    assert_eq!(d.s().lid.due, None);
}

// Active → Disabling(Clear) (old R4): the last hold gone writes 0; Done(Ok) → real := Off, then
// the record is removed.
#[test]
fn release_clears() {
    let mut d = D::new();
    d.own(1);
    assert_eq!(
        d.ev(Event::Eof(ConnId(1))),
        [
            log("hold 1 ended reason=closed"),
            close(1),
            Effect::SetSleep(false)
        ]
    );
    assert_eq!(d.own_state(), clear(true));
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(d.s().own.real, Real::Off);
}

// Clear Done(Err) (old R4 Err): clear-failed, retried 5 s later, still owned.
#[test]
fn clear_failure_retries_after_5s() {
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    assert_eq!(
        d.done(Op::SetSleep(false), false),
        [error("error: clear-failed 0xe00002c1")]
    );
    assert!(d.s().own.owned());
    assert_eq!(
        d.own_state(),
        SleepOwnership::Disabling(Disabling::Clear {
            lid: true,
            retry_at: Some(at(5)),
        })
    );
    assert_eq!(d.wait(4), []);
    assert_eq!(d.wait(1), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), [Effect::SetSleep(false)]);
}

// Disabling(Remove) (old R5): a confirmed clear removes the record; Done(Ok) → Unowned.
#[test]
fn removes_record() {
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), true);
    assert_eq!(d.own_state(), SleepOwnership::Disabling(Disabling::Remove));
    assert_eq!(
        d.done(Op::RemoveRecord, true),
        [log("sleep enabled (record removed)")]
    );
    assert!(!d.s().own.owned());
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
}

// RemoveRecord Done(Err) (old R5 Err, R7): not owned, record-remove-failed, and the removal runs
// again once its retry comes due.
#[test]
fn remove_failure_retries() {
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), true);
    assert_eq!(
        d.done(Op::RemoveRecord, false),
        [error("error: record-remove-failed 0xe00002c1")]
    );
    assert!(!d.s().own.owned());
    assert_eq!(d.s().own.remove_retry, Some(at(5)));
    assert_eq!(d.wait(2), [Effect::ReadLid]);
    assert_eq!(d.ev(Event::Lid(OPEN)), []);
    assert_eq!(d.wait(2), []);
    assert_eq!(d.wait(1), [Effect::RemoveRecord]);
    assert_eq!(quiet(d.done(Op::RemoveRecord, true)), []);
    assert_eq!(d.s().own.remove_retry, None);
    assert_eq!(d.s().last_error, None);
}

// Telling: `active` is sent only once sleep is really disabled, and only once.
#[test]
fn telling_waits_for_real_on() {
    let mut d = D::new();
    let told = |fx: &[Effect]| {
        fx.iter()
            .any(|e| matches!(e, Effect::Send(_, Message::State { .. })))
    };
    assert!(!told(&d.hold(1, HoldSpec::default(), false)));
    assert!(!told(&d.ev(Event::Observed(Ok(false)))));
    assert!(!told(&d.done(Op::WriteRecord, true)));
    assert!(told(&d.done(Op::SetSleep(true), true)));
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Heavy)), []);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
}

// ---- events (old transition table)

// Startup (old T1): normalise, store power, thermal and the lid, log `started …`.
#[test]
fn startup_logs_and_stores() {
    let (d, fx) = D::start(false, Ok(false));
    let g = d.s().greeting().clone();
    assert_eq!(
        fx,
        [log(&format!(
            "started instance=dev version={} build={} record=absent sleep_disabled=0",
            g.version,
            short_build(&g.build)
        ))]
    );
    assert_eq!(g.instance, "dev");
    assert_eq!(
        d.s().power,
        Power::Battery {
            pct: 80,
            on_ac: true
        }
    );
    assert_eq!(d.s().thermal, ThermalLevel::Nominal);
    assert_eq!(d.s().lid.lid, OPEN);
    assert!(d.s().own.last_read_ok);
    assert_eq!(d.s().own.real, Real::Off);
}

// Accept, not admitted (old T2): greeting, refusal 7 forbidden, Close.
#[test]
fn not_admitted_is_forbidden() {
    let mut d = D::new();
    let fx = d.ev(Event::Accept {
        conn: ConnId(1),
        uid: 502,
        client_pid: 77,
        admitted: false,
    });
    assert_eq!(
        fx,
        [hello(1), refused(1, None, Refusal::Forbidden), close(1)]
    );
    assert!(d.s().reg.conns.is_empty());
}

// Accept past `max_connections` (old T3, now per connection): greeting, refusal 2 busy, Close; a
// connection counts once however many holds it has, and existing holds are unaffected.
#[test]
fn the_65th_connection_is_busy() {
    let mut d = D::new();
    d.foreign(0, HoldSpec::default());
    d.acquire(0, 2, HoldSpec::default(), true);
    assert_eq!(d.holds(), 2);
    for c in 1..64 {
        assert_eq!(d.accept(c), [hello(c)]);
    }
    assert_eq!(
        d.accept(64),
        [hello(64), refused(64, None, Refusal::Busy), close(64)]
    );
    assert_eq!(d.s().reg.conns.len(), 64);
    assert_eq!(d.holds(), 2);
}

// Acquire past `max_holds` over all connections (old T3, now per hold): refusal 2 busy for that
// hold only; the connection and its other holds stay.
#[test]
fn the_65th_hold_is_busy() {
    let mut d = D::new();
    d.foreign(1, HoldSpec::default());
    d.accept(2);
    let batch: Vec<Request> = (1..=63).map(|h| acquire(h, HoldSpec::default())).collect();
    let fx = d.read_then(2, batch, true);
    assert_eq!(
        quiet(fx)
            .iter()
            .filter(|e| matches!(e, Effect::Send(_, Message::Ok { .. })))
            .count(),
        63
    );
    assert_eq!(d.holds(), 64);
    assert_eq!(
        d.acquire(1, 2, HoldSpec::default(), true),
        [refused(1, Some(2), Refusal::Busy)]
    );
    assert_eq!(d.holds(), 64);
    assert!(d.s().reg.conns.contains_key(&ConnId(1)));
    // One released makes room again.
    d.send(2, vec![release(63)]);
    assert_eq!(
        quiet(d.acquire(1, 2, HoldSpec::default(), true)),
        [ok(1, 2), active(1, 2)]
    );
}

// Accept while stopping (old T4): greeting, refusal 5 shutting-down, Close.
#[test]
fn accept_while_stopping() {
    let mut d = D::new();
    d.ev(Event::Terminate);
    assert_eq!(
        quiet(d.accept(1)),
        [
            hello(1),
            refused(1, None, Refusal::ShuttingDown),
            close(1),
            Effect::Exit(0)
        ]
    );
}

// Accept (old T5): greeting; the connection waits for its request; last_activity := now.
#[test]
fn accept_waits_for_request() {
    let mut d = D::new();
    d.t += 3;
    assert_eq!(d.accept(1), [hello(1)]);
    let c = &d.s().reg.conns[&ConnId(1)];
    assert_eq!(c.accepted, at(3));
    assert!(!c.requested);
    assert_eq!(d.s().last_activity, at(3));
    // The same id again is ignored.
    assert_eq!(d.accept(1), []);
}

// BadFrame (old T6): refusal 1 bad-request, Close; the connection's holds go with it, without
// `Ended`, and the ownership machine gives the setting back.
#[test]
fn bad_frame_refuses_and_drops_the_holds() {
    let mut d = D::new();
    d.accept(1);
    assert_eq!(
        d.ev(Event::BadFrame {
            conn: ConnId(1),
            why: "floor out of range".to_owned()
        }),
        [
            refused(1, None, Refusal::BadRequest),
            log("connection refused: bad request: floor out of range"),
            close(1)
        ]
    );
    assert!(d.s().reg.conns.is_empty());

    let mut d = D::new();
    d.own(1);
    d.acquire(1, 2, resume(), true);
    d.foreign(2, HoldSpec::default());
    assert_eq!(d.holds(), 3);
    assert_eq!(
        d.ev(Event::BadFrame {
            conn: ConnId(1),
            why: "x".to_owned()
        }),
        [
            refused(1, None, Refusal::BadRequest),
            log("connection refused: bad request: x"),
            log("hold 1 ended reason=bad-request"),
            log("hold 2 ended reason=bad-request"),
            close(1),
        ]
    );
    assert_eq!(d.holds(), 1, "the other connection's hold stays");
    assert_eq!(
        d.ev(Event::Eof(ConnId(2))).last(),
        Some(&Effect::SetSleep(false))
    );
    // An unknown connection's bad frame is nothing.
    assert_eq!(
        d.ev(Event::BadFrame {
            conn: ConnId(9),
            why: "x".to_owned()
        }),
        []
    );
}

// Status (old T7): the reply matches the ipc crate's golden status frame exactly.
#[test]
fn status_matches_golden() {
    let mut d = D::new();
    d.s_mut().reg.next_id = 3;
    d.accept_from(1, 33118);
    let spec = HoldSpec {
        on_behalf_of: Some(81734),
        name: Some("Claude Code".to_owned()),
        program: Some("app:com.anthropic.claudefordesktop".to_owned()),
        resume: false,
        ..HoldSpec::default()
    };
    assert_eq!(
        d.acquire(1, H, spec, false).last(),
        Some(&Effect::ReadSetting)
    );
    d.ev(Event::Observed(Ok(false)));
    d.done(Op::WriteRecord, true);
    d.done(Op::SetSleep(true), true);
    d.t += 300;
    assert_eq!(d.ev(Event::Power(power(18, false))), []);
    d.accept_from(2, 40211);
    let spec = HoldSpec {
        deadline: Some(3600),
        floor: 20,
        resume: true,
        name: Some("make".to_owned()),
        ..HoldSpec::default()
    };
    assert_eq!(
        quiet(d.acquire(2, H, spec, true)),
        [ok(2, H), paused(2, H, Limit::Battery)]
    );
    d.ev(Event::Power(power(73, true)));
    d.accept(3);
    let frames = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../caffeinate2-ipc/tests/golden/helper_proto/frames.jsonl"
    ))
    .unwrap();
    let golden = frames
        .lines()
        .find(|l| l.starts_with(r#"{"type":"status","#))
        .map(|l| Message::decode(l.as_bytes()).unwrap())
        .expect("a status frame in the golden file");
    assert_eq!(
        d.read_then(3, vec![Request::Status], true),
        [send(3, golden)]
    );
    assert!(
        d.s().reg.conns.contains_key(&ConnId(3)),
        "status does not close"
    );
}

// Acquire after a failed read (old T8): refusal 8 unavailable for that hold; the connection stays.
#[test]
fn acquire_refused_when_read_failed() {
    let mut d = D::new();
    d.accept(1);
    d.ev(Event::Observed(Err(5)));
    assert_eq!(
        d.send(1, vec![acquire(H, HoldSpec::default())]),
        [refused(1, Some(H), Refusal::Unavailable)]
    );
    assert!(d.s().reg.conns.contains_key(&ConnId(1)));
    assert_eq!(d.holds(), 0);
    // A good read admits the next one.
    assert_eq!(
        quiet(d.acquire(1, H, HoldSpec::default(), true)),
        [ok(1, H), active(1, H)]
    );
}

// A macOS without `IOPMSetSystemPowerSetting`: the daemon starts, logs why once, refuses every
// `Acquire` with 11 unsupported (the connection stays), never writes, and status says so.
#[test]
fn acquire_refused_when_the_setter_is_missing() {
    let inst = Instance::dev(Path::new("/tmp/caffeinate2-step"));
    let mut d = D {
        s: Some(State::new(Config::default(), &inst)),
        t: T0,
        next: None,
    };
    let fx = d.ev(Event::Startup {
        record: Record::Absent,
        real: Ok(false),
        power: power(80, true),
        thermal: ThermalLevel::Nominal,
        lid: OPEN,
        writable: false,
    });
    assert!(
        fx.iter().any(|f| matches!(
            f,
            Effect::Log(Level::Error, line) if line.starts_with("error: unsupported")
        )),
        "{fx:?}"
    );
    d.accept(1);
    assert_eq!(
        d.send(1, vec![acquire(H, HoldSpec::default())]),
        [refused(1, Some(H), Refusal::Unsupported)]
    );
    assert!(d.s().reg.conns.contains_key(&ConnId(1)));
    assert_eq!(d.holds(), 0);
    let fx = d.send(1, vec![Request::Status]);
    let [Effect::Send(ConnId(1), Message::Status(status))] = fx.as_slice() else {
        panic!("{fx:?}");
    };
    assert!(status.unsupported);
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
}

// Acquire (old T9): admission; Ok, logged `hold <n> granted …`; a spec's name wins over the
// client's.
#[test]
fn acquire_granted() {
    let mut d = D::new();
    let spec = HoldSpec {
        deadline: Some(60),
        floor: 20,
        thermal: false,
        resume: true,
        on_behalf_of: Some(81734),
        name: None,
        program: Some("cmd:claude".to_owned()),
    };
    assert_eq!(
        d.foreign(1, spec),
        [
            ok(1, H),
            log(
                "hold 1 granted uid=501 client_pid=4242 pid=81734 name=\"tester\" floor=20 thermal=0 resume=1 deadline=60"
            ),
            active(1, H),
        ]
    );
    let spec = HoldSpec {
        name: Some("make".to_owned()),
        ..HoldSpec::default()
    };
    assert_eq!(quiet(d.foreign(2, spec))[0], ok(2, H));
    let status = d.s().status();
    assert_eq!(status.holds[0].program.as_deref(), Some("cmd:claude"));
    assert_eq!(status.holds[1].name, "make");
    assert_eq!(status.holds[1].program, None);
    assert_eq!(status.holds[1].id, 2);
}

// A name-less spec takes the client's process name, within the grammar; a negative client_pid (a
// failed LOCAL_PEERPID read) is kept as 0.
#[test]
fn fallback_names_and_negative_client_pid() {
    let mut d = D::new();
    d.ev(Event::Observed(Ok(true)));
    d.accept_from(1, -1);
    d.send_named(1, vec![acquire(1, HoldSpec::default())], "");
    d.accept_from(2, 4242);
    d.send_named(2, vec![acquire(1, HoldSpec::default())], "te\nster");
    d.accept_from(3, 4243);
    d.send_named(3, vec![acquire(1, HoldSpec::default())], &"é".repeat(40));
    let status = d.s().status();
    assert_eq!(status.holds[0].client_pid, 0);
    assert_eq!(status.holds[0].name, "pid 0");
    assert_eq!(status.holds[1].name, "tester");
    assert_eq!(status.holds[2].name, "é".repeat(32));
}

// Eof of a connection with holds (old T10): every hold on it goes with no reply, logged `ended
// reason=closed`, then Close; other connections' holds stay.
#[test]
fn eof_drops_every_hold_of_the_connection() {
    let mut d = D::new();
    d.foreign(1, HoldSpec::default());
    d.acquire(1, 2, HoldSpec::default(), true);
    d.foreign(2, HoldSpec::default());
    assert_eq!(
        d.ev(Event::Eof(ConnId(1))),
        [
            log("hold 1 ended reason=closed"),
            log("hold 2 ended reason=closed"),
            close(1)
        ]
    );
    assert_eq!(d.holds(), 1);
    assert!(!d.s().reg.conns.contains_key(&ConnId(1)));
}

// Eof of a waiting connection (old T11): removed.
#[test]
fn eof_of_waiting() {
    let mut d = D::new();
    d.accept(1);
    assert_eq!(d.ev(Event::Eof(ConnId(1))), [close(1)]);
    assert!(d.s().reg.conns.is_empty());
    assert_eq!(d.ev(Event::Eof(ConnId(1))), []);
}

// A read resolving `real = Unknown` (old T12): real := v, no override.
#[test]
fn unknown_is_resolved_without_override() {
    let (mut d, _) = D::start(false, Err(5));
    assert_eq!(d.s().own.real, Real::Unknown);
    assert!(!d.s().own.last_read_ok);
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(d.s().own.real, Real::Off);
    assert!(d.s().own.last_read_ok);
    assert_eq!(d.s().last_error, None);
}

// A 0 read after our own failed clear (old T12): `real` resolves, but the record waits for a
// confirmed clear (the old unsettled rule): Disabling writes before it gives the record up.
#[test]
fn after_failed_clear_record_waits_for_clear() {
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), false);
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(d.s().own.real, Real::Off);
    assert_eq!(d.wait(5), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::SetSleep(false)]);
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
}

// Override only in Active or foreign-Unowned (old T12, "our late clear"): in Disabling, a read of
// 0 after a read of 1 may be our own failed clear landing late, so a paused hold is not ended as
// an `override` (its client would never hold again). The record still waits for a confirmed
// clear.
#[test]
fn a_0_in_disabling_is_not_an_override() {
    let mut d = D::new();
    d.own_with(1, floor(0));
    d.ev(Event::Power(power(14, false)));
    d.foreign(2, resume());
    assert_eq!(d.holds(), 2);
    assert_eq!(
        quiet(d.ev(Event::Eof(ConnId(1)))),
        [close(1), Effect::SetSleep(false)]
    );
    assert_eq!(quiet(d.done(Op::SetSleep(false), false)), []);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.s().own.real, Real::On);
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(d.s().own.real, Real::Off);
    assert_eq!(d.holds(), 1);
    assert_eq!(d.wait(5), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::SetSleep(false)]);
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(d.holds(), 1);
}

// Override only in Active or foreign-Unowned: in the grace period a 0 may be a crashed run's late
// clear, so it ends neither a hold nor the grace; the grace end writes 0 once more.
#[test]
fn a_0_in_recovering_is_not_an_override() {
    let (mut d, _) = D::start(true, Ok(true));
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(
        d.own_state(),
        SleepOwnership::Recovering {
            until: at(20),
            lid: true
        }
    );
    assert_eq!(d.wait(20), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::SetSleep(false)]);
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
}

// Override only in Active or foreign-Unowned: a 0 read while our `SetSleep(true)` is in flight
// (Enabling(Set)) only updates the value; the hold stays and is told once the set is confirmed.
#[test]
fn a_0_in_enabling_set_is_not_an_override() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(d.holds(), 1);
    assert_eq!(d.own_state(), SleepOwnership::Enabling(Enabling::Set));
    assert_eq!(d.s().pending, Some(Op::SetSleep(true)));
    assert_eq!(quiet(d.done(Op::SetSleep(true), true)), [active(1, H)]);
}

// Override in Active (old T13): a 0 after our confirmed set ends every hold, Active or paused,
// with `override`; connections stay; the record is removed without another clear and the
// explicit sleep is not armed.
#[test]
fn external_clear_in_active_ends_every_hold() {
    let mut d = D::new();
    d.own_with(1, floor(0));
    d.ev(Event::Power(power(14, false)));
    d.foreign(2, resume());
    assert_eq!(
        d.ev(Event::Observed(Ok(false))),
        [
            log("override: SleepDisabled cleared outside caffeinate2; ended 2 holds"),
            ended(1, H, End::Override),
            log("hold 1 ended reason=override"),
            ended(2, H, End::Override),
            log("hold 2 ended reason=override"),
            Effect::RemoveRecord,
        ]
    );
    assert_eq!(d.s().own.real, Real::Off);
    assert_eq!(d.s().reg.conns.len(), 2);
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.s().lid.due, None);
}

// Override in foreign-Unowned: a 0 after a 1 not ours ends every hold, and nothing is written.
#[test]
fn external_clear_of_a_foreign_setting_ends_every_hold() {
    let mut d = D::new();
    d.foreign(1, HoldSpec::default());
    d.foreign(2, HoldSpec::default());
    assert_eq!(
        quiet(d.ev(Event::Observed(Ok(false)))),
        [ended(1, H, End::Override), ended(2, H, End::Override)]
    );
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
    assert_eq!(d.s().pending, None);
}

// Override during the grace period, once a reconnected hold's set is confirmed (old T13): the
// machine is Active then, so it is an override.
#[test]
fn override_after_reconnect_in_grace() {
    let (mut d, _) = D::start(true, Ok(true));
    d.hold(1, HoldSpec::default(), true);
    d.done(Op::SetSleep(true), true);
    assert_eq!(d.own_state(), SleepOwnership::Active);
    assert_eq!(
        quiet(d.ev(Event::Observed(Ok(false)))),
        [ended(1, H, End::Override), Effect::RemoveRecord]
    );
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
}

// A 1 read while the setting was off and nothing is ours (old T14): real := On, foreign.
#[test]
fn hand_set_is_foreign() {
    let mut d = D::new();
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.s().own.real, Real::On);
    assert!(!d.s().own.owned());
}

// A read matching `real` (old T15): nothing.
#[test]
fn matching_read_does_nothing() {
    let mut d = D::new();
    d.own(1);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
}

// A failed read (old T16): last_read_ok := false, real unchanged, read-failed logged once per run.
#[test]
fn failed_read() {
    let mut d = D::new();
    d.own(1);
    assert_eq!(
        d.ev(Event::Observed(Err(5))),
        [error("error: read-failed 0x00000005")]
    );
    assert_eq!(d.ev(Event::Observed(Err(5))), []);
    assert!(!d.s().own.last_read_ok);
    assert_eq!(d.s().own.real, Real::On);
    assert_eq!(d.s().status().sleep_disabled, None);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.s().last_error, None);
    assert_eq!(
        d.ev(Event::Observed(Err(5))),
        [error("error: read-failed 0x00000005")]
    );
}

// Power (old T17): update power, then L on every hold. A failed read never trips a floor and
// logs power-unreadable once.
#[test]
fn power_applies_limits() {
    let mut d = D::new();
    d.foreign(1, stopping());
    d.foreign(2, floor(0));
    assert_eq!(
        d.ev(Event::Power(Err(7))),
        [error("error: power-unreadable 0x00000007")]
    );
    assert_eq!(d.ev(Event::Power(Err(7))), []);
    assert_eq!(d.s().power, Power::Unknown);
    assert_eq!(
        d.ev(Event::Power(power(14, false))),
        [
            ended(1, H, End::Battery),
            log("hold 1 ended reason=battery")
        ]
    );
    assert_eq!(d.ev(Event::Power(power(1, false))), []);
    assert_eq!(d.s().last_error, None);
    assert_eq!(d.holds(), 1);
}

// Thermal (old T18): thermal := t, then L on every hold.
#[test]
fn thermal_applies_limits() {
    let mut d = D::new();
    d.foreign(1, stopping());
    let off = HoldSpec {
        thermal: false,
        ..HoldSpec::default()
    };
    d.foreign(2, off);
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Trapping)), []);
    assert_eq!(
        d.ev(Event::Thermal(ThermalLevel::Sleeping)),
        [
            ended(1, H, End::Thermal),
            log("hold 1 ended reason=thermal")
        ]
    );
    assert_eq!(d.holds(), 1);
}

// Done (old T21): continues the machine; a Done for an operation that is not pending is ignored.
#[test]
fn done_continues_and_ignores_strays() {
    let mut d = D::new();
    d.hold(1, HoldSpec::default(), false);
    assert_eq!(d.s().pending, Some(Op::ReadSetting));
    assert_eq!(d.done(Op::RemoveRecord, true), []);
    assert_eq!(d.done(Op::WriteRecord, true), []);
    assert_eq!(d.done(Op::ReadSetting, true), []);
    assert_eq!(d.s().pending, Some(Op::ReadSetting));
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::WriteRecord]);
    assert_eq!(d.done(Op::SetSleep(true), true), []);
    assert_eq!(d.done(Op::WriteRecord, true), [Effect::SetSleep(true)]);
}

// ---- Update, Release, duplicate ids

// Update: the deadline counts from now.
#[test]
fn update_deadline_counts_from_now() {
    let mut d = D::new();
    d.foreign(1, deadline(10));
    d.t += 5;
    assert_eq!(
        d.send(1, vec![update(H, deadline(10))]),
        [
            ok(1, H),
            log(
                "hold 1 updated uid=501 client_pid=4242 pid=- name=\"tester\" floor=15 thermal=1 resume=1 deadline=10"
            ),
        ]
    );
    let (_, _, h) = d.s().reg.holds().next().unwrap();
    assert_eq!(h.deadline, Some(at(15)));
    assert_eq!(h.deadline_wall, Some(WALL0 + 15));
    assert_eq!(d.wait(5), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.holds(), 1);
    assert_eq!(
        d.wait(5),
        [
            ended(1, H, End::Deadline),
            log("hold 1 ended reason=deadline")
        ]
    );
}

// Update re-applies the limits at once: a floor raised over the battery ends the hold, or pauses
// it with resume.
#[test]
fn update_reapplies_limits() {
    let mut d = D::new();
    d.ev(Event::Power(power(20, false)));
    d.foreign(1, HoldSpec::default());
    d.acquire(1, 2, HoldSpec::default(), true);
    assert_eq!(
        quiet(d.send(
            1,
            vec![update(
                H,
                HoldSpec {
                    floor: 30,
                    resume: false,
                    ..HoldSpec::default()
                }
            )]
        )),
        [ok(1, H), ended(1, H, End::Battery)]
    );
    let raised = HoldSpec {
        floor: 30,
        resume: true,
        ..HoldSpec::default()
    };
    assert_eq!(
        quiet(d.send(1, vec![update(2, raised)])),
        [ok(1, 2), paused(1, 2, Limit::Battery)]
    );
    assert_eq!(d.holds(), 1);
}

// Update of a paused hold that turns resume off: it ends with its pause's reason.
#[test]
fn update_paused_without_resume_ends_with_the_pause_reason() {
    let mut d = D::new();
    d.ev(Event::Power(power(14, false)));
    d.hold(1, resume(), true);
    assert_eq!(
        d.send(1, vec![update(H, stopping())]),
        [
            ok(1, H),
            log(
                "hold 1 updated uid=501 client_pid=4242 pid=- name=\"tester\" floor=15 thermal=1 resume=0 deadline=-"
            ),
            ended(1, H, End::Battery),
            log("hold 1 ended reason=battery"),
        ]
    );
    let mut d = D::new();
    d.ev(Event::Thermal(ThermalLevel::Sleeping));
    d.hold(1, resume(), true);
    assert_eq!(
        quiet(d.send(1, vec![update(H, stopping())])),
        [ok(1, H), ended(1, H, End::Thermal)]
    );
    assert_eq!(d.holds(), 0);
    assert!(d.s().reg.conns.contains_key(&ConnId(1)));
}

// Update or Release of a hold this connection does not have: refusal 9 unknown-hold, even when
// another connection has a hold of that id.
#[test]
fn unknown_hold_is_refused() {
    let mut d = D::new();
    d.foreign(1, HoldSpec::default());
    d.accept(2);
    assert_eq!(
        d.send(2, vec![update(H, HoldSpec::default()), release(H)]),
        [
            refused(2, Some(H), Refusal::UnknownHold),
            refused(2, Some(H), Refusal::UnknownHold)
        ]
    );
    assert_eq!(d.holds(), 1);
    assert!(d.s().reg.conns.contains_key(&ConnId(2)));
}

// Release: `Ended{released}`, the connection stays open, and the id may be used again.
#[test]
fn release_ends_the_hold_and_keeps_the_connection() {
    let mut d = D::new();
    d.own(1);
    assert_eq!(
        d.send(1, vec![release(H)]),
        [
            ended(1, H, End::Released),
            log("hold 1 ended reason=released"),
            Effect::SetSleep(false)
        ]
    );
    assert!(d.s().reg.conns.contains_key(&ConnId(1)));
    d.done(Op::SetSleep(false), true);
    d.done(Op::RemoveRecord, true);
    assert_eq!(
        quiet(d.acquire(1, H, HoldSpec::default(), false)),
        [ok(1, H), Effect::ReadSetting]
    );
    assert_eq!(d.s().lid.due, None, "a hold cancels the explicit sleep");
}

// Acquire of a live hold's id: refusal 10 duplicate-hold; the live hold is untouched.
#[test]
fn duplicate_hold_is_refused() {
    let mut d = D::new();
    d.accept(1);
    assert_eq!(
        quiet(d.read_then(
            1,
            vec![acquire(H, deadline(60)), acquire(H, HoldSpec::default())],
            true
        )),
        [
            ok(1, H),
            refused(1, Some(H), Refusal::DuplicateHold),
            active(1, H)
        ]
    );
    assert_eq!(d.holds(), 1);
    let (_, _, h) = d.s().reg.holds().next().unwrap();
    assert_eq!(h.deadline, Some(at(60)));
    // The same id on another connection is another hold.
    d.accept(2);
    assert_eq!(
        quiet(d.acquire(2, H, HoldSpec::default(), true)),
        [ok(2, H), active(2, H)]
    );
}

// ---- status subscriptions

// SubscribeStatus: the status at once, then again only when it changed; a subscriber keeps the
// daemon up and is never timed out.
#[test]
fn subscribe_pushes_status_only_on_change() {
    let mut d = D::new();
    d.accept(1);
    let s0 = proto::Status {
        sleep_disabled: Some(false),
        owned: false,
        battery: proto::Battery::Percent(80),
        draining: false,
        thermal: ThermalLevel::Nominal,
        error: None,
        unsupported: false,
        holds: Vec::new(),
    };
    assert_eq!(
        d.read_then(1, vec![Request::SubscribeStatus], false),
        [send(1, Message::Status(s0.clone()))]
    );
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Nominal)), []);
    assert_eq!(d.accept(2), [hello(2)]);
    let s1 = proto::Status {
        thermal: ThermalLevel::Heavy,
        ..s0
    };
    assert_eq!(
        d.ev(Event::Thermal(ThermalLevel::Heavy)),
        [send(1, Message::Status(s1))]
    );
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Heavy)), []);
    // A foreign hold on another connection: the 1 read, then the hold.
    assert!(matches!(
        &d.ev(Event::Observed(Ok(true)))[..],
        [Effect::Send(ConnId(1), Message::Status(s))] if s.sleep_disabled == Some(true)
    ));
    let fx = quiet(d.send(2, vec![acquire(H, HoldSpec::default())]));
    assert_eq!(fx[..2], [ok(2, H), active(2, H)]);
    assert!(matches!(
        &fx[2..],
        [Effect::Send(ConnId(1), Message::Status(s))] if s.holds.len() == 1
    ));
    // Nothing changed: nothing pushed, and the subscriber is neither timed out nor idle.
    d.ev(Event::Eof(ConnId(2)));
    for _ in 0..40 {
        let fx = d.wait(1);
        assert!(
            !fx.iter().any(|e| matches!(
                e,
                Effect::Exit(_) | Effect::Close(_) | Effect::Send(_, Message::Error { .. })
            )),
            "{fx:?}"
        );
    }
}

// The contract (module docs): the fallible effect is last. A subscriber's status push in the step
// that emits one must come before it.
#[test]
fn contract_status_push_precedes_the_fallible_effect() {
    let mut d = D::new();
    d.accept(1);
    d.read_then(1, vec![Request::SubscribeStatus], false);
    d.accept(2);
    d.ev(Event::Observed(Ok(false)));
    let fx = d.send(2, vec![acquire(H, HoldSpec::default())]);
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::Send(ConnId(1), Message::Status(_))))
    );
    assert_eq!(fx.last(), Some(&Effect::ReadSetting));
}

// The contract (module docs): the fallible effect is last. The `paused` told in the step whose
// pause gives the setting back must come before the clear.
#[test]
fn contract_paused_tell_precedes_the_clear() {
    let mut d = D::new();
    d.own_with(1, resume());
    let fx = d.ev(Event::Power(power(14, false)));
    assert_eq!(
        quiet(fx.clone()),
        [paused(1, H, Limit::Battery), Effect::SetSleep(false)]
    );
    assert_eq!(fallible(&fx), [Op::SetSleep(false)]);
}

// ---- interleaving while a SetSleep is pending

// Eof before the set's Done: no second fallible effect; once the set is confirmed, the machine
// gives it back at once.
#[test]
fn eof_while_set_pending() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    assert_eq!(
        d.ev(Event::Eof(ConnId(1))),
        [log("hold 1 ended reason=closed"), close(1)]
    );
    assert_eq!(d.s().pending, Some(Op::SetSleep(true)));
    assert_eq!(
        d.done(Op::SetSleep(true), true),
        [
            log("sleep disabled (record written)"),
            Effect::SetSleep(false)
        ]
    );
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
}

// Release before the set's Done: `Ended{released}` at once, nothing fallible.
#[test]
fn release_while_set_pending() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    assert_eq!(
        d.send(1, vec![release(H)]),
        [
            ended(1, H, End::Released),
            log("hold 1 ended reason=released")
        ]
    );
    assert_eq!(
        d.done(Op::SetSleep(true), true).last(),
        Some(&Effect::SetSleep(false))
    );
}

// Acquire before the set's Done (the event loop skips its pre-read): Ok, but no hold is told
// `active` until the set is confirmed, and then every Active hold is.
#[test]
fn acquire_while_set_pending_waits_for_done() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    assert!(d.s().writing());
    assert_eq!(d.accept(2), [hello(2)]);
    assert_eq!(
        quiet(d.send(2, vec![acquire(H, HoldSpec::default())])),
        [ok(2, H)]
    );
    assert_eq!(quiet(d.send(2, vec![Request::Status])).len(), 1);
    assert_eq!(
        quiet(d.done(Op::SetSleep(true), true)),
        [active(1, H), active(2, H)]
    );
}

// A failed set with a second hold acquired meanwhile: both Active holds end, and neither was ever
// told `active`.
#[test]
fn set_failure_after_interleaved_acquire() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    d.accept(2);
    d.send(2, vec![acquire(H, HoldSpec::default())]);
    assert_eq!(
        quiet(d.done(Op::SetSleep(true), false)),
        [
            ended(1, H, End::Error("set-failed".to_owned())),
            ended(2, H, End::Error("set-failed".to_owned())),
            Effect::SetSleep(false)
        ]
    );
}

// Ticks, power, thermal and lid events while the set is pending: no poll, no F7, nothing
// fallible; and `next_tick` never asks for a past time that a tick cannot act on (no spin).
#[test]
fn nothing_fallible_and_no_spin_while_set_pending() {
    let mut d = D::prod();
    d.up_to_set(1, HoldSpec::default());
    d.t += 70;
    assert_eq!(d.ev(Event::Tick), []);
    d.assert_no_spin();
    assert_eq!(d.ev(Event::Power(power(80, false))), []);
    d.assert_no_spin();
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Moderate)), []);
    assert_eq!(d.ev(Event::LidChanged(CLOSED)), []);
    d.assert_no_spin();
    assert_eq!(d.s().pending, Some(Op::SetSleep(true)));
    assert_eq!(quiet(d.done(Op::SetSleep(true), true)), [active(1, H)]);
    // The polls it held back are due now, and a tick acts on them.
    assert_eq!(d.next, Some(at(5)));
    assert_eq!(d.ev(Event::Tick), [Effect::ReadSetting]);
}

// The same while a clear is pending: the poll, the grace and the explicit sleep wait for it.
#[test]
fn no_spin_while_clear_pending() {
    let mut d = D::prod();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    assert_eq!(d.s().pending, Some(Op::SetSleep(false)));
    d.t += 40;
    assert_eq!(d.ev(Event::Tick), []);
    d.assert_no_spin();
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
}

// A deadline passing while the set is pending still ends the hold on the tick (F2 acts
// regardless), so its time counts.
#[test]
fn deadline_while_set_pending() {
    let mut d = D::prod();
    d.up_to_set(1, deadline(3));
    assert_eq!(d.next, Some(at(3)));
    assert_eq!(
        d.wait(3),
        [
            ended(1, H, End::Deadline),
            log("hold 1 ended reason=deadline")
        ]
    );
    d.assert_no_spin();
    assert_eq!(
        d.done(Op::SetSleep(true), true).last(),
        Some(&Effect::SetSleep(false))
    );
}

// Terminate while the set is pending: every hold ends at once, but the exit waits; the confirmed
// set is then cleared, never with the explicit sleep.
#[test]
fn terminate_while_set_pending() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    assert_eq!(
        d.ev(Event::Terminate),
        [
            ended(1, H, End::Shutdown),
            log("hold 1 ended reason=shutdown"),
            refused(1, None, Refusal::ShuttingDown),
            close(1),
        ]
    );
    assert_eq!(d.next, None);
    assert_eq!(
        d.done(Op::SetSleep(true), true),
        [
            log("sleep disabled (record written)"),
            Effect::SetSleep(false)
        ]
    );
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(
        d.done(Op::RemoveRecord, true),
        [
            log("sleep enabled (record removed)"),
            log("exiting reason=shutdown"),
            Effect::Exit(0)
        ]
    );
}

// ---- startup normalisation and the grace period

// No record → Unowned, whatever the setting.
#[test]
fn startup_without_record_is_unowned() {
    for real in [Ok(false), Ok(true), Err(5)] {
        let (d, fx) = D::start(false, real);
        assert_eq!(quiet(fx), []);
        assert!(!d.s().own.owned());
        assert_eq!(d.own_state(), SleepOwnership::Unowned);
    }
}

// A record with the setting on or unread → Recovering for 20 s, then a clear.
#[test]
fn startup_with_record_recovers_then_clears() {
    for real in [Ok(true), Err(5)] {
        let (mut d, fx) = D::start(true, real);
        assert_eq!(quiet(fx), []);
        assert!(d.s().own.owned());
        assert_eq!(
            d.own_state(),
            SleepOwnership::Recovering {
                until: at(20),
                lid: true
            }
        );
        assert_eq!(d.wait(19), [Effect::ReadSetting]);
        assert_eq!(d.ev(Event::Observed(Ok(true))), []);
        assert_eq!(d.wait(1), [Effect::SetSleep(false)]);
        assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    }
}

// A record that says `cleared` (our clear was confirmed, its removal failed, the daemon exited
// idle): a 1 found with it is the user's `pmset disablesleep 1`. Nothing is written, holds ride on
// it, and the record is only removed; the release writes nothing and never sleeps the Mac.
#[test]
fn startup_with_a_cleared_record_leaves_a_later_1_alone() {
    for real in [Ok(true), Ok(false), Err(5)] {
        let (mut d, fx) = D::start_with(Record::Cleared, real);
        assert_eq!(quiet(fx), [Effect::RemoveRecord], "{real:?}");
        assert_eq!(d.own_state(), SleepOwnership::Disabling(Disabling::Remove));
        assert_eq!(
            d.done(Op::RemoveRecord, true),
            [log("sleep enabled (record removed)")]
        );
        assert_eq!(d.own_state(), SleepOwnership::Unowned);
    }
    let (mut d, _) = D::start_with(Record::Cleared, Ok(true));
    d.done(Op::RemoveRecord, true);
    assert_eq!(
        quiet(d.foreign(1, HoldSpec::default())),
        [ok(1, H), active(1, H)]
    );
    let fx = d.ev(Event::Eof(ConnId(1)));
    assert_eq!(fallible(&fx), []);
    assert_eq!(d.s().lid.due, None);
    assert!(!d.s().own.owned());

    // A failed removal is retried like any other, and only while no hold wants sleep disabled.
    let (mut d, _) = D::start_with(Record::Cleared, Ok(true));
    assert_eq!(
        d.done(Op::RemoveRecord, false),
        [error("error: record-remove-failed 0xe00002c1")]
    );
    assert_eq!(d.own_state(), SleepOwnership::Unowned);
    assert_eq!(d.s().own.remove_retry, Some(at(5)));
}

// A `set` record from an earlier boot is trusted as ours (a crash, then a reboot; `SleepDisabled`
// persists across it): the grace and the clear follow as for this boot, and with the setting off
// the clear once more, as a client reconnecting in the grace would have made the record this
// boot's.
#[test]
fn startup_with_a_set_record_from_an_earlier_boot() {
    let earlier = Record::Set { this_boot: false };
    let (mut d, fx) = D::start_with(earlier, Ok(true));
    assert_eq!(quiet(fx), []);
    assert_eq!(
        d.own_state(),
        SleepOwnership::Recovering {
            until: at(20),
            lid: true
        }
    );
    d.wait(19);
    d.ev(Event::Observed(Ok(true)));
    assert_eq!(d.wait(1), [Effect::SetSleep(false)]);
    assert_eq!(d.own_state(), clear(true));

    let (mut d, fx) = D::start_with(earlier, Ok(false));
    assert_eq!(quiet(fx), [Effect::SetSleep(false)]);
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
}

// A record that cannot be read or parsed is trusted as `set` (a Mac left awake in a bag is the
// failure that matters most), but its clear never arms the explicit sleep.
#[test]
fn startup_with_an_unreadable_record_clears_without_the_sleep() {
    let (mut d, fx) = D::start_with(Record::Unreadable, Ok(true));
    assert_eq!(quiet(fx), []);
    assert_eq!(
        d.own_state(),
        SleepOwnership::Recovering {
            until: at(20),
            lid: false
        }
    );
    d.wait(19);
    d.ev(Event::Observed(Ok(true)));
    assert_eq!(d.wait(1), [Effect::SetSleep(false)]);
    assert_eq!(d.own_state(), clear(false));
    d.done(Op::SetSleep(false), true);
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.s().lid.due, None);

    let (_, fx) = D::start_with(Record::Unreadable, Ok(false));
    assert_eq!(quiet(fx), [Effect::SetSleep(false)]);
}

// Recovering: a client reconnecting within the grace writes 1 once as a barrier, then is Active;
// no 0 is ever written.
#[test]
fn reconnect_in_grace_writes_1_then_is_active() {
    let (mut d, _) = D::start(true, Ok(true));
    assert_eq!(
        quiet(d.hold(1, HoldSpec::default(), true)),
        [ok(1, H), Effect::SetSleep(true)]
    );
    assert_eq!(d.own_state(), SleepOwnership::Enabling(Enabling::Set));
    assert_eq!(quiet(d.done(Op::SetSleep(true), true)), [active(1, H)]);
    assert_eq!(d.own_state(), SleepOwnership::Active);
    assert_eq!(d.wait(20), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.wait(5), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
}

// A record with the setting off → cleared once more (no grace), then removed; the startup clear
// never arms the explicit sleep.
#[test]
fn startup_with_record_and_setting_off_clears_and_removes() {
    let (mut d, fx) = D::start(true, Ok(false));
    assert_eq!(quiet(fx), [Effect::SetSleep(false)]);
    assert_eq!(d.own_state(), clear(false));
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(
        d.done(Op::RemoveRecord, true),
        [log("sleep enabled (record removed)")]
    );
}

// The grace ends (old F3) with no client back: cleared then removed; the explicit sleep follows
// only when the setting was on.
#[test]
fn grace_end_clears_and_arms_the_sleep_only_if_on() {
    let (mut d, _) = D::start(true, Ok(true));
    assert_eq!(d.wait(19), [Effect::ReadSetting]);
    d.ev(Event::Observed(Ok(true)));
    assert!(matches!(d.own_state(), SleepOwnership::Recovering { .. }));
    assert_eq!(d.wait(1), [Effect::SetSleep(false)]);
    assert_eq!(d.own_state(), clear(true));
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.wait(2), [Effect::ReadLid]);

    let (mut d, _) = D::start(true, Ok(true));
    d.ev(Event::Observed(Ok(false)));
    d.wait(19);
    d.ev(Event::Observed(Ok(false)));
    assert_eq!(d.wait(1), [Effect::SetSleep(false)]);
    assert_eq!(d.own_state(), clear(false));
    d.done(Op::SetSleep(false), true);
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(d.wait(2), []);
}

// ---- tick duties

// F1: a connection that sent no request gets refusal 6 timeout 2 s after accept.
#[test]
fn f1_request_timeout() {
    let mut d = D::new();
    d.accept(1);
    assert_eq!(d.wait(1), []);
    assert_eq!(d.wait(1), [refused(1, None, Refusal::Timeout), close(1)]);
}

// F1 only for connections that sent nothing yet: one that sent any request is never timed out,
// with or without holds.
#[test]
fn f1_only_before_the_first_request() {
    let mut d = D::new();
    d.accept(1);
    d.read_then(1, vec![Request::Status], false);
    d.accept(2);
    d.send(2, vec![release(5)]);
    d.foreign(3, HoldSpec::default());
    d.send(3, vec![release(H)]);
    assert_eq!(d.accept(4), [hello(4)]);
    assert_eq!(d.wait(1), []);
    assert_eq!(d.wait(1), [refused(4, None, Refusal::Timeout), close(4)]);
    assert_eq!(d.s().reg.conns.len(), 3);
}

// F2: a hold whose deadline came gets `Ended{deadline}`; the connection stays.
#[test]
fn f2_deadline() {
    let mut d = D::new();
    d.foreign(1, deadline(20));
    assert_eq!(d.wait(19), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(
        d.wait(1),
        [
            ended(1, H, End::Deadline),
            log("hold 1 ended reason=deadline")
        ]
    );
    assert!(d.s().reg.conns.contains_key(&ConnId(1)));
}

// F4: L on every tick, which also ends pauses; a resumed hold reads the setting right before it
// takes ownership (the old fresh rule, now Enabling(Read)), so a `pmset disablesleep 1` typed
// during the pause stays the user's.
#[test]
fn f4_resume_reads_before_owning() {
    let mut d = D::new();
    d.ev(Event::Power(power(14, false)));
    d.hold(1, resume(), false);
    d.t += 30;
    assert_eq!(d.ev(Event::Power(power(80, true))), []);
    d.t += 28;
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(d.wait(2), [log("hold 1 resumed"), Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), [active(1, H)]);
    assert!(!d.s().own.owned());
}

// F5: the setting every 5 s while holding or owning; power every 60 s while holding; one fallible
// effect at a time.
#[test]
fn f5_polls() {
    let mut d = D::new();
    d.own(1);
    assert_eq!(d.wait(4), []);
    assert_eq!(d.wait(1), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.wait(55), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.next, Some(at(60)));
    assert_eq!(d.ev(Event::Tick), [Effect::ReadPower]);
    assert_eq!(d.ev(Event::Power(power(80, true))), []);
    assert_eq!(d.s().pending, None);
}

// F6: idle 30 s with nothing open or owned → Exit(0); idle counts from the last activity.
#[test]
fn f6_idle_exit() {
    let mut d = D::new();
    assert_eq!(d.wait(29), []);
    assert_eq!(d.wait(1), [log("exiting reason=idle"), Effect::Exit(0)]);
    let mut d = D::new();
    d.t += 10;
    d.accept(1);
    d.t += 5;
    d.ev(Event::Eof(ConnId(1)));
    assert_eq!(d.wait(29), []);
    assert_eq!(d.wait(1), [log("exiting reason=idle"), Effect::Exit(0)]);
}

// F6 while owned: a failed clear keeps the record, so the daemon stays up and retries.
#[test]
fn f6_owned_never_exits() {
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), false);
    assert_eq!(d.wait(60), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), [Effect::SetSleep(false)]);
    assert!(d.s().own.owned());
}

// F6 with a record removal still to retry: not owned, so the daemon exits after 30 s idle (a
// leftover record with the setting off is removed at the next start). A retry due at that tick
// runs first, so that nothing follows the Exit. Driven by its own `next_tick`, every removal
// failing.
#[test]
fn f6_exits_while_a_record_removal_keeps_failing() {
    let mut d = D::prod();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), true);
    d.done(Op::RemoveRecord, false);
    let mut exit = None;
    for _ in 0..40 {
        let next = d.next.expect("a timer");
        d.t = d.t.max(next.0.as_secs());
        let fx = d.ev(Event::Tick);
        if fx.contains(&Effect::ReadLid) {
            assert_eq!(d.ev(Event::Lid(OPEN)), []);
        }
        if fx.contains(&Effect::RemoveRecord) {
            d.done(Op::RemoveRecord, false);
        }
        if fx.contains(&Effect::Exit(0)) {
            assert_eq!(fx.last(), Some(&Effect::Exit(0)));
            exit = Some(d.t);
            break;
        }
    }
    assert_eq!(exit, Some(T0 + 30), "idle exit 30 s after the last hold");
}

// next_tick: the earliest of the timers; 1 s in DEV. A timer that has passed and that a tick
// cannot act on is left out, or the event loop would spin: a pause past its 60 s that cannot end
// yet (it waits for a `Power` change or the poll), and a remove retry that cannot run while a hold
// is Active.
#[test]
fn next_tick() {
    let mut d = D::new();
    d.ev(Event::Tick);
    assert_eq!(d.next, Some(at(1)));
    d.s_mut().dev = false;
    d.ev(Event::Tick);
    assert_eq!(d.next, Some(at(30)));
    d.accept(1);
    assert_eq!(d.next, Some(at(2)));
    d.read_then(1, vec![acquire(H, deadline(3))], true);
    assert_eq!(d.next, Some(at(3)));
    d.ev(Event::Terminate);
    assert_eq!(d.next, None);

    let mut d = D::prod();
    d.ev(Event::Power(power(14, false)));
    d.hold(1, resume(), false);
    assert_eq!(d.next, Some(at(5)));
    assert_eq!(d.wait(60), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(d.ev(Event::Tick), [Effect::ReadPower]);
    assert_eq!(d.ev(Event::Power(power(14, false))), []);
    assert_eq!(d.next, Some(at(65)));

    let mut d = D::prod();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), true);
    d.done(Op::RemoveRecord, false);
    d.foreign(2, HoldSpec::default());
    assert_eq!(d.wait(6), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.next, Some(at(11)));
    assert_eq!(
        quiet(d.ev(Event::Eof(ConnId(2)))),
        [close(2), Effect::RemoveRecord]
    );
}

// ---- terminate

// `Ended{shutdown}` per hold, then refusal 5 and Close per connection; the machine clears; Exit(0)
// once nothing is pending and nothing is owned.
#[test]
fn terminate_restores_sleep_and_exits_0() {
    let mut d = D::new();
    d.own(1);
    d.acquire(1, 2, HoldSpec::default(), true);
    d.accept(2);
    assert_eq!(
        d.ev(Event::Terminate),
        [
            ended(1, H, End::Shutdown),
            log("hold 1 ended reason=shutdown"),
            ended(1, 2, End::Shutdown),
            log("hold 2 ended reason=shutdown"),
            refused(1, None, Refusal::ShuttingDown),
            close(1),
            refused(2, None, Refusal::ShuttingDown),
            close(2),
            Effect::SetSleep(false),
        ]
    );
    assert!(d.s().stopping);
    assert_eq!(d.own_state(), clear(false));
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(
        d.done(Op::RemoveRecord, true),
        [
            log("sleep enabled (record removed)"),
            log("exiting reason=shutdown"),
            Effect::Exit(0),
        ]
    );
}

// A failed clear at terminate exits 1 and leaves the record for the next start.
#[test]
fn terminate_failed_clear_exits_1() {
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Terminate);
    assert_eq!(
        d.done(Op::SetSleep(false), false),
        [
            error("error: clear-failed 0xe00002c1"),
            log("exiting reason=shutdown"),
            Effect::Exit(1),
        ]
    );
    assert!(d.s().own.owned());
}

// Nothing owned → Exit(0) at once; a clear waiting for its retry is tried once more now.
#[test]
fn terminate_unowned_exits_at_once_and_retries_a_clear() {
    let mut d = D::new();
    assert_eq!(
        d.ev(Event::Terminate),
        [log("exiting reason=shutdown"), Effect::Exit(0)]
    );
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), false);
    assert_eq!(d.ev(Event::Terminate), [Effect::SetSleep(false)]);
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(d.s().lid.due, None, "terminate never sleeps the Mac");
}

// ---- the limits through step (L itself is tested in limits.rs)

// Admission on low battery: resume → Ok, then `paused battery`; without → refusal 3 for that
// hold, the connection stays.
#[test]
fn admission_on_low_battery() {
    let mut d = D::new();
    d.ev(Event::Power(power(14, false)));
    assert_eq!(
        d.hold(1, resume(), false),
        [
            ok(1, H),
            log(
                "hold 1 granted uid=501 client_pid=4242 pid=- name=\"tester\" floor=15 thermal=1 resume=1 deadline=-"
            ),
            log("hold 1 paused reason=battery battery=14 thermal=nominal"),
            paused(1, H, Limit::Battery),
        ]
    );
    assert_eq!(
        d.hold(2, stopping(), false),
        [refused(2, Some(H), Refusal::Battery)]
    );
    assert!(d.s().reg.conns.contains_key(&ConnId(2)));
}

// Admission when hot: resume → Ok, then `paused thermal`; without → refusal 4.
#[test]
fn admission_when_hot() {
    let mut d = D::new();
    d.ev(Event::Thermal(ThermalLevel::Sleeping));
    assert_eq!(
        quiet(d.hold(1, resume(), false)),
        [ok(1, H), paused(1, H, Limit::Thermal)]
    );
    assert_eq!(
        d.hold(2, stopping(), false),
        [refused(2, Some(H), Refusal::Thermal)]
    );
}

// With resume, a trip pauses an owned hold (`paused`, sleep re-enabled); the pause ends no earlier
// than 60 s after the trip, and the hold reads, then disables sleep again.
#[test]
fn pause_and_resume_an_owned_hold() {
    let mut d = D::new();
    d.own_with(1, resume());
    assert_eq!(
        d.ev(Event::Power(power(14, false))),
        [
            log("hold 1 paused reason=battery battery=14 thermal=nominal"),
            paused(1, H, Limit::Battery),
            Effect::SetSleep(false),
        ]
    );
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    assert_eq!(quiet(d.done(Op::RemoveRecord, true)), []);
    d.t += 10;
    d.ev(Event::Power(power(15, true)));
    d.t += 49;
    assert_eq!(d.ev(Event::Observed(Ok(false))), []);
    assert_eq!(d.wait(1), [log("hold 1 resumed"), Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::WriteRecord]);
}

// §4.2: a thermal pause with the lid closed (and closing it sleeps the Mac) stays paused past
// its 60 s though the Mac is cool again; the lid opening resumes it.
#[test]
fn sec4_2_thermal_pause_with_lid_closed_waits_for_the_lid() {
    let mut d = D::new();
    d.ev(Event::Thermal(ThermalLevel::Sleeping));
    assert_eq!(
        quiet(d.foreign(1, resume())),
        [ok(1, H), paused(1, H, Limit::Thermal)]
    );
    assert_eq!(d.ev(Event::LidChanged(CLOSED)), []);
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Nominal)), []);
    for _ in 0..12 {
        let mut fx = d.wait(10);
        let answer = d.answer(&fx, true);
        fx.extend(answer);
        fx.extend(d.settle(true));
        assert!(
            fx.iter()
                .all(|e| matches!(e, Effect::ReadSetting | Effect::ReadPower)),
            "{fx:?}"
        );
    }
    assert!(matches!(
        d.s().reg.holds().next().unwrap().2.state,
        HoldState::Paused { .. }
    ));
    assert_eq!(
        d.ev(Event::LidChanged(OPEN)),
        [log("hold 1 resumed"), active(1, H)]
    );
}

// §4.2: closed on an external display is not evidence of use (the Mac can dark-wake there, and a
// dark wake reads `nominal`): the pause holds however long it is cool, and resumes once the lid
// opens.
#[test]
fn sec4_2_thermal_pause_with_a_display_waits_for_the_lid() {
    let mut d = D::new();
    d.ev(Event::Thermal(ThermalLevel::Sleeping));
    assert_eq!(
        quiet(d.foreign(1, resume())),
        [ok(1, H), paused(1, H, Limit::Thermal)]
    );
    assert_eq!(d.ev(Event::LidChanged(DISPLAY)), []);
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Nominal)), []);
    for _ in 0..12 {
        let mut fx = d.wait(10);
        let answer = d.answer(&fx, true);
        fx.extend(answer);
        fx.extend(d.settle(true));
        assert!(
            fx.iter()
                .all(|e| matches!(e, Effect::ReadSetting | Effect::ReadPower)),
            "{fx:?}"
        );
    }
    assert!(matches!(
        d.s().reg.holds().next().unwrap().2.state,
        HoldState::Paused { .. }
    ));
    assert_eq!(
        d.ev(Event::LidChanged(OPEN)),
        [log("hold 1 resumed"), active(1, H)]
    );
}

// §4.2: a lid that cannot be read is not open. A thermal pause in a bag, cool and past its 60 s,
// stays paused when a clamshell message is followed by a failed read; a read of the lid open
// still resumes it.
#[test]
fn sec4_2_an_unknown_lid_is_not_evidence_of_use() {
    let mut d = D::new();
    d.ev(Event::Thermal(ThermalLevel::Sleeping));
    assert_eq!(
        quiet(d.foreign(1, resume())),
        [ok(1, H), paused(1, H, Limit::Thermal)]
    );
    assert_eq!(d.ev(Event::LidChanged(CLOSED)), []);
    assert_eq!(d.ev(Event::Thermal(ThermalLevel::Nominal)), []);
    d.t += 120;
    assert_eq!(d.ev(Event::LidChanged(UNKNOWN)), []);
    let mut fx = d.ev(Event::Tick);
    let answer = d.answer(&fx, true);
    fx.extend(answer);
    assert!(
        fx.iter()
            .all(|e| matches!(e, Effect::ReadSetting | Effect::ReadPower)),
        "{fx:?}"
    );
    assert!(matches!(
        d.s().reg.holds().next().unwrap().2.state,
        HoldState::Paused { .. }
    ));
    assert_eq!(
        d.ev(Event::LidChanged(OPEN)),
        [log("hold 1 resumed"), active(1, H)]
    );
}

// §4.2: an AC transition after the pause is evidence of use and resumes it, with the lid closed;
// one before the pause is not.
#[test]
fn sec4_2_ac_change_after_the_pause_resumes() {
    let mut d = D::new();
    d.ev(Event::Thermal(ThermalLevel::Sleeping));
    d.foreign(1, resume());
    d.ev(Event::LidChanged(CLOSED));
    d.ev(Event::Thermal(ThermalLevel::Nominal));
    d.t += 60;
    assert_eq!(d.ev(Event::Power(power(80, true))), [], "no change");
    assert_eq!(
        d.ev(Event::Power(power(80, false))),
        [log("hold 1 resumed"), active(1, H)]
    );

    // A change before the min pause still counts once it is over.
    let mut d = D::prod();
    d.ev(Event::Thermal(ThermalLevel::Sleeping));
    d.foreign(1, resume());
    d.ev(Event::LidChanged(CLOSED));
    d.ev(Event::Thermal(ThermalLevel::Nominal));
    d.t += 30;
    assert_eq!(d.ev(Event::Power(power(80, false))), []);
    d.t += 30;
    assert_eq!(
        d.ev(Event::Tick),
        [log("hold 1 resumed"), Effect::ReadSetting]
    );
    assert_eq!(d.ev(Event::Observed(Ok(true))), [active(1, H)]);

    // A change before the pause does not.
    let mut d = D::new();
    d.ev(Event::Power(power(80, false)));
    d.foreign(1, resume());
    d.t += 1;
    d.ev(Event::LidChanged(CLOSED));
    assert_eq!(
        quiet(d.ev(Event::Thermal(ThermalLevel::Sleeping))),
        [paused(1, H, Limit::Thermal)]
    );
    d.ev(Event::Thermal(ThermalLevel::Nominal));
    d.t += 61;
    d.ev(Event::Tick);
    d.ev(Event::Observed(Ok(true)));
    d.ev(Event::Tick);
    d.ev(Event::Power(power(80, false)));
    assert!(matches!(
        d.s().reg.holds().next().unwrap().2.state,
        HoldState::Paused { .. }
    ));
}

// §4.2: a battery pause still resumes on AC alone, lid closed or not.
#[test]
fn sec4_2_battery_pause_resumes_on_ac_alone() {
    let mut d = D::new();
    d.ev(Event::Power(power(14, false)));
    d.foreign(1, resume());
    d.ev(Event::LidChanged(CLOSED));
    d.t += 60;
    assert_eq!(
        d.ev(Event::Power(power(14, true))),
        [log("hold 1 resumed"), active(1, H)]
    );
}

// ---- explicit sleep (F7)

// The last hold ends with the lid closed: 2 s after the clear F7 reads the lid, and the closed
// lid sleeps the Mac. Idle exit still follows.
#[test]
fn f7_last_hold_ends_with_lid_closed_sleeps_after_2s() {
    let mut d = D::new();
    d.own_and_release(1);
    assert_eq!(d.s().lid.due, Some(at(2)));
    assert_eq!(d.next, Some(at(1)), "DEV ticks every second");
    assert_eq!(d.wait(1), []);
    assert_eq!(d.wait(1), [Effect::ReadLid]);
    assert_eq!(
        d.ev(Event::Lid(CLOSED)),
        [
            log("sleep requested (lid closed, no active hold)"),
            Effect::Sleep
        ]
    );
    assert_eq!(d.done(Op::Sleep, true), []);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(d.wait(27), []);
    assert_eq!(d.wait(1), [log("exiting reason=idle"), Effect::Exit(0)]);
}

// The lid is read when F7 comes due, not at the release: open then, no sleep.
#[test]
fn f7_lid_open_does_not_sleep() {
    let mut d = D::new();
    d.own_and_release(1);
    assert_eq!(d.wait(2), [Effect::ReadLid]);
    assert_eq!(d.ev(Event::Lid(OPEN)), []);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(d.wait(1), []);
}

// Closed with an external display (`AppleClamshellCausesSleep` false): no sleep.
#[test]
fn f7_clamshell_with_a_display_does_not_sleep() {
    let mut d = D::new();
    d.own_and_release(1);
    assert_eq!(d.wait(2), [Effect::ReadLid]);
    assert_eq!(d.ev(Event::Lid(DISPLAY)), []);
}

// A lid read that fails at F7: no sleep. The safe direction keeps the Mac as it is.
#[test]
fn f7_an_unknown_lid_does_not_sleep() {
    let mut d = D::new();
    d.own_and_release(1);
    assert_eq!(d.wait(2), [Effect::ReadLid]);
    assert_eq!(d.ev(Event::Lid(UNKNOWN)), []);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(d.s().lid.lid, UNKNOWN);
}

// A new hold within the 2 s cancels the sleep; its own release arms it again.
#[test]
fn f7_a_new_hold_within_2s_cancels_the_sleep() {
    let mut d = D::new();
    d.own_and_release(1);
    d.t += 1;
    d.own(2);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(d.wait(1), []);
    assert_eq!(d.wait(1), []);
    d.ev(Event::Eof(ConnId(2)));
    d.done(Op::SetSleep(false), true);
    assert_eq!(d.s().lid.due, Some(at(5)));
}

// A battery trip pauses the only Active hold: lid-closed mode ends, so the closed Mac sleeps
// though the paused hold stays.
#[test]
fn f7_a_battery_trip_with_lid_closed_sleeps() {
    let mut d = D::new();
    d.own_with(1, resume());
    assert_eq!(
        quiet(d.ev(Event::Power(power(14, false)))),
        [paused(1, H, Limit::Battery), Effect::SetSleep(false)]
    );
    d.done(Op::SetSleep(false), true);
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.wait(2), [Effect::ReadLid]);
    assert_eq!(quiet(d.ev(Event::Lid(CLOSED))), [Effect::Sleep]);
    assert_eq!(d.holds(), 1);
}

// The heat rule ending the only hold is the last hold ending too.
#[test]
fn f7_a_thermal_end_with_lid_closed_sleeps() {
    let mut d = D::new();
    d.own_with(1, stopping());
    assert_eq!(
        quiet(d.ev(Event::Thermal(ThermalLevel::Sleeping))),
        [ended(1, H, End::Thermal), Effect::SetSleep(false)]
    );
    d.done(Op::SetSleep(false), true);
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.wait(2), [Effect::ReadLid]);
    assert_eq!(quiet(d.ev(Event::Lid(CLOSED))), [Effect::Sleep]);
}

// A clear that failed and is retried arms the sleep only once it is confirmed.
#[test]
fn f7_waits_for_a_confirmed_clear() {
    let mut d = D::new();
    d.own(1);
    d.ev(Event::Eof(ConnId(1)));
    d.done(Op::SetSleep(false), false);
    assert_eq!(d.s().lid.due, None);
    assert_eq!(d.wait(5), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(true))), [Effect::SetSleep(false)]);
    d.done(Op::SetSleep(false), true);
    assert_eq!(d.s().lid.due, Some(at(7)));
}

// §4.1: no sleep when lid-closed mode was not ours to end: a `pmset disablesleep 1` seen within
// the 2 s, a foreign hold, Terminate, an override, and the startup clear.
#[test]
fn f7_does_not_sleep_when_lid_closed_mode_was_not_ours_to_end() {
    let mut d = D::new();
    d.own_and_release(1);
    d.t += 1;
    assert_eq!(d.ev(Event::Observed(Ok(true))), []);
    assert_eq!(d.wait(1), []);
    assert_eq!(d.s().lid.due, None);

    let mut d = D::new();
    d.foreign(1, HoldSpec::default());
    d.ev(Event::Eof(ConnId(1)));
    assert_eq!(d.s().lid.due, None);

    let mut d = D::new();
    d.own(1);
    d.ev(Event::Terminate);
    assert_eq!(d.s().lid.due, None);
    d.done(Op::SetSleep(false), true);
    assert_eq!(d.s().lid.due, None);

    let mut d = D::new();
    d.own(1);
    d.ev(Event::Observed(Ok(false)));
    d.done(Op::RemoveRecord, true);
    assert_eq!(d.s().lid.due, None);

    let (mut d, _) = D::start(true, Ok(false));
    d.done(Op::SetSleep(false), true);
    assert_eq!(d.s().lid.due, None);
}

// §4.1: a failed `SetSleep(true)` never leads to `ReadLid` or `Sleep`, even with the lid closed:
// lid-closed mode was never confirmed.
#[test]
fn f7_a_failed_set_never_sleeps() {
    let mut d = D::new();
    d.ev(Event::LidChanged(CLOSED));
    d.up_to_set(1, HoldSpec::default());
    d.done(Op::SetSleep(true), false);
    assert_eq!(d.done(Op::SetSleep(false), true), [Effect::RemoveRecord]);
    d.done(Op::RemoveRecord, true);
    for _ in 0..40 {
        let fx = d.wait(1);
        assert!(
            !fx.contains(&Effect::ReadLid) && !fx.contains(&Effect::Sleep),
            "{fx:?}"
        );
        if fx.contains(&Effect::Exit(0)) {
            break;
        }
    }
}

// A failed set whose clear also fails and is retried: still no sleep once the retry is confirmed.
#[test]
fn f7_a_failed_set_then_retried_clear_never_sleeps() {
    let mut d = D::new();
    d.up_to_set(1, HoldSpec::default());
    d.done(Op::SetSleep(true), false);
    d.done(Op::SetSleep(false), false);
    assert_eq!(d.wait(5), [Effect::ReadSetting]);
    assert_eq!(d.ev(Event::Observed(Ok(false))), [Effect::SetSleep(false)]);
    d.done(Op::SetSleep(false), true);
    assert_eq!(d.s().lid.due, None);
}

// A `Lid` that F7 did not ask for only updates the lid.
#[test]
fn f7_unasked_lid_read_does_not_sleep() {
    let mut d = D::new();
    assert_eq!(d.ev(Event::Lid(CLOSED)), []);
    assert_eq!(d.s().lid.lid, CLOSED);
}

// A refused sleep is logged as an error; nothing retries it.
#[test]
fn f7_a_refused_sleep_is_logged() {
    let mut d = D::new();
    d.own_and_release(1);
    d.wait(2);
    d.ev(Event::Lid(CLOSED));
    assert_eq!(
        d.done(Op::Sleep, false),
        [error("error: sleep-failed 0xe00002c1")]
    );
    assert_eq!(d.s().last_error, None);
    assert_eq!(d.wait(1), []);
}

// ---- Config

// `Config::default()` holds the values the binaries run with.
#[test]
fn config_defaults() {
    let c = Config::default();
    let s = Duration::from_secs;
    assert_eq!(c.request_timeout, s(2));
    assert_eq!(c.grace, s(20));
    assert_eq!(c.retry, s(5));
    assert_eq!(c.idle_exit, s(30));
    assert_eq!(c.setting_poll, s(5));
    assert_eq!(c.power_poll, s(60));
    assert_eq!(c.min_pause, s(60));
    assert_eq!(c.dev_tick, s(1));
    assert_eq!(c.lid_sleep_delay, s(2));
    assert_eq!(c.max_connections, 64);
    assert_eq!(c.max_holds, 64);
}

// A short Config shortens the timers, here the grace.
#[test]
fn short_config() {
    let inst = Instance::dev(Path::new("/tmp/caffeinate2-step"));
    let config = Config {
        grace: Duration::from_millis(200),
        min_pause: Duration::from_millis(100),
        ..Config::default()
    };
    let now = Now {
        mono: Mono(Duration::from_secs(T0)),
        wall: WALL0,
    };
    let s = State::new(config, &inst);
    let startup = Event::Startup {
        record: Record::Set { this_boot: true },
        real: Ok(true),
        power: power(80, true),
        thermal: ThermalLevel::Nominal,
        lid: OPEN,
        writable: true,
    };
    let (s, _, next) = step(s, startup, now);
    assert_eq!(next, Some(now.mono + Duration::from_millis(200)));
    let later = Now {
        mono: now.mono + Duration::from_millis(200),
        wall: WALL0,
    };
    let (_, fx, _) = step(s, Event::Tick, later);
    assert_eq!(fx, [Effect::SetSleep(false)]);
}

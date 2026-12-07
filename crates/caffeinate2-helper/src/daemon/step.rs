//! The pure daemon state machine `step(State, Event, Now) -> (State, Vec<Effect>, Option<Mono>)`:
//! the events and effects, the composition of its parts, the tick duties, terminate, and
//! `Config` with the default time constants. No I/O, clocks or globals.
//!
//! The parts:
//! - [`HoldRegistry`](super::registry): connections and their holds, and the requests on them.
//! - [`OwnershipFsm`](super::ownership): who owns `SleepDisabled`; the only emitter of
//!   `WriteRecord`, `SetSleep` and `RemoveRecord`.
//! - [`LidSleepController`](super::lid): the explicit sleep, and the lid for the limits.
//! - The limits L (`limits`) on every hold.
//!
//! Every step handles its event, then, while nothing is pending, lets the ownership machine act
//! on `want` (some hold is Active), then tells the holds their state: `active` only once the
//! setting is really on, and not while a write of ours is in flight.
//!
//! Tick duties, in order:
//! - F1 a connection that sent no request within 2 s gets refusal 6 `timeout` and is closed.
//! - F2 a hold past its deadline ends with `deadline`.
//! - F4 apply L to every hold, which also ends pauses.
//! - F5 polls: the setting every 5 s while holding or owning, power every 60 s while holding
//!   (with the thermal level and the lid, when their notifications are missing).
//!   The setting has no public change notification: `pmset disablesleep` writes it through
//!   `SCPreferences` to `/Library/Preferences/com.apple.PowerManagement.plist`, which is rewritten
//!   for many unrelated reasons, and `SleepDisabled` is not in the dynamic store's power keys. So
//!   it is polled, and only while it matters; idle, nothing runs.
//! - F6 idle exit: running, with nothing open, owned or pending, for 30 s.
//! - F7 the explicit sleep comes due (`lid`).
//!
//! Contract with the event loop: a `step` emits at most one fallible effect, always last, and
//! records it in `pending`; its result (`Done`, `Observed`, `Power` or `Lid`) comes back as an
//! event. Every result but `SetSleep`'s comes back next, before any other event. `SetSleep` reads
//! back on timers (up to ~0.9 s), so other events may come in between; while it is pending no
//! other fallible effect is emitted, polls and F7 wait, and no hold is told `active`.

use std::time::Duration;

use super::lid::LidSleepController;
use super::limits::{Env, LimitAction, admission, limit_action};
use super::ownership::{Disabling, OwnershipFsm, Real, Seen, SleepOwnership, Written};
use super::record::Record;
use super::registry::{Conn, Hold, HoldRegistry, HoldState, Told};
use caffeinate2_ipc::proto::{
    self, End, Greeting, HoldId, HoldSpec, Limit, Message, Refusal, Request, StatusHold,
};
pub use caffeinate2_sys::clock::Mono;
use caffeinate2_sys::paths::{Instance, InstanceKind};
use caffeinate2_sys::system::{self, ThermalLevel};
pub use caffeinate2_sys::system::{Level, Lid};

/// The time of an event: `mono` for every deadline and dwell, `wall` (Unix seconds) for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    /// `CLOCK_MONOTONIC_RAW`.
    pub mono: Mono,
    /// Unix seconds.
    pub wall: u64,
}

/// The event loop's name for an accepted connection; never reused within a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnId(pub u64);

/// The time constants and the limits. The binaries use `Config::default()`; in-process tests
/// shorten them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Config {
    /// F1: a connection without a request is refused after this (2 s).
    pub request_timeout: Duration,
    /// Grace for clients to reconnect after a restart with the record present (20 s).
    pub grace: Duration,
    /// Retry of a failed clear or record removal (5 s).
    pub retry: Duration,
    /// F6: exit after this long idle (30 s).
    pub idle_exit: Duration,
    /// F5: read the setting this often while holding or owning (5 s).
    pub setting_poll: Duration,
    /// F5: read power this often while holding (60 s).
    pub power_poll: Duration,
    /// L: the shortest pause before a hold resumes (60 s).
    pub min_pause: Duration,
    /// The longest gap between ticks of a DEV instance, so its fake files are noticed (1 s).
    pub dev_tick: Duration,
    /// F7: the explicit sleep waits this long after the clear (2 s).
    pub lid_sleep_delay: Duration,
    /// Connections at once (64); more are refused with `busy`.
    pub max_connections: usize,
    /// Holds at once over all connections (64); more are refused with `busy`.
    pub max_holds: usize,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            request_timeout: Duration::from_secs(2),
            grace: Duration::from_secs(20),
            retry: Duration::from_secs(5),
            idle_exit: Duration::from_secs(30),
            setting_poll: Duration::from_secs(5),
            power_poll: Duration::from_secs(60),
            min_pause: Duration::from_secs(60),
            dev_tick: Duration::from_secs(1),
            lid_sleep_delay: Duration::from_secs(2),
            max_connections: 64,
            max_holds: 64,
        }
    }
}

/// A fallible effect, as recorded in `pending` and named in `Done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    /// Write the ownership record.
    WriteRecord,
    /// Set `SleepDisabled` through the SPI, then read it back.
    SetSleep(bool),
    /// Remove the ownership record.
    RemoveRecord,
    /// Read `SleepDisabled`; the result is `Observed`.
    ReadSetting,
    /// Read power; the result is `Power`.
    ReadPower,
    /// Read the lid; the result is `Lid`.
    ReadLid,
    /// Ask macOS to sleep now (`IOPMSleepSystem`).
    Sleep,
}

/// What `step` reacts to. Error payloads are the OS's code, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Once, first: what the record says (`record::found`), and the startup reads.
    Startup {
        record: Record,
        /// The setting, or the read's error.
        real: Result<bool, u32>,
        power: Result<system::Power, u32>,
        /// The thermal level (`nominal` when it cannot be read).
        thermal: ThermalLevel,
        lid: Lid,
        /// The platform can write `SleepDisabled` (`Platform::writable`); without it every hold
        /// is refused with `unsupported`.
        writable: bool,
    },
    /// The listener accepted `conn`; `admitted` is the result of the peer check (`peer`).
    Accept {
        conn: ConnId,
        /// `LOCAL_PEERCRED`'s uid.
        uid: u32,
        /// `LOCAL_PEERPID`, 0 when unreadable; display only.
        client_pid: i32,
        admitted: bool,
    },
    /// Every whole frame read from `conn` at once, each decoded and in the grammar.
    Requests {
        conn: ConnId,
        requests: Vec<Request>,
        /// `proc_name(client_pid)`, a hold's name when its spec has none; empty when no request
        /// in the batch needs it. The event loop reads it so that `step` stays pure.
        client_name: String,
    },
    /// A frame from `conn` outside the grammar, among the frames read at once: none of them is
    /// applied, and the connection is refused.
    BadFrame { conn: ConnId, why: String },
    /// EOF, or a read or write error.
    Eof(ConnId),
    /// A read of the setting: the `ReadSetting` result, a pre-read or a poll.
    Observed(Result<bool, u32>),
    /// A power read: the notification, or the `ReadPower` result.
    Power(Result<system::Power, u32>),
    /// A thermal-pressure notification. A failed read sends nothing and keeps the last level.
    Thermal(ThermalLevel),
    /// The lid changed (the clamshell notification, or DEV's fake).
    LidChanged(Lid),
    /// The `ReadLid` result.
    Lid(Lid),
    /// A timer `step` asked for came due.
    Tick,
    /// SIGTERM or SIGINT.
    Terminate,
    /// The result of `WriteRecord`, `SetSleep`, `RemoveRecord` or `Sleep`.
    Done { op: Op, result: Result<(), u32> },
}

/// What the event loop does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Fallible: write the record.
    WriteRecord,
    /// Fallible: remove the record.
    RemoveRecord,
    /// Fallible: set `SleepDisabled`, then read it back.
    SetSleep(bool),
    /// Fallible: read `SleepDisabled` and deliver `Observed`.
    ReadSetting,
    /// Fallible: read power and deliver `Power`.
    ReadPower,
    /// Fallible: read the lid and deliver `Lid`.
    ReadLid,
    /// Fallible: put the Mac to sleep.
    Sleep,
    /// Queue this message on the connection.
    Send(ConnId, Message),
    /// Close the connection once its output is written, or after 2 s.
    Close(ConnId),
    /// One log line.
    Log(Level, String),
    /// Exit the process with this status.
    Exit(u8),
}

impl Effect {
    /// The fallible effect this is, if it is one.
    #[must_use]
    pub const fn op(&self) -> Option<Op> {
        match self {
            Effect::WriteRecord => Some(Op::WriteRecord),
            Effect::RemoveRecord => Some(Op::RemoveRecord),
            Effect::SetSleep(v) => Some(Op::SetSleep(*v)),
            Effect::ReadSetting => Some(Op::ReadSetting),
            Effect::ReadPower => Some(Op::ReadPower),
            Effect::ReadLid => Some(Op::ReadLid),
            Effect::Sleep => Some(Op::Sleep),
            Effect::Send(..) | Effect::Close(_) | Effect::Log(..) | Effect::Exit(_) => None,
        }
    }

    const fn of(op: Op) -> Effect {
        match op {
            Op::WriteRecord => Effect::WriteRecord,
            Op::SetSleep(v) => Effect::SetSleep(v),
            Op::RemoveRecord => Effect::RemoveRecord,
            Op::ReadSetting => Effect::ReadSetting,
            Op::ReadPower => Effect::ReadPower,
            Op::ReadLid => Effect::ReadLid,
            Op::Sleep => Effect::Sleep,
        }
    }
}

/// The battery as the daemon last read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Power {
    /// The last read failed.
    Unknown,
    /// No internal battery.
    Absent,
    Battery {
        pct: u8,
        on_ac: bool,
    },
}

/// The `last_error` tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Failure {
    RecordWriteFailed,
    SetFailed,
    ClearFailed,
    RecordRemoveFailed,
    ReadFailed,
    PowerUnreadable,
}

impl Failure {
    pub(super) const fn token(self) -> &'static str {
        match self {
            Failure::RecordWriteFailed => "record-write-failed",
            Failure::SetFailed => "set-failed",
            Failure::ClearFailed => "clear-failed",
            Failure::RecordRemoveFailed => "record-remove-failed",
            Failure::ReadFailed => "read-failed",
            Failure::PowerUnreadable => "power-unreadable",
        }
    }
}

/// The daemon's whole state. Opaque to the event loop, which only threads it through [`step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub(super) config: Config,
    pub(super) greeting: Greeting,
    pub(super) dev: bool,
    /// `Terminate` came: every hold is over and the daemon exits once nothing is pending.
    pub(super) stopping: bool,
    pub(super) own: OwnershipFsm,
    pub(super) reg: HoldRegistry,
    pub(super) lid: LidSleepController,
    pub(super) pending: Option<Op>,
    pub(super) power: Power,
    pub(super) thermal: ThermalLevel,
    pub(super) last_activity: Mono,
    pub(super) last_error: Option<Failure>,
    /// This macOS cannot write `SleepDisabled`: every `Acquire` is refused with `unsupported`.
    pub(super) unsupported: bool,
    /// When the setting and power were last read, for the F5 polls.
    pub(super) read_at: Mono,
    pub(super) power_at: Mono,
}

impl State {
    /// The state before `Startup`, for `inst`, greeting with this build's id.
    #[must_use]
    pub fn new(config: Config, inst: &Instance) -> State {
        State {
            config,
            greeting: Greeting::ours(inst.name()),
            dev: matches!(inst.kind, InstanceKind::Dev { .. }),
            stopping: false,
            own: OwnershipFsm::new(),
            reg: HoldRegistry::new(),
            lid: LidSleepController::new(),
            pending: None,
            power: Power::Unknown,
            thermal: ThermalLevel::Nominal,
            last_activity: Mono(Duration::ZERO),
            last_error: None,
            unsupported: false,
            read_at: Mono(Duration::ZERO),
            power_at: Mono(Duration::ZERO),
        }
    }

    /// The greeting every connection gets first.
    #[must_use]
    pub fn greeting(&self) -> &Greeting {
        &self.greeting
    }

    /// A `SetSleep` is in flight: the event loop skips its pre-reads.
    #[must_use]
    pub const fn writing(&self) -> bool {
        matches!(self.pending, Some(Op::SetSleep(_)))
    }
}

/// One transition: the new state, the effects to run in order, and when to tick next.
#[must_use]
pub fn step(mut s: State, e: Event, now: Now) -> (State, Vec<Effect>, Option<Mono>) {
    let mut fx = Vec::new();
    let lively_before = s.lively();
    match e {
        Event::Startup {
            record,
            real,
            power,
            thermal,
            lid,
            writable,
        } => {
            s.startup(record, real, power, thermal, lid, now, &mut fx);
            s.unsupported = !writable;
            if !writable {
                fx.push(Effect::Log(
                    Level::Error,
                    "error: unsupported: this macOS has no IOPMSetSystemPowerSetting; every hold \
                     is refused"
                        .to_owned(),
                ));
            }
        }
        Event::Accept {
            conn,
            uid,
            client_pid,
            admitted,
        } => s.accept(conn, uid, client_pid, admitted, now, &mut fx),
        Event::Requests {
            conn,
            requests,
            client_name,
        } => s.requests(conn, requests, &client_name, now, &mut fx),
        Event::BadFrame { conn, why } => s.bad_frame(conn, &why, &mut fx),
        Event::Eof(conn) => s.reg.drop_conn(conn, "closed", &mut fx),
        Event::Observed(r) => s.observed(r, now, &mut fx),
        Event::Power(r) => {
            if s.pending == Some(Op::ReadPower) {
                s.pending = None;
            }
            s.read_power(r, now, &mut fx);
            s.apply_limits(now, &mut fx);
        }
        Event::Thermal(t) => {
            s.thermal = t;
            s.apply_limits(now, &mut fx);
        }
        Event::LidChanged(lid) => {
            s.lid.lid = lid;
            s.apply_limits(now, &mut fx);
        }
        Event::Lid(lid) => s.lid_read(lid, now, &mut fx),
        Event::Tick => s.tick(now, &mut fx),
        Event::Terminate => s.terminate(&mut fx),
        Event::Done { op, result } => s.done(op, result, now, &mut fx),
    }
    if s.reg.want() {
        s.lid.cancel();
    }
    if s.pending.is_none()
        && let Some(op) = s.own.reconcile(s.reg.want(), s.stopping, now.mono)
    {
        s.emit(op, &mut fx);
    }
    s.tell(&mut fx);
    if s.stopping && s.pending.is_none() {
        fx.push(Effect::Log(
            Level::Info,
            "exiting reason=shutdown".to_owned(),
        ));
        fx.push(Effect::Exit(u8::from(s.own.owned())));
    }
    s.push_status(&mut fx);
    // F6's 30 s count from the last moment anything was open or owned, not only from an accept.
    if lively_before || s.lively() {
        s.last_activity = now.mono;
    }
    // Telling and status come after the handler's or the machine's fallible effect; the event
    // loop runs that effect last, after queueing the messages.
    if let Some(i) = fx.iter().position(|f| f.op().is_some()) {
        let op = fx.remove(i);
        fx.push(op);
    }
    debug_assert!(
        {
            let fallible: Vec<Op> = fx.iter().filter_map(Effect::op).collect();
            fallible.len() <= 1
                && fallible.first().is_none_or(|&op| {
                    s.pending == Some(op) && fx.last().and_then(Effect::op) == Some(op)
                })
        },
        "a step emits at most one fallible effect, last, and records it in pending"
    );
    let next = s.next_tick(now);
    (s, fx, next)
}

impl State {
    /// Something keeps the daemon from its idle exit: a connection waiting for its request, a
    /// hold, a status subscription, or the setting not left alone. A retry of a failed record
    /// removal is not: a record that can never be removed must not keep the daemon up.
    fn lively(&self) -> bool {
        let retrying = self.own.own == SleepOwnership::Disabling(Disabling::Remove)
            && self.own.remove_retry.is_some();
        self.reg
            .conns
            .values()
            .any(|c| !c.requested || !c.holds.is_empty() || c.subscribed.is_some())
            || (self.own.own != SleepOwnership::Unowned && !retrying)
    }

    fn env(&self) -> Env {
        Env {
            power: self.power,
            thermal: self.thermal,
            lid_open: self.lid.lid == Lid::Open,
            ac_changed_at: self.lid.ac_changed_at,
        }
    }

    fn emit(&mut self, op: Op, fx: &mut Vec<Effect>) {
        self.pending = Some(op);
        fx.push(Effect::of(op));
    }

    /// Records a failure; the error line is logged once per run of the same failure.
    fn fail(&mut self, f: Failure, code: u32, fx: &mut Vec<Effect>) {
        if self.last_error != Some(f) {
            fx.push(Effect::Log(
                Level::Error,
                format!("error: {} 0x{code:08x}", f.token()),
            ));
        }
        self.last_error = Some(f);
    }

    fn recover(&mut self, fs: &[Failure]) {
        if self.last_error.is_some_and(|f| fs.contains(&f)) {
            self.last_error = None;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the startup reads; bundling them would only move the list"
    )]
    fn startup(
        &mut self,
        record: Record,
        real: Result<bool, u32>,
        power: Result<system::Power, u32>,
        thermal: ThermalLevel,
        lid: Lid,
        now: Now,
        fx: &mut Vec<Effect>,
    ) {
        self.own.startup(record, real, now.mono, self.config.grace);
        fx.push(Effect::Log(
            Level::Info,
            format!(
                "started instance={} version={} build={} record={} sleep_disabled={}",
                self.greeting.instance,
                self.greeting.version,
                short_build(&self.greeting.build),
                record.name(),
                match self.own.real {
                    Real::Off => "0",
                    Real::On => "1",
                    Real::Unknown => "unknown",
                },
            ),
        ));
        if let Err(code) = real {
            self.fail(Failure::ReadFailed, code, fx);
        }
        self.read_power(power, now, fx);
        self.thermal = thermal;
        self.lid.lid = lid;
        self.read_at = now.mono;
        self.last_activity = now.mono;
    }

    /// Greets, then refuses the connection or admits it. A refusal comes after the greeting, so
    /// a client can tell it from a stranger.
    fn accept(
        &mut self,
        conn: ConnId,
        uid: u32,
        client_pid: i32,
        admitted: bool,
        now: Now,
        fx: &mut Vec<Effect>,
    ) {
        if self.reg.conns.contains_key(&conn) {
            return;
        }
        fx.push(Effect::Send(conn, Message::Hello(self.greeting.clone())));
        let refusal = if !admitted {
            Some(Refusal::Forbidden)
        } else if self.reg.conns.len() >= self.config.max_connections {
            Some(Refusal::Busy)
        } else if self.stopping {
            Some(Refusal::ShuttingDown)
        } else {
            None
        };
        if let Some(r) = refusal {
            fx.push(Effect::Send(conn, r.message(None)));
            fx.push(Effect::Close(conn));
        } else {
            self.reg.conns.insert(
                conn,
                Conn {
                    uid,
                    client_pid: client_pid.max(0),
                    accepted: now.mono,
                    requested: false,
                    subscribed: None,
                    holds: std::collections::BTreeMap::new(),
                },
            );
        }
    }

    /// A batch of requests, in order.
    fn requests(
        &mut self,
        conn: ConnId,
        requests: Vec<Request>,
        client_name: &str,
        now: Now,
        fx: &mut Vec<Effect>,
    ) {
        let Some(c) = self.reg.conns.get_mut(&conn) else {
            return;
        };
        c.requested = true;
        for r in requests {
            match r {
                Request::Status => {
                    fx.push(Effect::Send(conn, Message::Status(self.status())));
                }
                Request::SubscribeStatus => {
                    let status = self.status();
                    fx.push(Effect::Send(conn, Message::Status(status.clone())));
                    if let Some(c) = self.reg.conns.get_mut(&conn) {
                        c.subscribed = Some(status);
                    }
                }
                Request::Acquire { hold, spec } => {
                    self.acquire(conn, hold, spec, client_name, now, fx);
                }
                Request::Update { hold, spec } => {
                    self.update(conn, hold, spec, client_name, now, fx);
                }
                Request::Release { hold } => self.release(conn, hold, fx),
            }
        }
    }

    /// A new hold: refused when the name is taken, this macOS cannot write the setting, the
    /// setting is unreadable, the daemon full or a limit already hit (as if it were Active);
    /// otherwise `Ok` and recorded.
    fn acquire(
        &mut self,
        conn: ConnId,
        hold: HoldId,
        spec: HoldSpec,
        client_name: &str,
        now: Now,
        fx: &mut Vec<Effect>,
    ) {
        let Some(c) = self.reg.conns.get(&conn) else {
            return;
        };
        let refusal = if c.holds.contains_key(&hold) {
            Some(Refusal::DuplicateHold)
        } else if self.unsupported {
            Some(Refusal::Unsupported)
        } else if !self.own.last_read_ok {
            Some(Refusal::Unavailable)
        } else if self.reg.hold_count() >= self.config.max_holds {
            Some(Refusal::Busy)
        } else {
            None
        };
        if let Some(r) = refusal {
            fx.push(Effect::Send(conn, r.message(Some(hold))));
            return;
        }
        let mut h = Hold {
            id: self.reg.next_id,
            uid: c.uid,
            client_pid: c.client_pid,
            pid: None,
            name: String::new(),
            program: None,
            since_wall: now.wall,
            deadline: None,
            deadline_wall: None,
            floor: 0,
            thermal: false,
            resume: false,
            state: HoldState::Active,
            told: None,
        };
        apply_spec(&mut h, spec, client_name, now);
        h.state = match admission(&h, self.env(), now.mono) {
            Ok(state) => state,
            Err(limit) => {
                let r = match limit {
                    Limit::Battery => Refusal::Battery,
                    Limit::Thermal => Refusal::Thermal,
                };
                fx.push(Effect::Send(conn, r.message(Some(hold))));
                return;
            }
        };
        self.reg.next_id += 1;
        fx.push(Effect::Send(conn, Message::Ok { hold }));
        fx.push(Effect::Log(Level::Info, describe("granted", &h, now)));
        if let HoldState::Paused { reason, .. } = h.state {
            fx.push(self.paused_log(h.id, reason));
        }
        if let Some(c) = self.reg.conns.get_mut(&conn) {
            c.holds.insert(hold, h);
        }
    }

    /// A new spec for a hold: the deadline counts from now, and the limits apply at once. A
    /// paused hold that no longer resumes ends with its pause's reason.
    fn update(
        &mut self,
        conn: ConnId,
        hold: HoldId,
        spec: HoldSpec,
        client_name: &str,
        now: Now,
        fx: &mut Vec<Effect>,
    ) {
        let Some(h) = self.reg.get_mut(conn, hold) else {
            fx.push(Effect::Send(conn, Refusal::UnknownHold.message(Some(hold))));
            return;
        };
        apply_spec(h, spec, client_name, now);
        let line = describe("updated", h, now);
        let stop = match h.state {
            HoldState::Paused { reason, .. } if !h.resume => Some(reason),
            _ => None,
        };
        fx.push(Effect::Send(conn, Message::Ok { hold }));
        fx.push(Effect::Log(Level::Info, line));
        if let Some(limit) = stop {
            self.reg.end(conn, hold, &end_of(limit), limit.name(), fx);
        }
        self.apply_limits(now, fx);
    }

    fn release(&mut self, conn: ConnId, hold: HoldId, fx: &mut Vec<Effect>) {
        if self.reg.get_mut(conn, hold).is_some() {
            self.reg.end(conn, hold, &End::Released, "released", fx);
        } else {
            fx.push(Effect::Send(conn, Refusal::UnknownHold.message(Some(hold))));
        }
    }

    /// A frame outside the grammar: refusal 1, and the connection goes with its holds, none of
    /// its batch applied.
    fn bad_frame(&mut self, conn: ConnId, why: &str, fx: &mut Vec<Effect>) {
        if !self.reg.conns.contains_key(&conn) {
            return;
        }
        fx.push(Effect::Send(conn, Refusal::BadRequest.message(None)));
        fx.push(Effect::Log(
            Level::Info,
            format!("connection refused: bad request: {why}"),
        ));
        self.reg.drop_conn(conn, "bad-request", fx);
    }

    /// A read of the setting.
    fn observed(&mut self, r: Result<bool, u32>, now: Now, fx: &mut Vec<Effect>) {
        if self.pending == Some(Op::ReadSetting) {
            self.pending = None;
        }
        self.read_at = now.mono;
        match self.own.observed(r) {
            Seen::Failed(code) => self.fail(Failure::ReadFailed, code, fx),
            Seen::Nothing => self.recover(&[Failure::ReadFailed]),
            Seen::Override => {
                self.recover(&[Failure::ReadFailed]);
                fx.push(Effect::Log(
                    Level::Info,
                    format!(
                        "override: SleepDisabled cleared outside caffeinate2; ended {} holds",
                        self.reg.hold_count()
                    ),
                ));
                self.reg.end_where(|_| true, &End::Override, "override", fx);
            }
        }
    }

    fn read_power(&mut self, r: Result<system::Power, u32>, now: Now, fx: &mut Vec<Effect>) {
        self.power_at = now.mono;
        match r {
            Ok(p) => {
                let power = p
                    .battery_percent
                    .map_or(Power::Absent, |pct| Power::Battery {
                        pct,
                        on_ac: p.on_ac,
                    });
                if let (Power::Battery { on_ac: was, .. }, Power::Battery { on_ac, .. }) =
                    (self.power, power)
                    && was != on_ac
                {
                    self.lid.ac_changed_at = Some(now.mono);
                }
                self.power = power;
                self.recover(&[Failure::PowerUnreadable]);
            }
            Err(code) => {
                self.power = Power::Unknown;
                self.fail(Failure::PowerUnreadable, code, fx);
            }
        }
    }

    /// L on every hold.
    fn apply_limits(&mut self, now: Now, fx: &mut Vec<Effect>) {
        let env = self.env();
        let min_pause = self.config.min_pause;
        for (c, id) in self.reg.select(|_| true) {
            let Some(h) = self.reg.get_mut(c, id) else {
                continue;
            };
            match limit_action(h, env, now.mono, min_pause) {
                LimitAction::Keep => {}
                LimitAction::Pause(reason) => {
                    h.state = HoldState::Paused {
                        reason,
                        since: now.mono,
                    };
                    let n = h.id;
                    fx.push(self.paused_log(n, reason));
                }
                LimitAction::Resume => {
                    h.state = HoldState::Active;
                    fx.push(Effect::Log(Level::Info, format!("hold {} resumed", h.id)));
                }
                LimitAction::End(limit) => self.reg.end(c, id, &end_of(limit), limit.name(), fx),
            }
        }
    }

    fn paused_log(&self, id: u64, reason: Limit) -> Effect {
        let battery = match self.power {
            Power::Battery { pct, .. } => pct.to_string(),
            Power::Absent => "none".to_owned(),
            Power::Unknown => "unreadable".to_owned(),
        };
        Effect::Log(
            Level::Info,
            format!(
                "hold {id} paused reason={} battery={battery} thermal={}",
                reason.name(),
                self.thermal.name()
            ),
        )
    }

    /// The tick duties F1-F7.
    fn tick(&mut self, now: Now, fx: &mut Vec<Effect>) {
        let Config {
            request_timeout,
            setting_poll,
            power_poll,
            idle_exit,
            ..
        } = self.config;
        let silent: Vec<ConnId> = self
            .reg
            .conns
            .iter()
            .filter(|(_, c)| !c.requested && now.mono.since(c.accepted) >= request_timeout)
            .map(|(&id, _)| id)
            .collect();
        for conn in silent {
            fx.push(Effect::Send(conn, Refusal::Timeout.message(None)));
            self.reg.drop_conn(conn, "timeout", fx);
        }
        self.reg.end_where(
            |h| h.deadline.is_some_and(|d| d <= now.mono),
            &End::Deadline,
            "deadline",
            fx,
        );
        self.apply_limits(now, fx);
        if self.pending.is_some() {
            return;
        }
        let holding = self.reg.hold_count() > 0;
        if (holding || self.own.owned()) && now.mono.since(self.read_at) >= setting_poll {
            self.emit(Op::ReadSetting, fx);
        } else if holding && now.mono.since(self.power_at) >= power_poll {
            self.emit(Op::ReadPower, fx);
        }
        if self.pending.is_none()
            && self.idle(now)
            && now.mono.since(self.last_activity) >= idle_exit
        {
            fx.push(Effect::Log(Level::Info, "exiting reason=idle".to_owned()));
            fx.push(Effect::Exit(0));
            return;
        }
        if self.pending.is_none() && self.lid.take_due(now.mono) && self.may_sleep() {
            self.emit(Op::ReadLid, fx);
        }
    }

    /// F6's condition, less the time. A removal retry due now is the machine's to run first:
    /// nothing may follow the `Exit`.
    fn idle(&self, now: Now) -> bool {
        !self.stopping
            && !self.lively()
            && self.lid.due.is_none()
            && self.own.remove_retry(false).is_none_or(|t| t > now.mono)
    }

    /// F7's conditions, less the lid.
    fn may_sleep(&self) -> bool {
        !self.stopping && !self.reg.want() && self.own.settled_off()
    }

    /// The lid read F7 asked for.
    fn lid_read(&mut self, lid: Lid, now: Now, fx: &mut Vec<Effect>) {
        self.lid.lid = lid;
        if self.pending != Some(Op::ReadLid) {
            return;
        }
        self.pending = None;
        self.apply_limits(now, fx);
        if LidSleepController::sleeps(lid) && self.may_sleep() {
            fx.push(Effect::Log(
                Level::Info,
                "sleep requested (lid closed, no active hold)".to_owned(),
            ));
            self.emit(Op::Sleep, fx);
        }
    }

    /// Ends every hold and connection; the machine clears, and `step` exits once nothing is
    /// pending.
    fn terminate(&mut self, fx: &mut Vec<Effect>) {
        self.stopping = true;
        self.own.terminate();
        self.lid.cancel();
        self.reg.end_where(|_| true, &End::Shutdown, "shutdown", fx);
        let conns: Vec<ConnId> = self.reg.conns.keys().copied().collect();
        for conn in conns {
            fx.push(Effect::Send(conn, Refusal::ShuttingDown.message(None)));
            self.reg.drop_conn(conn, "shutdown", fx);
        }
    }

    /// The result of a write, or of the sleep.
    fn done(&mut self, op: Op, result: Result<(), u32>, now: Now, fx: &mut Vec<Effect>) {
        let write = matches!(
            op,
            Op::WriteRecord | Op::SetSleep(_) | Op::RemoveRecord | Op::Sleep
        );
        if !write || self.pending != Some(op) {
            return;
        }
        self.pending = None;
        if op == Op::Sleep {
            // No `last_error`: nothing retries it, so status would show it until the next one.
            if let Err(code) = result {
                fx.push(Effect::Log(
                    Level::Error,
                    format!("error: sleep-failed 0x{code:08x}"),
                ));
            }
            return;
        }
        let records = [Failure::RecordWriteFailed, Failure::RecordRemoveFailed];
        let sets = [Failure::SetFailed, Failure::ClearFailed];
        match self.own.done(op, result, now.mono, self.config.retry) {
            Written::Nothing => self.recover(&records),
            Written::Enabled => {
                self.recover(&sets);
                fx.push(Effect::Log(
                    Level::Info,
                    "sleep disabled (record written)".to_owned(),
                ));
            }
            Written::Cleared { lid } => {
                self.recover(&sets);
                if lid && !self.stopping {
                    self.lid.arm(now.mono + self.config.lid_sleep_delay);
                }
            }
            Written::Released => {
                self.recover(&records);
                fx.push(Effect::Log(
                    Level::Info,
                    "sleep enabled (record removed)".to_owned(),
                ));
            }
            Written::RecordWriteFailed(code) => {
                self.fail(Failure::RecordWriteFailed, code, fx);
                self.end_active(Failure::RecordWriteFailed, fx);
            }
            Written::SetFailed(code) => {
                self.fail(Failure::SetFailed, code, fx);
                self.end_active(Failure::SetFailed, fx);
            }
            Written::ClearFailed(code) => self.fail(Failure::ClearFailed, code, fx),
            Written::RecordRemoveFailed(code) => self.fail(Failure::RecordRemoveFailed, code, fx),
        }
    }

    /// Every Active hold ends with `error:<token>`: sleep could not be disabled for it.
    fn end_active(&mut self, f: Failure, fx: &mut Vec<Effect>) {
        let end = End::Error(f.token().to_owned());
        self.reg
            .end_where(|h| h.state == HoldState::Active, &end, "error", fx);
    }

    /// Telling: `paused` at once, `active` only once sleep is really disabled and no write of
    /// ours is in flight.
    fn tell(&mut self, fx: &mut Vec<Effect>) {
        let ride = self.pending.is_none() && self.own.holds_ride();
        for (&conn, c) in &mut self.reg.conns {
            for (&hold, h) in &mut c.holds {
                let due = match h.state {
                    HoldState::Paused { reason, .. } => Some(Told::Paused(reason)),
                    HoldState::Active if ride => Some(Told::Active),
                    HoldState::Active => None,
                };
                if due.is_some() && due != h.told {
                    h.told = due;
                    let paused = match due {
                        Some(Told::Paused(l)) => Some(l),
                        _ => None,
                    };
                    fx.push(Effect::Send(conn, Message::State { hold, paused }));
                }
            }
        }
    }

    /// Subscribers get the status whenever it changed.
    fn push_status(&mut self, fx: &mut Vec<Effect>) {
        if !self.reg.conns.values().any(|c| c.subscribed.is_some()) {
            return;
        }
        let status = self.status();
        for (&conn, c) in &mut self.reg.conns {
            if let Some(last) = &mut c.subscribed
                && *last != status
            {
                *last = status.clone();
                fx.push(Effect::Send(conn, Message::Status(status.clone())));
            }
        }
    }

    /// The status reply.
    pub(super) fn status(&self) -> proto::Status {
        let mut holds: Vec<StatusHold> = self
            .reg
            .holds()
            .map(|(_, _, h)| StatusHold {
                id: h.id,
                paused: match h.state {
                    HoldState::Active => None,
                    HoldState::Paused { reason, .. } => Some(reason),
                },
                since: h.since_wall,
                uid: h.uid,
                client_pid: h.client_pid,
                pid: h.pid,
                deadline: h.deadline_wall,
                floor: h.floor,
                thermal: h.thermal,
                resume: h.resume,
                name: h.name.clone(),
                program: h.program.clone(),
            })
            .collect();
        holds.sort_by_key(|h| h.id);
        proto::Status {
            sleep_disabled: match (self.own.last_read_ok, self.own.real) {
                (true, Real::On) => Some(true),
                (true, Real::Off) => Some(false),
                _ => None,
            },
            owned: self.own.owned(),
            battery: match self.power {
                Power::Battery { pct, .. } => proto::Battery::Percent(pct),
                Power::Absent => proto::Battery::Absent,
                Power::Unknown => proto::Battery::Unreadable,
            },
            draining: matches!(self.power, Power::Battery { on_ac: false, .. }),
            thermal: self.thermal,
            error: self.last_error.map(|f| f.token().to_owned()),
            unsupported: self.unsupported,
            holds,
        }
    }

    /// The earliest timer a tick can act on. While a write is pending, only the timers a tick
    /// acts on regardless (F1, F2, F4) count, so a timer it cannot act on yet never spins.
    fn next_tick(&self, now: Now) -> Option<Mono> {
        if self.stopping {
            return None;
        }
        let c = &self.config;
        let free = self.pending.is_none();
        let holding = self.reg.hold_count() > 0;
        let env = self.env();
        let waits = self
            .reg
            .conns
            .values()
            .filter(|conn| !conn.requested)
            .map(|conn| conn.accepted + c.request_timeout);
        let holds = self.reg.holds().flat_map(|(_, _, h)| {
            // Past its minimum, a pause ends on a change that applies L itself, so it needs a
            // tick only if it can end now.
            let resume = match h.state {
                HoldState::Paused { since, .. } => Some(since + c.min_pause).filter(|&t| {
                    t > now.mono
                        || limit_action(h, env, now.mono, c.min_pause) == LimitAction::Resume
                }),
                HoldState::Active => None,
            };
            h.deadline.into_iter().chain(resume)
        });
        let free_timers = [
            self.own.wake_at(self.reg.want()),
            self.lid.due,
            (holding || self.own.owned()).then(|| self.read_at + c.setting_poll),
            holding.then(|| self.power_at + c.power_poll),
            self.idle(now).then(|| self.last_activity + c.idle_exit),
        ];
        waits
            .chain(holds)
            .chain(free_timers.into_iter().flatten().filter(|_| free))
            .chain(self.dev.then(|| now.mono + c.dev_tick))
            .min()
    }
}

/// Fills a hold from a spec. A name-less spec takes `proc_name`'s, within the grammar.
fn apply_spec(h: &mut Hold, spec: HoldSpec, client_name: &str, now: Now) {
    h.pid = spec.on_behalf_of;
    h.program = spec.program;
    h.name = spec
        .name
        .unwrap_or_else(|| fallback_name(client_name, h.client_pid));
    h.deadline = spec
        .deadline
        .map(|d| now.mono + Duration::from_secs(d.into()));
    h.deadline_wall = spec.deadline.map(|d| now.wall + u64::from(d));
    h.floor = spec.floor;
    h.thermal = spec.thermal;
    h.resume = spec.resume;
}

/// The log line of a granted or updated hold.
fn describe(what: &str, h: &Hold, now: Now) -> String {
    let deadline = h.deadline_wall.map(|w| w.saturating_sub(now.wall));
    format!(
        "hold {} {what} uid={} client_pid={} pid={} name=\"{}\" floor={} thermal={} resume={} deadline={}",
        h.id,
        h.uid,
        h.client_pid,
        dash(h.pid),
        h.name,
        h.floor,
        u8::from(h.thermal),
        u8::from(h.resume),
        dash(deadline),
    )
}

const fn end_of(limit: Limit) -> End {
    match limit {
        Limit::Battery => End::Battery,
        Limit::Thermal => End::Thermal,
    }
}

/// A hold's name from `proc_name` when its spec has none: within the grammar, so status always
/// decodes.
fn fallback_name(client_name: &str, client_pid: i32) -> String {
    let clean: String = client_name.chars().filter(|c| !c.is_control()).collect();
    let name = proto::truncate_name(&clean);
    if name.is_empty() {
        format!("pid {client_pid}")
    } else {
        name.to_owned()
    }
}

/// A build id for humans: the first 12 hex digits after the version.
#[must_use]
pub fn short_build(build: &str) -> &str {
    let hex = build.split_once('+').map_or(build, |(_, h)| h);
    hex.get(..12).unwrap_or(hex)
}

fn dash<T: ToString>(v: Option<T>) -> String {
    v.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

#[cfg(test)]
mod tests;

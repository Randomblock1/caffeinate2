//! `EventLoop` and `main(&Instance)`: the single-threaded kqueue loop over the listener, the
//! connections, the notify fd, the clamshell notification, signals and one continuous-time timer;
//! the rules for fallible effects and buffered writes; launchd socket activation (PROD) or bind
//! (DEV); idle exit.
//!
//! The loop has no policy: it turns I/O into `step` events, in order, and performs `step`'s
//! effects exactly.
//! 1. A fallible effect's result is the next event. `SetSleep` writes, reads back at once, and if
//!    the value is not there yet reads again on the timer 15, 65, 165 ms … after the write, up
//!    to 0.9 s (the setting has been seen to settle within 13 ms); other events run in between.
//! 2. A batch of requests that asks for a hold or a status comes right after a fresh read of the
//!    setting, unless a write of ours is being read back.
//! 3. Every whole frame read at once is decoded before any is applied; one outside the grammar
//!    refuses the connection with none applied, so a valid `Acquire` followed by garbage never
//!    turns the setting on and off.
//! 4. Output is buffered, at most 256 KiB per connection (more is an `Eof`); a closed
//!    connection's output drains for 2 s at most.
//! 5. A failing `accept` pauses accepting for 1 s.
//!
//! The one timer is re-armed only when the time it should fire at changes.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::peer::{self, Membership, PeerRule};
use super::platform::DevPlatform;
use super::record;
use super::step::{Config, ConnId, Effect, Event, Mono, Now, Op, State, step};
use caffeinate2_ipc::proto::{FrameDecoder, Message, Request, frame};
use caffeinate2_sys::iokit::ClamshellWatch;
use caffeinate2_sys::kqueue::{Events, Filter, Kevent, Kqueue};
use caffeinate2_sys::notify::{Notice, Notifications};
use caffeinate2_sys::paths::{Instance, InstanceKind};
use caffeinate2_sys::signal;
use caffeinate2_sys::signpost::Span;
use caffeinate2_sys::system::{Fault, Level, Lid, Platform, Power, ThermalLevel};
use caffeinate2_sys::{clock, log, proc, socket, user};

// Exit statuses.
/// A fatal startup or runtime error.
const EXIT_FATAL: u8 = 1;
/// The wrong euid: PROD not root, or DEV as root.
const EXIT_EUID: u8 = 77;
/// PROD started other than by launchd.
const EXIT_NOT_LAUNCHD: u8 = 78;

/// Rule 4: a `Close` waits this long at most for its output to drain.
const CLOSE_AFTER: Duration = Duration::from_secs(2);
/// Rule 4: more output than this queued on one connection is an `Eof`.
const MAX_QUEUED: usize = 256 * 1024;
/// Rule 5: how long accepting stops after an accept error such as `EMFILE`.
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);
/// Rule 1: the read-back of a write: the first gap, and how long it may take in all.
const READBACK_FIRST: Duration = Duration::from_millis(15);
const READBACK_FOR: Duration = Duration::from_millis(900);
/// `kIOReturnTimeout` (`IOReturn.h`): no read-back matched.
const IO_RETURN_TIMEOUT: u32 = 0xE000_02D6;
/// Bytes read per `read`.
const CHUNK: usize = 16 * 1024;

/// kqueue tags. Connection ids start above them and are never reused, so an event for a closed
/// connection finds nothing.
const TAG_LISTENER: u64 = 1;
const TAG_NOTIFY: u64 = 2;
const FIRST_CONN: u64 = 16;
const TIMER: usize = 1;
/// The user event the clamshell notification triggers.
const LID: usize = 2;
/// Events taken per `kevent` call, and connections accepted per wake.
const BATCH: usize = 64;

/// The daemon (`caffeinate2-helper` with no arguments) for `inst`, with the default `Config` and
/// the instance's own platform. Returns the exit status: 0 idle or clean shutdown, 1 fatal, 77
/// wrong euid, 78 not under launchd.
#[must_use]
pub fn main(inst: &Instance) -> u8 {
    match &inst.kind {
        InstanceKind::Dev { fakes } => run(inst, Config::default(), DevPlatform::new(fakes)),
        InstanceKind::Prod { .. } => run(inst, Config::default(), super::platform::ProdPlatform),
    }
}

/// The daemon over `platform` with `config`: the euid check, the listener (launchd's in PROD, a
/// bound `0600` socket in DEV), then the loop until `step` exits. Tests run it with a
/// `FakePlatform` and short times.
#[must_use]
pub fn run(inst: &Instance, config: Config, mut platform: impl Platform) -> u8 {
    let prod = matches!(inst.kind, InstanceKind::Prod { .. });
    let euid = user::euid();
    if prod != (euid == 0) {
        return EXIT_EUID;
    }
    let listener = match listen(inst, &mut platform) {
        Ok(l) => l,
        Err(code) => return code,
    };
    let kq = match Kqueue::new() {
        Ok(kq) => Arc::new(kq),
        Err(e) => return fatal(&mut platform, &format!("kqueue: {e}")),
    };
    let rule = if prod {
        PeerRule::Admins
    } else {
        PeerRule::Only(euid)
    };
    let mut d = EventLoop::new(inst, config, platform, kq, listener, rule);
    match d.watch() {
        Ok(()) => d.run(),
        Err(e) => d.fatal(&format!("cannot start: {e}")),
    }
}

/// Exit 1, said on stderr for a run by hand and in the log, because under launchd stderr is
/// `/dev/null` and the daemon is restarted every 10 s.
fn fatal(platform: &mut impl Platform, what: &str) -> u8 {
    log::write_stderr(format!("caffeinate2-helper: {what}\n").as_bytes());
    platform.log(Level::Error, &format!("fatal: {what}"));
    platform.log(Level::Info, "exiting reason=fatal");
    EXIT_FATAL
}

fn listen(inst: &Instance, platform: &mut impl Platform) -> Result<UnixListener, u8> {
    match inst.kind {
        InstanceKind::Dev { .. } => {
            if !inst.socket_path_fits() {
                return Err(fatal(
                    platform,
                    &format!(
                        "the socket path {} is longer than 103 bytes",
                        inst.socket.display()
                    ),
                ));
            }
            bind_dev(&inst.socket).map_err(|e| {
                fatal(
                    platform,
                    &format!("cannot listen on {}: {e}", inst.socket.display()),
                )
            })
        }
        InstanceKind::Prod { .. } => activate(platform),
    }
}

/// DEV: `unlink` and `bind` the socket with mode 0600, then `listen`.
/// The peer check admits only this uid whatever the mode was for the moment before `chmod`.
fn bind_dev(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// PROD: launchd's `Listener` socket. The daemon never binds or unlinks a socket in PROD.
fn activate(platform: &mut impl Platform) -> Result<UnixListener, u8> {
    match caffeinate2_sys::spi::activate_socket(c"Listener") {
        Ok(mut fds) if !fds.is_empty() => Ok(UnixListener::from(fds.swap_remove(0))),
        Ok(_) => Err(fatal(platform, "launchd gave no Listener socket")),
        Err(libc::ESRCH) => {
            log::write_stderr(
                b"caffeinate2-helper is started by launchd; install it with: caff helper install\n",
            );
            Err(EXIT_NOT_LAUNCHD)
        }
        Err(e) => Err(fatal(
            platform,
            &format!(
                "launch_activate_socket: {}",
                io::Error::from_raw_os_error(e)
            ),
        )),
    }
}

#[derive(Debug)]
struct Conn {
    stream: UnixStream,
    frames: FrameDecoder,
    out: Vec<u8>,
    /// `step` closed it: no more reads; output drains, then it is dropped.
    closing: bool,
    /// Rule 4: the latest moment a closing connection is kept.
    close_at: Option<Mono>,
    /// A write failed or too much was queued: nothing more is written.
    broken: bool,
    client_pid: i32,
    /// `proc_name(client_pid)`, read the first time a hold needs a name.
    client_name: Option<String>,
}

/// A `SetSleep` being read back (rule 1).
#[derive(Debug)]
struct Readback {
    value: bool,
    started: Mono,
    next_at: Mono,
    gap: Duration,
    last: Result<(), u32>,
    /// From the write to the matching read.
    _span: Span,
}

struct EventLoop<'i, P> {
    inst: &'i Instance,
    platform: P,
    kq: Arc<Kqueue>,
    listener: UnixListener,
    notify: Option<Notifications>,
    clamshell: Option<ClamshellWatch>,
    /// The lid the latest clamshell message carried, not yet delivered.
    lid_message: Arc<Mutex<Option<Lid>>>,
    rule: PeerRule,
    members: Membership,
    /// This boot session's id, for the record.
    boot: Option<String>,
    dev: bool,
    state: Option<State>,
    next_tick: Option<Mono>,
    /// The time the timer is set for, so it is re-armed only on a change.
    armed: Option<Mono>,
    readback: Option<Readback>,
    conns: BTreeMap<ConnId, Conn>,
    next_conn: u64,
    /// At most this many closed connections wait for their output to drain (`Config`'s
    /// `max_connections`, the bound `step` puts on the rest).
    linger_cap: usize,
    /// Events found while running effects (a failed write), delivered after the current chain.
    queued: VecDeque<Event>,
    accept_resume: Option<Mono>,
    /// The last power, thermal and lid values delivered, so DEV's per-tick re-read of the fakes
    /// delivers only changes.
    power: Result<Power, u32>,
    thermal: ThermalLevel,
    lid: Lid,
    exit: Option<u8>,
}

fn mono() -> Mono {
    Mono(clock::monotonic())
}

impl<'i, P: Platform> EventLoop<'i, P> {
    fn new(
        inst: &'i Instance,
        config: Config,
        platform: P,
        kq: Arc<Kqueue>,
        listener: UnixListener,
        rule: PeerRule,
    ) -> EventLoop<'i, P> {
        EventLoop {
            inst,
            platform,
            kq,
            listener,
            notify: None,
            clamshell: None,
            lid_message: Arc::default(),
            rule,
            members: Membership::system(),
            boot: caffeinate2_sys::sysctl::boot_session_uuid(),
            dev: matches!(inst.kind, InstanceKind::Dev { .. }),
            linger_cap: config.max_connections,
            state: Some(State::new(config, inst)),
            next_tick: None,
            armed: None,
            readback: None,
            conns: BTreeMap::new(),
            next_conn: FIRST_CONN,
            queued: VecDeque::new(),
            accept_resume: None,
            power: Ok(Power {
                battery_percent: None,
                on_ac: true,
            }),
            thermal: ThermalLevel::Nominal,
            lid: Lid::Unknown,
            exit: None,
        }
    }

    /// The listener, the signals and the notifications into the kqueue.
    fn watch(&mut self) -> io::Result<()> {
        self.listener.set_nonblocking(true)?;
        self.kq.watch_read(self.listener.as_fd(), TAG_LISTENER)?;
        signal::ignore_signal(libc::SIGPIPE)?;
        for sig in [libc::SIGTERM, libc::SIGINT] {
            signal::ignore_signal(sig)?;
            self.kq.watch_signal(sig)?;
        }
        self.kq.add_user(LID)?;
        // Registered before the startup reads, so no change between them is missed. Without
        // them (a platform without notifications, or a registration that failed) the power poll
        // reads the thermal level and the lid too (`polled`), and F7 reads the lid itself.
        if self.platform.notifications() {
            let notify = Notifications::register();
            self.notify = self.registered("notify(3) power and thermal notifications", notify);
            let kq = Arc::clone(&self.kq);
            let slot = Arc::clone(&self.lid_message);
            let watch = ClamshellWatch::start(move |change| {
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Lid::from(change));
                let _ = kq.trigger_user(LID);
            });
            self.clamshell = self.registered("the clamshell notification", watch);
        }
        if let Some(n) = &self.notify {
            self.kq.watch_read(n.fd(), TAG_NOTIFY)?;
        }
        Ok(())
    }

    /// A notification registration: a failure is logged, since the limits then rest on the
    /// power poll alone (thermal and lid changes are seen up to 60 s late).
    fn registered<T>(&mut self, what: &str, r: io::Result<T>) -> Option<T> {
        r.map_err(|e| {
            self.platform.log(
                Level::Error,
                &format!("error: {what} unavailable ({e}); polling with power instead"),
            );
        })
        .ok()
    }

    fn run(mut self) -> u8 {
        let record = record::found(&self.inst.record, self.boot.as_deref());
        let real = self.platform.read_setting().map_err(Fault::code);
        let power = self.platform.read_power().map_err(Fault::code);
        let thermal = self
            .platform
            .read_thermal()
            .unwrap_or(ThermalLevel::Nominal);
        let lid = self.platform.read_lid();
        let writable = self.platform.writable();
        (self.power, self.thermal, self.lid) = (power, thermal, lid);
        self.deliver(Event::Startup {
            record,
            real,
            power,
            thermal,
            lid,
            writable,
        });
        // Output still queued at exit is dropped. Only a peer that stopped reading has any.
        let mut events = Events::with_capacity(BATCH);
        loop {
            if let Some(code) = self.exit {
                return code;
            }
            self.due(mono());
            if let Some(code) = self.exit {
                return code;
            }
            let at = self.wake_at();
            if at != self.armed {
                if let Err(e) = self.kq.set_timer(TIMER, at.map(|t| t.since(mono()))) {
                    return self.fatal(&format!("kevent timer: {e}"));
                }
                self.armed = at;
            }
            if let Err(e) = self.kq.wait(&mut events, None) {
                return self.fatal(&format!("kevent: {e}"));
            }
            for ev in events.iter() {
                self.handle(ev);
                if self.exit.is_some() {
                    break;
                }
            }
        }
    }

    fn fatal(&mut self, what: &str) -> u8 {
        fatal(&mut self.platform, what)
    }

    fn now() -> Now {
        Now {
            mono: mono(),
            wall: clock::wall_secs(),
        }
    }

    fn wake_at(&self) -> Option<Mono> {
        let closing = self.conns.values().filter_map(|c| c.close_at);
        self.next_tick
            .into_iter()
            .chain(closing)
            .chain(self.accept_resume)
            .chain(self.readback.as_ref().map(|r| r.next_at))
            .min()
    }

    /// What came due: a read-back, closing connections past their 2 s, the accept pause, and
    /// `step`'s tick, before which DEV re-reads its fakes.
    fn due(&mut self, now: Mono) {
        if self.readback.as_ref().is_some_and(|r| r.next_at <= now)
            && let Some(done) = self.read_back(now)
        {
            self.deliver(done);
        }
        self.conns.retain(|_, c| c.close_at.is_none_or(|t| t > now));
        if self.accept_resume.is_some_and(|t| t <= now) {
            self.accept_resume = None;
            let _ = self
                .kq
                .enable_read(self.listener.as_fd(), TAG_LISTENER, true);
        }
        if self.next_tick.is_some_and(|t| t <= now) {
            if self.dev {
                let power = self.platform.read_power().map_err(Fault::code);
                if power != self.power {
                    self.deliver(Event::Power(power));
                }
                if let Some(t) = self.platform.read_thermal()
                    && t != self.thermal
                {
                    self.deliver(Event::Thermal(t));
                }
                self.lid_changed(None);
            }
            self.deliver(Event::Tick);
        }
    }

    fn handle(&mut self, ev: Kevent) {
        match (ev.filter, ev.udata) {
            (Filter::Timer, _) => self.armed = None,
            (Filter::Signal, _) => self.deliver(Event::Terminate),
            (Filter::User, _) if ev.ident == LID => {
                let carried = self
                    .lid_message
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                self.lid_changed(carried);
            }
            (Filter::Read, TAG_LISTENER) => self.accept(),
            (Filter::Read, TAG_NOTIFY) => self.notified(),
            (Filter::Read, id) if id >= FIRST_CONN => self.readable(ConnId(id)),
            (Filter::Write, id) if id >= FIRST_CONN => {
                self.flush(ConnId(id));
                self.pump();
            }
            _ => {}
        }
    }

    /// Steps `first` and every fallible result after it (rule 1), running each step's effects in
    /// order.
    fn chain(&mut self, first: Event) {
        let mut next = Some(first);
        while let Some(e) = next.take() {
            if self.exit.is_some() {
                return;
            }
            match &e {
                Event::Power(r) => self.power = *r,
                Event::Thermal(t) => self.thermal = *t,
                Event::Lid(l) | Event::LidChanged(l) => self.lid = *l,
                _ => {}
            }
            let Some(s) = self.state.take() else {
                return;
            };
            let (s, effects, tick) = step(s, e, Self::now());
            self.state = Some(s);
            self.next_tick = tick;
            for effect in effects {
                match effect {
                    Effect::Send(c, m) => self.send(c, &m),
                    Effect::Close(c) => self.close(c),
                    Effect::Log(level, line) => self.platform.log(level, &line),
                    Effect::Exit(code) => self.exit = Some(code),
                    other => {
                        if let Some(op) = other.op() {
                            next = self.perform(op);
                        }
                    }
                }
            }
        }
    }

    /// Delivers the events queued while running effects.
    fn pump(&mut self) {
        while let Some(e) = self.queued.pop_front() {
            let lost = match e {
                Event::Eof(c) => Some(c),
                _ => None,
            };
            self.chain(e);
            if let Some(c) = lost {
                self.close(c);
            }
        }
    }

    fn deliver(&mut self, e: Event) {
        self.chain(e);
        self.pump();
    }

    /// Runs `op`; its result, unless a read-back is still to come.
    fn perform(&mut self, op: Op) -> Option<Event> {
        Some(match op {
            Op::WriteRecord => Event::Done {
                op,
                result: record::write_record(&self.inst.record, self.boot.as_deref()),
            },
            Op::RemoveRecord => Event::Done {
                op,
                result: record::remove_record(&self.inst.record, self.boot.as_deref()),
            },
            Op::SetSleep(v) => return self.set_sleep(v),
            Op::ReadSetting => Event::Observed(self.platform.read_setting().map_err(Fault::code)),
            Op::ReadPower => {
                let power = self.platform.read_power().map_err(Fault::code);
                self.polled();
                Event::Power(power)
            }
            Op::ReadLid => Event::Lid(self.platform.read_lid()),
            Op::Sleep => Event::Done {
                op,
                result: self.platform.sleep().map_err(Fault::code),
            },
        })
    }

    /// The power poll's backstops, queued after its result when they changed: the thermal level
    /// when notify(3) is not delivering it, and the lid when the clamshell notification is not
    /// (or the last read of it failed).
    fn polled(&mut self) {
        if self.notify.is_none()
            && let Some(t) = self.platform.read_thermal()
            && t != self.thermal
        {
            self.queued.push_back(Event::Thermal(t));
        }
        if self.clamshell.is_none() || self.lid == Lid::Unknown {
            let lid = self.platform.read_lid();
            if lid != self.lid {
                self.queued.push_back(Event::LidChanged(lid));
            }
        }
    }

    /// Rule 1: the write, then a read at once; a value not there yet is read again on the
    /// timer.
    fn set_sleep(&mut self, v: bool) -> Option<Event> {
        let span = Span::begin(c"SleepDisabled write");
        let op = Op::SetSleep(v);
        if let Err(f) = self.platform.write_setting(v) {
            return Some(Event::Done {
                op,
                result: Err(f.code()),
            });
        }
        let now = mono();
        let last = match self.platform.read_setting().map_err(Fault::code) {
            Ok(read) if read == v => return Some(Event::Done { op, result: Ok(()) }),
            Ok(_) => Err(IO_RETURN_TIMEOUT),
            Err(code) => Err(code),
        };
        self.readback = Some(Readback {
            value: v,
            started: now,
            next_at: now + READBACK_FIRST,
            gap: READBACK_FIRST,
            last,
            _span: span,
        });
        None
    }

    /// One read-back, at its time: the `Done` once the value is there or the time is up.
    fn read_back(&mut self, now: Mono) -> Option<Event> {
        let rb = self.readback.as_mut()?;
        let op = Op::SetSleep(rb.value);
        match self.platform.read_setting().map_err(Fault::code) {
            Ok(read) if read == rb.value => {
                self.readback = None;
                return Some(Event::Done { op, result: Ok(()) });
            }
            Ok(_) => rb.last = Err(IO_RETURN_TIMEOUT),
            Err(code) => rb.last = Err(code),
        }
        rb.gap = match rb.gap.as_millis() {
            0..=15 => Duration::from_millis(50),
            _ => Duration::from_millis(100),
        };
        let next = now + rb.gap;
        if next.since(rb.started) > READBACK_FOR {
            let result = rb.last;
            self.readback = None;
            return Some(Event::Done { op, result });
        }
        rb.next_at = next;
        None
    }

    fn accept(&mut self) {
        for _ in 0..BATCH {
            match self.listener.accept() {
                Ok((stream, _)) => self.accepted(stream),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        || e.raw_os_error() == Some(libc::ECONNABORTED) => {}
                Err(_) => {
                    // Rule 5 (EMFILE and the like): stop accepting for 1 s instead of spinning.
                    let _ = self
                        .kq
                        .enable_read(self.listener.as_fd(), TAG_LISTENER, false);
                    self.accept_resume = Some(mono() + ACCEPT_PAUSE);
                    return;
                }
            }
        }
    }

    fn accepted(&mut self, stream: UnixStream) {
        let id = ConnId(self.next_conn);
        self.next_conn += 1;
        let ready = stream.set_nonblocking(true).is_ok()
            && socket::set_nosigpipe(stream.as_fd()).is_ok()
            && self.kq.watch_read(stream.as_fd(), id.0).is_ok();
        if !ready {
            return;
        }
        let (uid, admitted) = peer::check(self.rule, stream.as_fd(), &self.members);
        // A failed read is passed as 0, never negative, so status stays within its grammar.
        let client_pid = socket::peer_pid(stream.as_fd()).unwrap_or(0).max(0);
        self.conns.insert(
            id,
            Conn {
                stream,
                frames: FrameDecoder::new(),
                out: Vec::new(),
                closing: false,
                close_at: None,
                broken: false,
                client_pid,
                client_name: None,
            },
        );
        self.deliver(Event::Accept {
            conn: id,
            uid,
            client_pid,
            admitted,
        });
    }

    /// Rule 3: everything readable now, then every whole frame in it, decoded before any is
    /// applied.
    fn readable(&mut self, id: ConnId) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        if c.closing {
            return;
        }
        let mut eof = false;
        let mut bad = None;
        let mut chunk = [0u8; CHUNK];
        loop {
            match c.stream.read(&mut chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    if let Err(e) = c.frames.push(&chunk[..n.min(CHUNK)]) {
                        bad = Some(e.to_string());
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }
        let mut requests = Vec::new();
        while bad.is_none() {
            match c.frames.next_frame() {
                Ok(Some(body)) => match Request::decode(&body) {
                    Ok(r) => requests.push(r),
                    Err(e) => bad = Some(e.to_string()),
                },
                Ok(None) => break,
                Err(e) => bad = Some(e.to_string()),
            }
        }
        if let Some(why) = bad {
            self.queued.push_back(Event::BadFrame { conn: id, why });
            self.pump();
            return;
        }
        if !requests.is_empty() {
            self.requests(id, requests);
        }
        if eof {
            self.queued.push_back(Event::Eof(id));
            self.pump();
        }
    }

    /// Rule 2: a fresh `Observed`, then the batch, with nothing in between.
    fn requests(&mut self, id: ConnId, requests: Vec<Request>) {
        let _span = Span::begin(c"helper request");
        self.pump();
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        let unnamed = requests.iter().any(|r| {
            matches!(r, Request::Acquire { spec, .. } | Request::Update { spec, .. } if spec.name.is_none())
        });
        let client_name = if unnamed {
            let pid = c.client_pid;
            c.client_name
                .get_or_insert_with(|| {
                    if pid > 0 {
                        proc::name(pid).unwrap_or_default()
                    } else {
                        String::new()
                    }
                })
                .clone()
        } else {
            String::new()
        };
        let reads = requests.iter().any(|r| {
            matches!(
                r,
                Request::Acquire { .. } | Request::Status | Request::SubscribeStatus
            )
        });
        if reads && !self.state.as_ref().is_some_and(State::writing) {
            let observed = self.platform.read_setting().map_err(Fault::code);
            self.chain(Event::Observed(observed));
        }
        self.chain(Event::Requests {
            conn: id,
            requests,
            client_name,
        });
        self.pump();
    }

    fn notified(&mut self) {
        let notices = self.notify.as_ref().map(Notifications::drain);
        for notice in notices.unwrap_or_default() {
            match notice {
                Notice::Power => {
                    let power = self.platform.read_power().map_err(Fault::code);
                    self.deliver(Event::Power(power));
                }
                Notice::Thermal => {
                    if let Some(t) = self.platform.read_thermal() {
                        self.deliver(Event::Thermal(t));
                    }
                }
            }
        }
    }

    /// The clamshell notification, or DEV's tick: the lid, delivered when it changed. PROD takes
    /// the lid the message carried (`carried`) over a re-read, which can fail (`Lid::Unknown`);
    /// DEV re-reads, so that its fake file stays the lid.
    fn lid_changed(&mut self, carried: Option<Lid>) {
        let lid = match carried {
            Some(lid) if !self.dev => lid,
            _ => self.platform.read_lid(),
        };
        if lid != self.lid {
            self.deliver(Event::LidChanged(lid));
        }
    }

    /// Rule 4: append, then write what the socket takes; the rest waits for `EVFILT_WRITE`.
    fn send(&mut self, id: ConnId, message: &Message) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        if c.broken {
            return;
        }
        c.out.extend_from_slice(&frame(message));
        if c.out.len() > MAX_QUEUED {
            self.broke(id);
            return;
        }
        self.flush(id);
    }

    fn flush(&mut self, id: ConnId) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        let ok = loop {
            if c.out.is_empty() || c.broken {
                break true;
            }
            match c.stream.write(&c.out) {
                Ok(0) => break false,
                Ok(n) => {
                    c.out.drain(..n.min(c.out.len()));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    break self.kq.watch_write_once(c.stream.as_fd(), id.0).is_ok();
                }
                Err(_) => break false,
            }
        };
        if !ok {
            self.broke(id);
        } else if c.out.is_empty() && c.closing {
            self.conns.remove(&id);
        }
    }

    /// A write error other than `EAGAIN`, or too much queued: an `Eof` for `step` (rule 4),
    /// delivered after the current chain; a closing connection just goes.
    fn broke(&mut self, id: ConnId) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        c.broken = true;
        c.out.clear();
        if c.closing {
            self.conns.remove(&id);
        } else {
            self.queued.push_back(Event::Eof(id));
        }
    }

    /// `Close`: no more reads; dropped once its output is written, or after 2 s (rule 4).
    fn close(&mut self, id: ConnId) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        if !c.closing {
            c.closing = true;
            let _ = self.kq.unwatch_read(c.stream.as_fd());
        }
        if c.out.is_empty() || c.broken {
            self.conns.remove(&id);
        } else if c.close_at.is_none() {
            c.close_at = Some(mono() + CLOSE_AFTER);
            self.cap_lingering();
        }
    }

    /// A closed connection still draining does not count toward `step`'s limit, so peers that
    /// ask for a status and never read it could hold a file each for 2 s and use up the daemon's
    /// files. Past `linger_cap` of them, the one closed first is dropped now.
    fn cap_lingering(&mut self) {
        let lingering = self
            .conns
            .iter()
            .filter_map(|(id, c)| c.close_at.map(|at| (at, *id)));
        if lingering.clone().count() > self.linger_cap
            && let Some((_, oldest)) = lingering.min()
        {
            self.conns.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;

    use std::path::{Path, PathBuf};

    use super::{Conn, EventLoop, FIRST_CONN, MAX_QUEUED};
    use crate::daemon::peer::PeerRule;
    use caffeinate2_ipc::proto::{FrameDecoder, Message};
    use caffeinate2_test_support::FakePlatform;

    use crate::daemon::{Config, ConnId, Event, Op};
    use caffeinate2_sys::kqueue::Kqueue;
    use caffeinate2_sys::paths::Instance;
    use caffeinate2_sys::system::{Lid, Power, ThermalLevel};

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("c2-loop-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("fake")).unwrap();
        d
    }

    /// An event loop over the fake platform, as `run` makes it before `watch`: no notification
    /// is registered, as when the registrations fail.
    fn event_loop<'i>(inst: &'i Instance, dir: &Path) -> EventLoop<'i, FakePlatform> {
        let listener = UnixListener::bind(&inst.socket).unwrap();
        EventLoop::new(
            inst,
            Config::default(),
            FakePlatform::new(&dir.join("fake")),
            Arc::new(Kqueue::new().unwrap()),
            listener,
            PeerRule::Only(0),
        )
    }

    // A registration that fails is logged as an error, not dropped in silence.
    #[test]
    fn a_failed_registration_is_logged() {
        let dir = dir("register");
        let inst = Instance::dev(&dir);
        let mut d = event_loop(&inst, &dir);
        let r: io::Result<()> = Err(io::Error::from_raw_os_error(libc::ENOMEM));
        assert!(d.registered("the clamshell notification", r).is_none());
        let log = std::fs::read_to_string(dir.join("fake/log")).unwrap();
        assert!(
            log.starts_with(
                "error: the clamshell notification unavailable (Cannot allocate memory (os \
                 error 12)); polling with power instead\n"
            ),
            "{log:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Without notifications, the power poll reads the thermal level and the lid too, and queues
    // what changed after its result; what did not change is not delivered again.
    #[test]
    fn without_notifications_the_power_poll_reads_thermal_and_the_lid() {
        let dir = dir("poll");
        let inst = Instance::dev(&dir);
        let mut d = event_loop(&inst, &dir);
        assert!(d.notify.is_none() && d.clamshell.is_none());
        std::fs::write(dir.join("fake/thermal"), "sleeping\n").unwrap();
        std::fs::write(dir.join("fake/lid"), "closed\n").unwrap();
        let ac = Power {
            battery_percent: None,
            on_ac: true,
        };
        assert_eq!(d.perform(Op::ReadPower), Some(Event::Power(Ok(ac))));
        let closed = Lid::Closed { causes_sleep: true };
        assert_eq!(
            Vec::from(d.queued.clone()),
            [
                Event::Thermal(ThermalLevel::Sleeping),
                Event::LidChanged(closed)
            ]
        );
        d.queued.clear();
        (d.thermal, d.lid) = (ThermalLevel::Sleeping, closed);
        assert_eq!(d.perform(Op::ReadPower), Some(Event::Power(Ok(ac))));
        assert!(d.queued.is_empty(), "{:?}", d.queued);
        std::fs::write(dir.join("fake/lid"), "unknown\n").unwrap();
        d.perform(Op::ReadPower);
        assert_eq!(
            Vec::from(d.queued.clone()),
            [Event::LidChanged(Lid::Unknown)]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Rule 4: a write error other than EAGAIN, or more than 256 KiB queued, becomes Eof. The
    // socket is full first, so everything sent is queued.
    #[test]
    fn rule4_more_than_256_kib_queued_is_an_eof() {
        let dir = std::env::temp_dir().join(format!("c2-drv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance::dev(&dir);
        let listener = UnixListener::bind(&inst.socket).unwrap();
        let platform = FakePlatform::new(&dir.join("fake"));
        let kq = Arc::new(Kqueue::new().unwrap());
        let mut d = EventLoop::new(
            &inst,
            Config::default(),
            platform,
            kq,
            listener,
            PeerRule::Only(0),
        );
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        loop {
            match (&ours).write(&[0; 4096]) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        let id = ConnId(FIRST_CONN);
        let conn = Conn {
            stream: ours,
            frames: FrameDecoder::new(),
            out: Vec::new(),
            closing: false,
            close_at: None,
            broken: false,
            client_pid: 0,
            client_name: None,
        };
        d.conns.insert(id, conn);
        let big = Message::Error {
            hold: None,
            code: 0,
            message: "x".repeat(MAX_QUEUED - 64),
        };
        d.send(id, &big);
        assert!(!d.conns[&id].broken, "within 256 KiB");
        assert!(d.queued.is_empty());
        d.send(id, &big);
        assert!(d.conns[&id].broken);
        assert_eq!(d.conns[&id].out, b"");
        assert!(matches!(d.queued.front(), Some(Event::Eof(c)) if *c == id));
        d.send(id, &big);
        assert_eq!(d.queued.len(), 1, "one Eof, and nothing more is written");
        drop(theirs);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

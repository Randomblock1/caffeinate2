//! [`Connection`]: one socket to the helper that carries any number of holds, with one reader
//! thread for all of them.
//!
//! - [`Connection::open`] connects and reads the greeting within an explicit time, and returns
//!   with it, so a caller can judge the helper without a second connection.
//! - [`Connection::acquire`] never blocks on the helper: it sends `Acquire` and returns a
//!   [`Hold`]. Every outcome, the first included, reaches that hold's callback: `Active`,
//!   `Paused`, `Reconnecting`, `Ended`, or `Refused` when the helper refuses it at once.
//! - Dropping a [`Hold`] releases it; dropping the `Connection` and every `Hold` closes the
//!   socket, which releases whatever is left. Neither waits for a callback to finish, so a
//!   callback may drop holds and a dropper may hold any lock the callback takes. The price: one
//!   event already on its way may still be delivered after its hold was dropped.
//! - Callbacks run on the reader thread with no lock of the connection held.
//! - When the socket drops (the helper crashed, or said it is shutting down) the old socket is
//!   closed first, every hold hears `Reconnecting`, and the reader connects again at once and then
//!   every second until 30 s after the drop, re-acquiring every hold with what is left of its
//!   deadline measured on `CLOCK_MONOTONIC_RAW`. A hold whose deadline passes meanwhile ends with
//!   `Deadline` at that moment and is never asked for again; once no hold is left to restore,
//!   reconnecting stops, and no wait or greeting read outlasts the last deadline. A helper that answers with bytes outside the
//!   protocol, an incompatible greeting or "not an administrator" is not retried: every hold
//!   ends with `HelperGone` at once.
//! - Every wait is bounded: the reader sleeps until the earliest of its answer deadlines (5 s for
//!   `Ok` and for the first `State`), retry times and hold expiries, and is woken through its
//!   kqueue whenever a caller adds work.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::Duration;

use super::session::{CHUNK, GREETING_TIMEOUT, ReadError, Session, now, refusal};
use super::types::{ClientError, EndReason, HoldEvent, HoldOptions};
use crate::proto::{
    End, Greeting, HoldId, HoldSpec, MAX_DEADLINE, MAX_PID, MAX_PROGRAM, Message, Request, Status,
    frame, truncate_name,
};
use caffeinate2_sys::clock::Mono;
use caffeinate2_sys::kqueue::{Events, Filter, Kqueue};
use caffeinate2_sys::paths::Instance;
use caffeinate2_sys::signpost::Span;

/// The wait for `Ok` after `Acquire`, and for the first `State` after `Ok`.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// Reconnect attempts run until this long after the drop, 1 s apart.
const RECONNECT_FOR: Duration = Duration::from_secs(30);
const RECONNECT_GAP: Duration = Duration::from_secs(1);
/// A hold the helper has not ended this long after its deadline is ended by the client.
const EXPIRY_SLACK: Duration = Duration::from_secs(2);
/// The reader's kqueue tags.
const TAG_SOCKET: u64 = 1;
const WAKE: usize = 2;

type Callback = Box<dyn FnMut(HoldEvent) + Send>;
type StatusCallback = Box<dyn FnMut(Status) + Send>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn io_error(e: &io::Error) -> ClientError {
    ClientError::Io(e.to_string())
}

/// A connection to the helper. Cloning it shares the socket.
#[derive(Clone)]
pub struct Connection {
    owner: Arc<Owner>,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("open", &self.is_open())
            .finish_non_exhaustive()
    }
}

/// A connection that does not keep the socket open: [`WeakConnection::upgrade`] gives it back
/// while a `Connection` or a `Hold` of it lives.
#[derive(Debug, Clone, Default)]
pub struct WeakConnection(Weak<Owner>);

impl WeakConnection {
    /// The connection, if something still keeps it open.
    #[must_use]
    pub fn upgrade(&self) -> Option<Connection> {
        self.0.upgrade().map(|owner| Connection { owner })
    }
}

/// What the handles share; its drop closes the socket.
#[derive(Debug)]
struct Owner {
    shared: Arc<Shared>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.shared.close();
    }
}

struct Shared {
    inst: Instance,
    kq: Kqueue,
    state: Mutex<State>,
    /// Wakes the reader while the link is down.
    wake: Condvar,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

struct State {
    link: Link,
    greeting: Greeting,
    holds: BTreeMap<HoldId, Entry>,
    next_id: HoldId,
    /// `subscribe` was called: statuses are asked for again after a reconnect.
    subscribed: bool,
    /// `None` while the reader is calling it.
    on_status: Option<StatusCallback>,
    /// Every handle is gone.
    closed: bool,
}

enum Link {
    /// Connected; `stream` is the writing side.
    Up { stream: UnixStream },
    /// Lost: reconnecting until `give_up`, next at `next_try`.
    Down { give_up: Mono, next_try: Mono },
    /// Over for good: closed, a protocol error, or reconnecting gave up.
    Gone,
}

struct Entry {
    opts: HoldOptions,
    /// When the deadline in `opts` started counting.
    started: Mono,
    phase: Phase,
    /// The helper accepted it once, so a refusal now is a re-acquire's, not a first answer.
    granted: bool,
    /// `Reconnecting` was delivered and no state since.
    reconnecting: bool,
    /// A re-acquire is retried until then.
    retry_until: Option<Mono>,
    /// `None` while the reader is calling it.
    cb: Option<Callback>,
    /// From `Acquire` to the first state: a helper round trip.
    span: Option<Span>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `Acquire` sent; `Ok` or `Error` due by `by`.
    Asked {
        by: Mono,
    },
    /// `Ok` came; the first `State` is due by `by`.
    Granted {
        by: Mono,
    },
    Live,
    /// The link is down; acquired again once it is back.
    Waiting,
    /// A re-acquire was refused for now; again at `at`.
    Retry {
        at: Mono,
    },
    /// Its last event is queued.
    Done,
}

impl Entry {
    /// The first `Acquire` of this hold is still unanswered by a state: whatever ends it now is
    /// the caller's `Refused`, never a reconnect.
    fn first(&self) -> bool {
        matches!(self.phase, Phase::Asked { .. } | Phase::Granted { .. })
            && !self.reconnecting
            && self.retry_until.is_none()
    }
}

impl Phase {
    /// The helper has this hold (or will have, by the time it reads our next frame).
    fn known(self) -> bool {
        matches!(
            self,
            Phase::Asked { .. } | Phase::Granted { .. } | Phase::Live
        )
    }
}

impl Shared {
    fn wake(&self) {
        self.wake.notify_all();
        let _ = self.kq.trigger_user(WAKE);
    }

    fn close(&self) {
        let mut st = lock(&self.state);
        st.closed = true;
        if let Link::Up { stream } = std::mem::replace(&mut st.link, Link::Gone) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        drop(st);
        self.wake();
    }
}

/// Sends `request` on an up link. A failed write shuts the socket, so the reader sees the link
/// drop and reconnects.
fn send(link: &Link, request: &Request) -> bool {
    let Link::Up { stream } = link else {
        return false;
    };
    let mut w: &UnixStream = stream;
    if w.write_all(&frame(request)).is_ok() {
        true
    } else {
        let _ = stream.shutdown(Shutdown::Both);
        false
    }
}

/// What is left of `total` after `elapsed`, in whole seconds rounded up and at most 365 days;
/// `None` when nothing is left. `elapsed` comes from `CLOCK_MONOTONIC_RAW`, so time asleep counts
/// against the deadline.
pub(super) fn remaining(total: Duration, elapsed: Duration) -> Option<u32> {
    let left = total.checked_sub(elapsed).filter(|l| !l.is_zero())?;
    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    Some(
        u32::try_from(secs)
            .unwrap_or(MAX_DEADLINE)
            .min(MAX_DEADLINE),
    )
}

/// The spec to send, within the grammar: the floor at most 100, `on_behalf_of` only in range, the
/// name without control characters and cut to 64 bytes.
pub(super) fn spec(opts: &HoldOptions, deadline: Option<u32>) -> HoldSpec {
    let name = opts.name.as_deref().and_then(|n| {
        let clean: String = n.chars().filter(|c| !c.is_control()).collect();
        let cut = truncate_name(&clean);
        (!cut.is_empty()).then(|| cut.to_owned())
    });
    HoldSpec {
        deadline,
        floor: opts.battery_floor.min(100),
        thermal: opts.thermal,
        resume: opts.resume,
        on_behalf_of: opts.on_behalf_of.filter(|p| (1..=MAX_PID).contains(p)),
        name,
        program: opts
            .program
            .clone()
            .filter(|p| (1..=MAX_PROGRAM).contains(&p.len()) && !p.chars().any(char::is_control)),
    }
}

impl Entry {
    /// The spec with what is left of the deadline at `t`; `None` when nothing is.
    fn spec_at(&self, t: Mono) -> Option<HoldSpec> {
        let deadline = match self.opts.deadline {
            Some(total) => Some(remaining(total, t.since(self.started))?),
            None => None,
        };
        Some(spec(&self.opts, deadline))
    }

    /// When the client ends it itself, if the helper has not by then.
    fn expiry(&self) -> Option<Mono> {
        self.lapses().map(|at| at + EXPIRY_SLACK)
    }

    /// When its deadline is reached: after that it is never asked for again.
    fn lapses(&self) -> Option<Mono> {
        self.opts.deadline.map(|d| self.started + d)
    }
}

impl Connection {
    /// Connects to `inst`'s helper and reads its greeting within `within`.
    ///
    /// # Errors
    /// `NotInstalled`, `NotRunning`, `NotAdmin`, `Incompatible`, `Timeout` or `Io`.
    pub fn open(inst: &Instance, within: Duration) -> Result<Connection, ClientError> {
        let _span = Span::begin(c"helper connect");
        let mut session = Session::connect(inst)?;
        let greeting = session.greeting(inst, now() + within)?;
        session
            .stream
            .set_read_timeout(None)
            .map_err(|e| io_error(&e))?;
        let kq = Kqueue::new().map_err(|e| io_error(&e))?;
        kq.add_user(WAKE).map_err(|e| io_error(&e))?;
        kq.watch_read(session.stream.as_fd(), TAG_SOCKET)
            .map_err(|e| io_error(&e))?;
        let writer = session.stream.try_clone().map_err(|e| io_error(&e))?;
        let shared = Arc::new(Shared {
            inst: inst.clone(),
            kq,
            state: Mutex::new(State {
                link: Link::Up { stream: writer },
                greeting,
                holds: BTreeMap::new(),
                next_id: 1,
                subscribed: false,
                on_status: None,
                closed: false,
            }),
            wake: Condvar::new(),
        });
        let mut reader = Reader {
            shared: Arc::clone(&shared),
            session: Some(session),
            out: Vec::new(),
            statuses: Vec::new(),
        };
        thread::Builder::new()
            .name("caffeinate2-ipc".to_owned())
            .spawn(move || reader.run())
            .map_err(|e| io_error(&e))?;
        Ok(Connection {
            owner: Arc::new(Owner { shared }),
        })
    }

    fn shared(&self) -> &Shared {
        &self.owner.shared
    }

    /// The greeting of the helper last connected to.
    #[must_use]
    pub fn greeting(&self) -> Greeting {
        lock(&self.shared().state).greeting.clone()
    }

    /// Whether holds can still be taken on it: not given up on.
    #[must_use]
    pub fn is_open(&self) -> bool {
        let st = lock(&self.shared().state);
        !st.closed && !matches!(st.link, Link::Gone)
    }

    /// A handle that does not keep the socket open.
    #[must_use]
    pub fn downgrade(&self) -> WeakConnection {
        WeakConnection(Arc::downgrade(&self.owner))
    }

    /// Asks for a hold, without waiting for the helper. Its outcome, the first included, goes to
    /// `on_event` on the reader thread. A deadline with nothing left delivers `Ended(Deadline)` at
    /// once, on this thread.
    ///
    /// # Errors
    /// `Io` when the connection is over (see [`Connection::is_open`]).
    pub fn acquire(
        &self,
        opts: HoldOptions,
        mut on_event: impl FnMut(HoldEvent) + Send + 'static,
    ) -> Result<Hold, ClientError> {
        let shared = self.shared();
        let mut st = lock(&shared.state);
        if st.closed || matches!(st.link, Link::Gone) {
            return Err(ClientError::Io(
                "the helper connection is closed".to_owned(),
            ));
        }
        let id = st.next_id;
        st.next_id += 1;
        let t = now();
        let hold = Hold {
            owner: Arc::clone(&self.owner),
            id,
        };
        let mut entry = Entry {
            opts,
            started: t,
            phase: Phase::Waiting,
            granted: false,
            reconnecting: false,
            retry_until: None,
            cb: None,
            span: None,
        };
        let Some(spec) = entry.spec_at(t) else {
            drop(st);
            on_event(HoldEvent::Ended(EndReason::Deadline));
            return Ok(hold);
        };
        entry.cb = Some(Box::new(on_event));
        if send(&st.link, &Request::Acquire { hold: id, spec }) {
            entry.phase = Phase::Asked {
                by: t + ANSWER_TIMEOUT,
            };
            entry.span = Some(Span::begin(c"helper acquire"));
        } else if let Link::Down { give_up, .. } = &mut st.link
            && *give_up <= t
        {
            // A link idle-down since an earlier drop gets a fresh window.
            *give_up = t + RECONNECT_FOR;
        }
        if entry.phase == Phase::Waiting {
            entry.retry_until = Some(t + RECONNECT_FOR);
        }
        st.holds.insert(id, entry);
        drop(st);
        shared.wake();
        Ok(hold)
    }

    /// Asks for a status now and on every change, to `on_status` on the reader thread, for as
    /// long as the connection lives (again after a reconnect).
    ///
    /// # Errors
    /// `Io` when the connection is over.
    pub fn subscribe(
        &self,
        on_status: impl FnMut(Status) + Send + 'static,
    ) -> Result<(), ClientError> {
        let shared = self.shared();
        let mut st = lock(&shared.state);
        if st.closed || matches!(st.link, Link::Gone) {
            return Err(ClientError::Io(
                "the helper connection is closed".to_owned(),
            ));
        }
        st.subscribed = true;
        st.on_status = Some(Box::new(on_status));
        send(&st.link, &Request::SubscribeStatus);
        drop(st);
        shared.wake();
        Ok(())
    }
}

/// One hold on a [`Connection`]. Dropping it releases it, which cannot fail.
pub struct Hold {
    owner: Arc<Owner>,
    id: HoldId,
}

impl fmt::Debug for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hold")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Hold {
    /// Its id on the connection.
    #[must_use]
    pub fn id(&self) -> HoldId {
        self.id
    }

    /// Replaces what the hold asks for: the limits, the name, the pid held for, and the deadline,
    /// which counts from now. The helper applies the limits at once; any change of state reaches
    /// the callback.
    ///
    /// # Errors
    /// `Io` when the hold is over.
    pub fn update(&self, opts: HoldOptions) -> Result<(), ClientError> {
        let shared = &self.owner.shared;
        let mut st = lock(&shared.state);
        let State { holds, link, .. } = &mut *st;
        let Some(entry) = holds.get_mut(&self.id).filter(|e| e.phase != Phase::Done) else {
            return Err(ClientError::Io("the hold is over".to_owned()));
        };
        entry.opts = opts;
        entry.started = now();
        if entry.phase.known()
            && let Some(spec) = entry.spec_at(entry.started)
        {
            send(
                link,
                &Request::Update {
                    hold: self.id,
                    spec,
                },
            );
        }
        drop(st);
        shared.wake();
        Ok(())
    }

    /// Releases it; the same as dropping it.
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let shared = &self.owner.shared;
        let mut st = lock(&shared.state);
        let removed = st.holds.remove(&self.id);
        if removed.as_ref().is_some_and(|e| e.phase.known()) {
            send(&st.link, &Request::Release { hold: self.id });
        }
        drop(st);
        // The callback goes with the entry, outside the lock: its own drop may take any lock.
        drop(removed);
        shared.wake();
    }
}

/// The reader thread: the socket's frames, the timers, reconnects, and the callbacks.
struct Reader {
    shared: Arc<Shared>,
    session: Option<Session>,
    /// Events to deliver once the lock is released.
    out: Vec<(HoldId, HoldEvent)>,
    statuses: Vec<Status>,
}

/// What a link drop does to the holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drop_ {
    /// Reconnect.
    Lost,
    /// Do not: every hold ends with `HelperGone`.
    Fatal,
}

impl Reader {
    fn run(&mut self) {
        let mut events = Events::with_capacity(4);
        loop {
            let (closed, up) = {
                let st = lock(&self.shared.state);
                (st.closed, matches!(st.link, Link::Up { .. }))
            };
            if closed {
                return;
            }
            if up && self.session.is_some() {
                self.serve(&mut events);
            } else if !self.reconnect() {
                self.deliver();
                return;
            }
            self.deliver();
        }
    }

    /// One wait on the socket and the timers.
    fn serve(&mut self, events: &mut Events) {
        let t = now();
        let timeout = self.next_due(t).map(|at| at.since(t));
        if self.shared.kq.wait(events, timeout).is_err() {
            self.dropped(Drop_::Fatal);
            return;
        }
        let readable = events
            .iter()
            .any(|e| e.filter == Filter::Read && e.udata == TAG_SOCKET);
        if readable {
            match self.read_some() {
                Ok(msgs) => {
                    for m in msgs {
                        self.message(m);
                    }
                }
                Err(ReadError::Garbage(why)) => {
                    tracing::warn!("helper connection: {why}");
                    self.dropped(Drop_::Fatal);
                    return;
                }
                Err(_) => {
                    self.dropped(Drop_::Lost);
                    return;
                }
            }
        }
        self.due(now());
    }

    /// One read (the socket is readable, so it does not block) and every whole message in it.
    fn read_some(&mut self) -> Result<Vec<Message>, ReadError> {
        let Some(s) = self.session.as_mut() else {
            return Err(ReadError::Eof);
        };
        let mut chunk = [0u8; CHUNK];
        let n = match s.stream.read(&mut chunk) {
            Ok(0) => return Err(ReadError::Eof),
            Ok(n) => n.min(CHUNK),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                0
            }
            Err(e) => return Err(ReadError::Io(e)),
        };
        s.frames
            .push(&chunk[..n])
            .map_err(|e| ReadError::Garbage(e.to_string()))?;
        let mut msgs = Vec::new();
        while let Some(body) = s
            .frames
            .next_frame()
            .map_err(|e| ReadError::Garbage(e.to_string()))?
        {
            msgs.push(Message::decode(&body).map_err(|e| ReadError::Garbage(e.to_string()))?);
        }
        Ok(msgs)
    }

    /// The earliest moment a timer is due.
    fn next_due(&self, t: Mono) -> Option<Mono> {
        let st = lock(&self.shared.state);
        st.holds
            .values()
            .flat_map(|e| {
                let phase = match e.phase {
                    Phase::Asked { by } | Phase::Granted { by } => Some(by),
                    Phase::Retry { at } => Some(at),
                    Phase::Live | Phase::Waiting | Phase::Done => None,
                };
                phase.into_iter().chain(e.expiry())
            })
            .min()
            .map(|at| at.max(t))
    }

    /// The timers that came due.
    fn due(&mut self, t: Mono) {
        let mut st = lock(&self.shared.state);
        let State { holds, link, .. } = &mut *st;
        let mut hung = false;
        for (&id, e) in holds.iter_mut() {
            if e.phase == Phase::Done {
                continue;
            }
            if e.expiry().is_some_and(|x| x <= t) {
                if e.phase.known() {
                    send(link, &Request::Release { hold: id });
                }
                e.phase = Phase::Done;
                self.out.push((id, HoldEvent::Ended(EndReason::Deadline)));
                continue;
            }
            match e.phase {
                Phase::Asked { by } | Phase::Granted { by } if by <= t => {
                    if e.first() {
                        // No answer, or an `Ok` but no state, to a first `Acquire`.
                        send(link, &Request::Release { hold: id });
                        e.phase = Phase::Done;
                        self.out
                            .push((id, HoldEvent::Refused(ClientError::Timeout)));
                    } else {
                        // A re-acquire the helper does not answer: it is hung; reconnect.
                        hung = true;
                    }
                }
                Phase::Retry { at } if at <= t => {
                    if let Some(spec) = e.spec_at(t) {
                        if send(link, &Request::Acquire { hold: id, spec }) {
                            e.phase = Phase::Asked {
                                by: t + ANSWER_TIMEOUT,
                            };
                        }
                    } else {
                        e.phase = Phase::Done;
                        self.out.push((id, HoldEvent::Ended(EndReason::Deadline)));
                    }
                }
                _ => {}
            }
        }
        drop(st);
        if hung {
            self.dropped(Drop_::Lost);
        }
    }

    fn message(&mut self, m: Message) {
        if let Message::Error {
            hold: None,
            code,
            message,
        } = m
        {
            tracing::warn!("helper closed the connection: {code} {message}");
            // A hold still waiting for the answer to its first `Acquire` gets this refusal (not
            // an administrator, busy, shutting down) as that answer.
            let mut st = lock(&self.shared.state);
            for (&id, e) in &mut st.holds {
                if e.first() {
                    e.phase = Phase::Done;
                    let refusal = refusal(code, message.clone());
                    self.out.push((id, HoldEvent::Refused(refusal)));
                }
            }
            drop(st);
            // Not an administrator, or a request it did not understand: retrying cannot help.
            let how = if matches!(code, 1 | 7) {
                Drop_::Fatal
            } else {
                Drop_::Lost
            };
            self.dropped(how);
            return;
        }
        let t = now();
        let mut st = lock(&self.shared.state);
        let State {
            holds, subscribed, ..
        } = &mut *st;
        match m {
            Message::Ok { hold } => {
                if let Some(e) = holds.get_mut(&hold)
                    && let Phase::Asked { .. } = e.phase
                {
                    e.phase = Phase::Granted {
                        by: t + ANSWER_TIMEOUT,
                    };
                    e.granted = true;
                }
            }
            Message::Error {
                hold: Some(hold),
                code,
                message,
            } => {
                if let Some(e) = holds.get_mut(&hold)
                    && let Some(ev) = refused(e, hold, code, message, t)
                {
                    self.out.push((hold, ev));
                }
            }
            Message::State { hold, paused } => {
                if let Some(e) = holds.get_mut(&hold)
                    && e.phase != Phase::Done
                {
                    e.phase = Phase::Live;
                    e.reconnecting = false;
                    e.retry_until = None;
                    e.span = None;
                    let ev = paused.map_or(HoldEvent::Active, HoldEvent::Paused);
                    self.out.push((hold, ev));
                }
            }
            Message::Ended { hold, reason } => {
                let Some(e) = holds.get_mut(&hold).filter(|e| e.phase != Phase::Done) else {
                    return;
                };
                e.span = None;
                let end = match reason {
                    End::Released => {
                        holds.remove(&hold);
                        return;
                    }
                    End::Shutdown => {
                        // The helper closes next; the reconnect re-acquires it.
                        e.phase = Phase::Waiting;
                        if !std::mem::replace(&mut e.reconnecting, true) {
                            self.out.push((hold, HoldEvent::Reconnecting));
                        }
                        return;
                    }
                    End::Deadline => EndReason::Deadline,
                    End::Battery => EndReason::Battery,
                    End::Thermal => EndReason::Thermal,
                    End::Override => EndReason::Override,
                    End::Error(token) => EndReason::Error(token),
                };
                e.phase = Phase::Done;
                self.out.push((hold, HoldEvent::Ended(end)));
            }
            Message::Status(s) => {
                if *subscribed {
                    self.statuses.push(s);
                }
            }
            Message::Hello(_) | Message::Unknown | Message::Error { hold: None, .. } => {}
        }
    }

    /// The link dropped: close the old socket first, then tell the holds.
    fn dropped(&mut self, how: Drop_) {
        let t = now();
        self.session = None;
        let mut st = lock(&self.shared.state);
        let old = std::mem::replace(
            &mut st.link,
            match how {
                Drop_::Lost => Link::Down {
                    give_up: t + RECONNECT_FOR,
                    next_try: t,
                },
                Drop_::Fatal => Link::Gone,
            },
        );
        if let Link::Up { stream } = old {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for (&id, e) in &mut st.holds {
            if e.phase == Phase::Done {
                continue;
            }
            e.span = None;
            match how {
                Drop_::Fatal => {
                    e.phase = Phase::Done;
                    self.out.push((id, HoldEvent::Ended(EndReason::HelperGone)));
                }
                Drop_::Lost => {
                    e.phase = Phase::Waiting;
                    e.retry_until.get_or_insert(t + RECONNECT_FOR);
                    if !std::mem::replace(&mut e.reconnecting, true) {
                        self.out.push((id, HoldEvent::Reconnecting));
                    }
                }
            }
        }
    }

    /// One step of reconnecting; `false` when the reader is done for good.
    fn reconnect(&mut self) -> bool {
        let t = now();
        let mut st = lock(&self.shared.state);
        if st.closed {
            return false;
        }
        // A hold whose deadline passed while the link was down is over: it ends now, as it would
        // have on a live link, and is not asked for again.
        for (&id, e) in &mut st.holds {
            if e.phase != Phase::Done && e.lapses().is_some_and(|at| at <= t) {
                e.phase = Phase::Done;
                self.out.push((id, HoldEvent::Ended(EndReason::Deadline)));
            }
        }
        let (give_up, next_try) = match st.link {
            Link::Gone => return false,
            Link::Down { give_up, next_try } => (give_up, next_try),
            // Up without a session cannot happen; treat it as lost.
            Link::Up { .. } => {
                drop(st);
                self.dropped(Drop_::Lost);
                return true;
            }
        };
        if !self.out.is_empty() {
            // Deliver those ends first; the next call goes on.
            return true;
        }
        let work = st.holds.values().any(|e| e.phase != Phase::Done) || st.subscribed;
        if !work {
            // Nothing to restore: wait until a hold is asked for, or the connection closes.
            drop(self.shared.wake.wait(st));
            return true;
        }
        if t >= give_up {
            for (&id, e) in &mut st.holds {
                if e.phase != Phase::Done {
                    e.phase = Phase::Done;
                    self.out.push((id, HoldEvent::Ended(EndReason::HelperGone)));
                }
            }
            st.link = Link::Gone;
            return true;
        }
        let live = || st.holds.values().filter(|e| e.phase != Phase::Done);
        // The next hold to lapse, so a wait ends in time to end it.
        let first_lapse = live().filter_map(Entry::lapses).min();
        // The last one, when every hold has a deadline and nothing else needs the link: an
        // attempt past it restores nothing.
        let last_lapse = if st.subscribed || live().any(|e| e.lapses().is_none()) {
            None
        } else {
            live().filter_map(Entry::lapses).max()
        };
        if t < next_try {
            let until = first_lapse.map_or(next_try, |l| l.min(next_try));
            drop(self.shared.wake.wait_timeout(st, until.since(t)));
            return true;
        }
        drop(st);
        let mut by = (t + GREETING_TIMEOUT).min(give_up.max(t + RECONNECT_GAP));
        if let Some(last) = last_lapse {
            by = by.min(last);
        }
        let attempt = Session::connect(&self.shared.inst).and_then(|mut s| {
            let g = s.greeting(&self.shared.inst, by)?;
            Ok((s, g))
        });
        match attempt {
            Ok((session, greeting)) => self.connected(session, greeting),
            Err(ClientError::Incompatible { .. } | ClientError::NotAdmin) => {
                self.dropped(Drop_::Fatal);
            }
            Err(_) => {
                let mut st = lock(&self.shared.state);
                if let Link::Down { next_try, .. } = &mut st.link {
                    *next_try = now() + RECONNECT_GAP;
                }
            }
        }
        true
    }

    /// A new socket: every hold is asked for again with what is left of its deadline.
    fn connected(&mut self, session: Session, greeting: Greeting) {
        let ready = session.stream.set_read_timeout(None).is_ok()
            && self
                .shared
                .kq
                .watch_read(session.stream.as_fd(), TAG_SOCKET)
                .is_ok();
        let writer = session.stream.try_clone().ok().filter(|_| ready);
        let Some(writer) = writer else {
            let mut st = lock(&self.shared.state);
            if let Link::Down { next_try, .. } = &mut st.link {
                *next_try = now() + RECONNECT_GAP;
            }
            return;
        };
        let t = now();
        let mut st = lock(&self.shared.state);
        if st.closed {
            return;
        }
        st.link = Link::Up { stream: writer };
        st.greeting = greeting;
        self.session = Some(session);
        let State {
            holds,
            link,
            subscribed,
            ..
        } = &mut *st;
        for (&id, e) in holds.iter_mut() {
            if !matches!(e.phase, Phase::Waiting | Phase::Retry { .. }) {
                continue;
            }
            if let Some(spec) = e.spec_at(t) {
                if send(link, &Request::Acquire { hold: id, spec }) {
                    e.phase = Phase::Asked {
                        by: t + ANSWER_TIMEOUT,
                    };
                }
            } else {
                e.phase = Phase::Done;
                self.out.push((id, HoldEvent::Ended(EndReason::Deadline)));
            }
        }
        if *subscribed {
            send(link, &Request::SubscribeStatus);
        }
    }

    /// Calls the callbacks of the queued events, with no lock held.
    fn deliver(&mut self) {
        for (id, ev) in std::mem::take(&mut self.out) {
            let last = matches!(ev, HoldEvent::Ended(_) | HoldEvent::Refused(_));
            let cb = {
                let mut st = lock(&self.shared.state);
                if last {
                    st.holds.remove(&id).and_then(|e| e.cb)
                } else {
                    st.holds.get_mut(&id).and_then(|e| e.cb.take())
                }
            };
            let Some(mut cb) = cb else {
                continue;
            };
            cb(ev);
            if !last {
                let mut st = lock(&self.shared.state);
                if let Some(e) = st.holds.get_mut(&id)
                    && e.cb.is_none()
                {
                    e.cb = Some(cb);
                }
            }
        }
        for status in std::mem::take(&mut self.statuses) {
            let cb = lock(&self.shared.state).on_status.take();
            let Some(mut cb) = cb else {
                continue;
            };
            cb(status);
            let mut st = lock(&self.shared.state);
            if st.on_status.is_none() {
                st.on_status = Some(cb);
            }
        }
    }
}

/// A refusal of `hold`'s `Acquire` (or of an `Update`, which only logs): the event it makes, if
/// any. A first `Acquire` refused is `Refused`; a re-acquire refused for a limit or for want of
/// rights ends the hold, and for anything else (busy, unavailable) is retried until 30 s after
/// the drop.
fn refused(e: &mut Entry, hold: HoldId, code: u32, message: String, t: Mono) -> Option<HoldEvent> {
    if !matches!(e.phase, Phase::Asked { .. }) {
        // An `Update` the helper refused, racing the hold's end.
        tracing::warn!("helper refused an update of hold {hold}: {message}");
        return None;
    }
    if !e.granted {
        e.phase = Phase::Done;
        return Some(HoldEvent::Refused(refusal(code, message)));
    }
    let end = match code {
        3 => Some(EndReason::Battery),
        4 => Some(EndReason::Thermal),
        7 => Some(EndReason::HelperGone),
        _ if e.retry_until.is_some_and(|u| u <= t) => Some(EndReason::HelperGone),
        _ => None,
    };
    if let Some(end) = end {
        e.phase = Phase::Done;
        Some(HoldEvent::Ended(end))
    } else {
        e.phase = Phase::Retry {
            at: t + RECONNECT_GAP,
        };
        None
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{remaining, spec};
    use crate::client::HoldOptions;
    use crate::proto::{HoldSpec, Request};
    use caffeinate2_sys::clock::Mono;

    // The deadline a reconnect resends is what is left, measured on CLOCK_MONOTONIC_RAW (so time
    // asleep counts) and rounded up to whole seconds; nothing left is `Ended(Deadline)`.
    #[test]
    fn t1_reconnect_deadline_arithmetic() {
        let started = Mono(Duration::from_secs(1_000));
        let at = |secs: u64, ms: u64| Mono(Duration::from_secs(secs) + Duration::from_millis(ms));
        let hour = Duration::from_secs(3_600);
        assert_eq!(remaining(hour, at(1_000, 0).since(started)), Some(3_600));
        assert_eq!(remaining(hour, at(1_001, 500).since(started)), Some(3_599));
        assert_eq!(remaining(hour, at(1_001, 0).since(started)), Some(3_599));
        // A Mac asleep for 50 minutes during the drop: 10 minutes are left.
        assert_eq!(remaining(hour, at(4_000, 0).since(started)), Some(600));
        assert_eq!(remaining(hour, at(4_599, 999).since(started)), Some(1));
        assert_eq!(remaining(hour, at(4_600, 0).since(started)), None);
        assert_eq!(remaining(hour, at(9_999, 0).since(started)), None);
        // A clock read before `started` (it cannot go back) counts as no time elapsed.
        assert_eq!(remaining(hour, at(999, 0).since(started)), Some(3_600));
        assert_eq!(remaining(Duration::from_millis(1), Duration::ZERO), Some(1));
        assert_eq!(remaining(Duration::ZERO, Duration::ZERO), None);
        assert_eq!(
            remaining(Duration::from_hours(400 * 24), Duration::ZERO),
            Some(31_536_000),
            "at most 365 days"
        );
    }

    // What `Acquire` carries: always within the grammar.
    #[test]
    fn hold_specs_stay_in_the_grammar() {
        assert_eq!(spec(&HoldOptions::default(), None), HoldSpec::default());
        let opts = HoldOptions {
            battery_floor: 250,
            thermal: false,
            resume: true,
            on_behalf_of: Some(81_734),
            name: Some(format!("Claude\tCode {}", "é".repeat(40))),
            ..HoldOptions::default()
        };
        let s = spec(&opts, Some(3_600));
        assert_eq!(s.floor, 100);
        assert_eq!(s.on_behalf_of, Some(81_734));
        let name = s.name.clone().unwrap();
        assert!(name.len() <= 64 && name.starts_with("ClaudeCode é"));
        let line = serde_json::to_vec(&Request::Acquire { hold: 1, spec: s }).unwrap();
        assert!(Request::decode(&line).is_ok());
        let odd = HoldOptions {
            on_behalf_of: Some(0),
            name: Some("\n\r".to_owned()),
            ..HoldOptions::default()
        };
        let s = spec(&odd, None);
        assert_eq!((s.on_behalf_of, s.name), (None, None));
        let big = HoldOptions {
            on_behalf_of: Some(99_999),
            ..HoldOptions::default()
        };
        assert_eq!(spec(&big, None).on_behalf_of, None);
    }
}

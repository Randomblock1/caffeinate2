//! `client::Connection` against fake servers: plain listeners on a DEV instance's socket path in a
//! temp directory, speaking just enough of the protocol for each case. No daemon, no setting.
//!
//! - Garbage from the server is fatal: every hold ends with `HelperGone` at once, and nothing
//!   reconnects.
//! - `acquire` never waits for the server; a server that never answers, or answers `Ok` with no
//!   state, is `Refused(Timeout)`; a connection-level refusal before the first answer is
//!   `Refused` with its code.
//! - Callbacks and `Hold` drops never deadlock each other.

#![cfg(target_os = "macos")]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use caffeinate2_ipc::client::{ClientError, Connection, EndReason, Hold, HoldEvent, HoldOptions};
use caffeinate2_ipc::proto::{End, FrameDecoder, Greeting, MAX_FRAME, Message, Request, frame};
use caffeinate2_sys::clock;
use caffeinate2_sys::paths::Instance;

fn now() -> Duration {
    clock::monotonic()
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How the fake server treats each connection, after its greeting.
#[derive(Debug, Clone)]
enum Mode {
    /// `Acquire` → `Ok` and `State` active; `Release` → `Ended{released}`; `Update` → `Ok`.
    Answer,
    /// Reads and never answers.
    Silent,
    /// Once this many `Acquire`s came, sends these bytes and keeps the connection open.
    Garbage(usize, Vec<u8>),
    /// `Acquire` → this connection-level `Error`, then the server closes.
    Refuse(u32),
    /// `Acquire` → `Ok`, and never a state.
    OkOnly,
    /// `Acquire` → `Ok` and `State` active, then the helper goes away: the socket file at this
    /// path is removed, so reconnects fail, and the connection closes.
    Vanish(PathBuf),
}

/// A fake helper on a DEV socket path; its threads outlive the test, blocked on the socket.
struct FakeServer {
    dir: PathBuf,
    inst: Instance,
    accepts: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl FakeServer {
    fn start(tag: &str, mode: Mode) -> FakeServer {
        FakeServer::start_with(tag, |_| mode)
    }

    /// A server whose mode depends on its instance.
    fn start_with(tag: &str, mode: impl FnOnce(&Instance) -> Mode) -> FakeServer {
        let dir = std::env::temp_dir().join(format!("c2cc-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let inst = Instance::dev(&dir);
        let mode = mode(&inst);
        assert!(inst.socket_path_fits(), "{}", inst.socket.display());
        let listener = UnixListener::bind(&inst.socket).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (a, r) = (Arc::clone(&accepts), Arc::clone(&requests));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    return;
                };
                a.fetch_add(1, Ordering::SeqCst);
                let (mode, r) = (mode.clone(), Arc::clone(&r));
                thread::spawn(move || serve(stream, &mode, &r));
            }
        });
        FakeServer {
            dir,
            inst,
            accepts,
            requests,
        }
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<Request> {
        lock(&self.requests).clone()
    }

    fn open(&self) -> Connection {
        Connection::open(&self.inst, Duration::from_secs(5)).unwrap()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        if !thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn serve(mut stream: UnixStream, mode: &Mode, seen: &Mutex<Vec<Request>>) {
    if stream
        .write_all(&frame(&Message::Hello(Greeting::ours("dev"))))
        .is_err()
    {
        return;
    }
    let mut frames = FrameDecoder::new();
    let mut acquires = 0;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if frames.push(&chunk[..n]).is_err() {
            return;
        }
        while let Ok(Some(body)) = frames.next_frame() {
            let Ok(request) = Request::decode(&body) else {
                return;
            };
            lock(seen).push(request.clone());
            let replies = match (mode, request) {
                (Mode::Answer, Request::Acquire { hold, .. }) => {
                    vec![Message::Ok { hold }, Message::State { hold, paused: None }]
                }
                (Mode::Answer, Request::Update { hold, .. })
                | (Mode::OkOnly, Request::Acquire { hold, .. }) => vec![Message::Ok { hold }],
                (Mode::Answer, Request::Release { hold }) => vec![Message::Ended {
                    hold,
                    reason: End::Released,
                }],
                (Mode::Vanish(socket), Request::Acquire { hold, .. }) => {
                    let _ = fs::remove_file(socket);
                    for m in [Message::Ok { hold }, Message::State { hold, paused: None }] {
                        let _ = stream.write_all(&frame(&m));
                    }
                    return;
                }
                (Mode::Refuse(code), Request::Acquire { .. }) => {
                    let m = Message::Error {
                        hold: None,
                        code: *code,
                        message: "refused".to_owned(),
                    };
                    let _ = stream.write_all(&frame(&m));
                    return;
                }
                (Mode::Garbage(after, bytes), Request::Acquire { .. }) => {
                    acquires += 1;
                    if acquires == *after {
                        let _ = stream.write_all(bytes);
                    }
                    Vec::new()
                }
                _ => Vec::new(),
            };
            for m in replies {
                if stream.write_all(&frame(&m)).is_err() {
                    return;
                }
            }
        }
    }
}

/// A hold whose events go to a channel, each with its arrival time.
fn watched(conn: &Connection) -> (Hold, Receiver<(Duration, HoldEvent)>) {
    let (tx, rx) = mpsc::channel();
    let hold = conn
        .acquire(HoldOptions::default(), move |e| {
            let _ = tx.send((now(), e));
        })
        .unwrap();
    (hold, rx)
}

fn raw_frame(body: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(body.len()).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(body);
    out
}

/// A server that greets correctly and then sends `garbage`: every hold hears
/// `Ended(HelperGone)` within 1 s, with no `Reconnecting` before it, and the client never
/// connects again.
fn garbage_is_fatal(tag: &str, garbage: Vec<u8>) {
    let srv = FakeServer::start(tag, Mode::Garbage(3, garbage));
    let conn = srv.open();
    let from = now();
    let holds: Vec<_> = (0..3).map(|_| watched(&conn)).collect();
    for (_, rx) in &holds {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok((at, HoldEvent::Ended(EndReason::HelperGone))) => {
                assert!(at.saturating_sub(from) < Duration::from_secs(1));
            }
            other => panic!("{tag}: expected Ended(HelperGone), got {other:?}"),
        }
    }
    assert!(!conn.is_open());
    assert!(matches!(
        conn.acquire(HoldOptions::default(), |_| {}),
        Err(ClientError::Io(_))
    ));
    // A reconnect would come at once, and again 1 s later.
    thread::sleep(ms(1_500));
    assert_eq!(srv.accepts(), 1, "{tag}: the client connected again");
    for (_, rx) in &holds {
        assert!(rx.try_recv().is_err(), "{tag}: an event after the end");
    }
}

#[test]
fn garbage_from_the_server_not_json_is_fatal() {
    garbage_is_fatal("nj", raw_frame(b"garbage"));
}

#[test]
fn garbage_from_the_server_an_oversized_header_is_fatal() {
    garbage_is_fatal(
        "big",
        u32::try_from(MAX_FRAME + 1).unwrap().to_be_bytes().to_vec(),
    );
}

#[test]
fn garbage_from_the_server_an_empty_frame_is_fatal() {
    garbage_is_fatal("empty", vec![0; 4]);
}

#[test]
fn garbage_from_the_server_a_mistyped_message_is_fatal() {
    garbage_is_fatal("typed", raw_frame(br#"{"type":"ok","hold":"one"}"#));
}

// `acquire` returns at once even when the server never answers; the callback then hears
// `Refused(Timeout)` after the 5 s answer timeout.
#[test]
fn acquire_does_not_wait_for_the_server() {
    let srv = FakeServer::start("silent", Mode::Silent);
    let conn = srv.open();
    let from = now();
    let (hold, rx) = watched(&conn);
    let took = now().saturating_sub(from);
    assert!(took < ms(50), "acquire took {took:?}");
    match rx.recv_timeout(Duration::from_secs(8)) {
        Ok((at, HoldEvent::Refused(ClientError::Timeout))) => {
            let after = at.saturating_sub(from);
            assert!(
                after >= ms(4_900) && after < ms(6_500),
                "refused after {after:?}"
            );
        }
        other => panic!("expected Refused(Timeout), got {other:?}"),
    }
    assert!(
        rx.recv_timeout(ms(200)).is_err(),
        "nothing after the refusal"
    );
    drop(hold);
}

/// The first event of a hold whose first `Acquire` meets a connection-level `Error{code}`.
fn first_event_after_refusal(tag: &str, code: u32) -> HoldEvent {
    let srv = FakeServer::start(tag, Mode::Refuse(code));
    let conn = srv.open();
    let (_hold, rx) = watched(&conn);
    rx.recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|e| panic!("{tag}: no event: {e}"))
        .1
}

// A connection-level refusal before the first answer is that answer: `Refused`, never
// `Reconnecting` or `Ended(HelperGone)`.
#[test]
fn a_refused_connection_refuses_the_first_acquire() {
    match first_event_after_refusal("ref7", 7) {
        HoldEvent::Refused(ClientError::NotAdmin) => {}
        other => panic!("code 7: expected Refused(NotAdmin), got {other:?}"),
    }
    for code in [2, 5] {
        match first_event_after_refusal(&format!("ref{code}"), code) {
            HoldEvent::Refused(ClientError::Refused { code: c, .. }) if c == code => {}
            other => panic!("code {code}: expected Refused({code}), got {other:?}"),
        }
    }
}

// An `Ok` with no state after it is a first acquire that timed out: `Refused(Timeout)`, and the
// hold is released.
#[test]
fn an_ok_without_a_state_is_refused_after_the_answer_timeout() {
    let srv = FakeServer::start("okonly", Mode::OkOnly);
    let conn = srv.open();
    let from = now();
    let (_hold, rx) = watched(&conn);
    match rx.recv_timeout(Duration::from_secs(8)) {
        Ok((at, HoldEvent::Refused(ClientError::Timeout))) => {
            let after = at.saturating_sub(from);
            assert!(after >= ms(4_900) && after < ms(6_500), "after {after:?}");
        }
        other => panic!("expected Refused(Timeout), got {other:?}"),
    }
    thread::sleep(ms(200));
    assert!(
        srv.requests()
            .iter()
            .any(|r| matches!(r, Request::Release { .. })),
        "{:?}",
        srv.requests()
    );
}

// A callback may drop another hold of its own connection, and its own hold, without deadlock;
// the server hears both releases.
#[test]
fn a_callback_may_drop_holds_of_its_own_connection() {
    let srv = FakeServer::start("cbdrop", Mode::Answer);
    let conn = srv.open();
    let other: Arc<Mutex<Option<Hold>>> = Arc::default();
    let own: Arc<Mutex<Option<Hold>>> = Arc::default();
    let (b, _b_events) = watched(&conn);
    let b_id = b.id();
    *lock(&other) = Some(b);
    let (tx, rx) = mpsc::channel();
    let (o, s) = (Arc::clone(&other), Arc::clone(&own));
    // Held across `acquire`, so the callback cannot look for its own hold before it is there.
    let mut own_slot = lock(&own);
    let a = conn
        .acquire(HoldOptions::default(), move |e| {
            if e == HoldEvent::Active {
                drop(lock(&o).take());
                drop(lock(&s).take());
                let _ = tx.send(());
            }
        })
        .unwrap();
    let a_id = a.id();
    *own_slot = Some(a);
    drop(own_slot);
    rx.recv_timeout(Duration::from_secs(1))
        .expect("the callback finished");
    let released = |id| srv.requests().contains(&Request::Release { hold: id });
    let from = now();
    while !(released(b_id) && released(a_id)) {
        assert!(
            now().saturating_sub(from) < Duration::from_secs(1),
            "{:?}",
            srv.requests()
        );
        thread::sleep(ms(5));
    }
    assert!(lock(&other).is_none() && lock(&own).is_none());
    assert!(conn.is_open());
}

// A thread that holds a lock drops a hold whose callback is blocked on that lock: the drop does
// not wait for the callback, and the callback finishes once the lock is free.
#[test]
fn dropping_a_hold_does_not_wait_for_its_callback() {
    let srv = FakeServer::start("lockdrop", Mode::Answer);
    let conn = srv.open();
    let m = Arc::new(Mutex::new(()));
    let (entered_tx, entered) = mpsc::channel();
    let (left_tx, left) = mpsc::channel();
    let (dropped_tx, dropped) = mpsc::channel();
    let (cb_m, conn2) = (Arc::clone(&m), conn.clone());
    thread::spawn(move || {
        let guard = lock(&cb_m);
        let inner = Arc::clone(&cb_m);
        let hold = conn2
            .acquire(HoldOptions::default(), move |e| {
                if e == HoldEvent::Active {
                    let _ = entered_tx.send(());
                    drop(lock(&inner));
                    let _ = left_tx.send(());
                }
            })
            .unwrap();
        let id = hold.id();
        if entered.recv_timeout(Duration::from_secs(5)).is_ok() {
            drop(hold);
            let _ = dropped_tx.send(id);
        }
        drop(guard);
    });
    let id = dropped
        .recv_timeout(Duration::from_secs(6))
        .expect("the drop returned while its callback waited");
    left.recv_timeout(Duration::from_secs(1))
        .expect("the callback finished once the lock was free");
    let from = now();
    while !srv.requests().contains(&Request::Release { hold: id }) {
        assert!(now().saturating_sub(from) < Duration::from_secs(1));
        thread::sleep(ms(5));
    }
    assert!(conn.is_open());
}

// The fake server answers holds like the helper: the baseline the cases above depart from.
#[test]
fn holds_on_a_fake_server_go_active_and_release() {
    let srv = FakeServer::start("ok", Mode::Answer);
    let conn = srv.open();
    let (a, rx_a) = watched(&conn);
    let (b, rx_b) = watched(&conn);
    for rx in [&rx_a, &rx_b] {
        let got = rx.recv_timeout(Duration::from_secs(2)).map(|(_, e)| e);
        assert_eq!(got, Ok(HoldEvent::Active));
    }
    assert_ne!(a.id(), b.id());
    let a_id = a.id();
    drop(a);
    let from = now();
    while !srv.requests().contains(&Request::Release { hold: a_id }) {
        assert!(now().saturating_sub(from) < Duration::from_secs(1));
        thread::sleep(ms(5));
    }
    assert!(rx_b.recv_timeout(ms(200)).is_err());
}

// A hold whose deadline passes while the helper is gone ends with `Deadline` at its deadline (not
// `HelperGone` when reconnecting gives up 30 s later), and is not asked for again: a helper that
// comes back afterwards sees no connection.
#[test]
fn a_deadline_that_lapses_while_reconnecting_ends_the_hold() {
    let srv = FakeServer::start_with("lapse", |inst| Mode::Vanish(inst.socket.clone()));
    let conn = srv.open();
    let (tx, rx) = mpsc::channel();
    let opts = HoldOptions {
        deadline: Some(Duration::from_secs(2)),
        ..HoldOptions::default()
    };
    let from = now();
    let _hold = conn
        .acquire(opts, move |e| {
            let _ = tx.send((now(), e));
        })
        .unwrap();
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(next().1, HoldEvent::Active);
    assert_eq!(next().1, HoldEvent::Reconnecting);
    let (at, ended) = next();
    assert_eq!(ended, HoldEvent::Ended(EndReason::Deadline));
    let after = at.saturating_sub(from);
    assert!(
        (ms(1_900)..ms(2_600)).contains(&after),
        "ended {after:?} after the acquire"
    );
    let back = UnixListener::bind(&srv.inst.socket).unwrap();
    back.set_nonblocking(true).unwrap();
    thread::sleep(ms(1_500));
    assert!(
        back.accept().is_err(),
        "the client reconnected for a hold that had lapsed"
    );
    assert_eq!(
        srv.requests()
            .iter()
            .filter(|r| matches!(r, Request::Acquire { .. }))
            .count(),
        1
    );
}

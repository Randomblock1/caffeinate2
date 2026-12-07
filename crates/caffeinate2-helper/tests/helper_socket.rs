//! Tier-4 socket integration: the daemon on a temp socket with `FakePlatform` and a short
//! `daemon::Config`, one test per case. Debug builds only: a release bin carries PROD.
//!
//! Test names carry the helper's numbering: `t4_NN` is socket case NN; `rule1` and `rule2` are
//! the event loop's rules (1: a write counts only once a read-back shows it; 2: a batch that asks
//! for a hold or a status reads the real setting first); `rule3` is the bad-frame rule (every
//! whole frame read at once is decoded before any is applied).
//!
//! Each test runs the daemon in a child process, this test binary re-executed with
//! `CAFFEINATE2_T4_ROLE=daemon` (see `child_role`), so that SIGKILL, SIGTERM and restarts are
//! real. The fake setting, power, thermal and lid are files under the test's own temp directory;
//! nothing here touches the real setting, the 0.9 helper, `$HOME` or `$D`.

#![cfg(debug_assertions)]

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use caffeinate2_helper::daemon::{self, Config};
use caffeinate2_ipc::client::{
    self, ClientError, Connection, EndReason, Hold, HoldEvent, HoldOptions, Limit,
};
use caffeinate2_ipc::proto::{
    self, BUILD_ID, End, FrameDecoder, HoldId, HoldSpec, MAX_FRAME, Message, PROTO, Refusal,
    Request, frame,
};
use caffeinate2_sys::paths::Instance;
use caffeinate2_sys::{clock, proc};
use caffeinate2_test_support::wait::{ms, poll_until};
use caffeinate2_test_support::{FakePlatform, SetFault};

const ROLE: &str = "CAFFEINATE2_T4_ROLE";
const DIR: &str = "CAFFEINATE2_T4_DIR";
const CONFIG: &str = "CAFFEINATE2_T4_CONFIG";
/// How many holds the client child takes on its one connection.
const HOLDS: &str = "CAFFEINATE2_T4_HOLDS";
const CLIENT_ACTIVE: &str = "t4-client-active";

/// The tests that open many sockets take turns, to stay under a 256-file limit.
static MANY_SOCKETS: Mutex<()> = Mutex::new(());

fn now() -> Duration {
    clock::monotonic()
}

/// Polls `cond` every 2 ms until it holds or `limit` passes.
fn wait_until(limit: Duration, cond: impl FnMut() -> bool) -> bool {
    poll_until(limit, ms(2), cond)
}

/// The short daemon times, written to the child as `key=millis` pairs, the fake's fault, and the
/// daemon's file limit (`nofile`, 0 for the inherited one).
#[derive(Debug, Clone, Copy)]
struct Times {
    grace: u64,
    idle: u64,
    poll: u64,
    min_pause: u64,
    max: u64,
    max_holds: u64,
    fault: Option<SetFault>,
    nofile: u64,
}

impl Default for Times {
    fn default() -> Times {
        Times {
            grace: 2_000,
            idle: 4_000,
            poll: 300,
            min_pause: 1_000,
            max: 64,
            max_holds: 64,
            fault: None,
            nofile: 0,
        }
    }
}

impl Times {
    fn encode(self) -> String {
        let fault = match self.fault {
            None => "none".to_owned(),
            Some(SetFault::ErrThenLands(d)) => format!("err:{}", d.as_millis()),
            Some(SetFault::OkThenLands(d)) => format!("ok:{}", d.as_millis()),
            Some(SetFault::OkButLost) => "lost".to_owned(),
        };
        format!(
            "grace={} idle={} poll={} min_pause={} max={} max_holds={} fault={fault}",
            self.grace, self.idle, self.poll, self.min_pause, self.max, self.max_holds
        )
    }

    fn decode(text: &str) -> (Config, Option<SetFault>) {
        let mut t = Times::default();
        for pair in text.split(' ') {
            let (k, v) = pair.split_once('=').unwrap();
            let num = || v.parse::<u64>().unwrap();
            match k {
                "grace" => t.grace = num(),
                "idle" => t.idle = num(),
                "poll" => t.poll = num(),
                "min_pause" => t.min_pause = num(),
                "max" => t.max = num(),
                "max_holds" => t.max_holds = num(),
                "fault" => {
                    t.fault = match v.split_once(':') {
                        None if v == "none" => None,
                        None if v == "lost" => Some(SetFault::OkButLost),
                        Some(("err", at)) => Some(SetFault::ErrThenLands(ms(at.parse().unwrap()))),
                        Some(("ok", at)) => Some(SetFault::OkThenLands(ms(at.parse().unwrap()))),
                        _ => panic!("unknown fault {v}"),
                    }
                }
                _ => panic!("unknown key {k}"),
            }
        }
        let config = Config {
            grace: ms(t.grace),
            retry: ms(500),
            idle_exit: ms(t.idle),
            setting_poll: ms(t.poll),
            min_pause: ms(t.min_pause),
            dev_tick: ms(100),
            max_connections: usize::try_from(t.max).unwrap(),
            max_holds: usize::try_from(t.max_holds).unwrap(),
            ..Config::default()
        };
        (config, t.fault)
    }
}

/// The children's entry point. In a normal run, no role is set and this does nothing.
#[test]
#[expect(
    clippy::exit,
    reason = "the child's status is the daemon's exit status"
)]
fn child_role() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
    let inst = Instance::dev(&dir);
    if role == "daemon" {
        let (config, fault) = Times::decode(&std::env::var(CONFIG).unwrap());
        let mut platform = FakePlatform::new(&dir.join("fake"));
        if let Some(fault) = fault {
            platform = platform.fault(fault);
        }
        std::process::exit(i32::from(daemon::run(&inst, config, platform)));
    }
    // A client: take its holds on one connection, say so on stdout, and wait to be killed (or
    // give up after 30 s).
    let n: usize = std::env::var(HOLDS).unwrap().parse().unwrap();
    let conn = Connection::open(&inst, Duration::from_secs(5)).unwrap();
    let (tx, rx) = mpsc::channel();
    let holds: Vec<Hold> = (0..n)
        .map(|i| {
            let tx = tx.clone();
            let opts = HoldOptions {
                name: Some(format!("child {i}")),
                ..HoldOptions::default()
            };
            conn.acquire(opts, move |e| {
                let _ = tx.send(e);
            })
            .unwrap()
        })
        .collect();
    for _ in 0..n {
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            HoldEvent::Active
        );
    }
    // libtest has already written `test child_role ... ` on this line.
    println!("{CLIENT_ACTIVE}");
    std::thread::sleep(Duration::from_secs(30));
    drop(holds);
}

fn spawn_child(role: &str, dir: &Path, times: Times, stdout: Stdio, holds: usize) -> Child {
    let exe = std::env::current_exe().unwrap();
    let args = ["--exact", "child_role", "--nocapture", "--test-threads=1"];
    let mut cmd = if times.nofile == 0 {
        Command::new(exe)
    } else {
        // The shell lowers the limit and execs the child in its place, so the pid is the child's.
        let mut sh = Command::new("/bin/sh");
        sh.arg("-c")
            .arg(format!("ulimit -n {} && exec \"$0\" \"$@\"", times.nofile))
            .arg(exe);
        sh
    };
    cmd.args(args)
        .env(ROLE, role)
        .env(DIR, dir)
        .env(CONFIG, times.encode())
        .env(HOLDS, holds.to_string())
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(File::create(dir.join(format!("{role}.stderr"))).unwrap())
        .spawn()
        .unwrap()
}

/// One test's directory: the DEV instance and its fake files.
struct T4 {
    dir: PathBuf,
    inst: Instance,
    times: Times,
}

impl T4 {
    fn new(tag: &str, times: Times) -> T4 {
        let dir = std::env::temp_dir().join(format!("c2t4-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("fake")).unwrap();
        let inst = Instance::dev(&dir);
        assert!(inst.socket_path_fits(), "{}", inst.socket.display());
        T4 { dir, inst, times }
    }

    fn fake(&self, name: &str) -> PathBuf {
        self.dir.join("fake").join(name)
    }

    /// What `step` saw last; `None` while the file is being replaced.
    fn setting(&self) -> Option<bool> {
        match fs::read(self.fake("SleepDisabled")) {
            Ok(b) if b == b"1\n" => Some(true),
            Ok(b) if b == b"0\n" => Some(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
            _ => None,
        }
    }

    /// A write as by hand (`pmset`), atomic like the daemon's.
    fn put(&self, name: &str, text: &str) {
        let tmp = self.fake(&format!(".{name}.test"));
        fs::write(&tmp, text).unwrap();
        fs::rename(&tmp, self.fake(name)).unwrap();
    }

    fn record(&self) -> bool {
        self.inst.record.exists()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.fake("log")).unwrap_or_default()
    }

    /// The log lines that start with `prefix`.
    fn count(&self, prefix: &str) -> usize {
        self.log().lines().filter(|l| l.starts_with(prefix)).count()
    }

    /// The values written to the setting by the daemon, in order.
    fn writes(&self) -> Vec<bool> {
        self.log()
            .lines()
            .filter_map(|l| l.strip_prefix("fake-write "))
            .map(|v| v == "1")
            .collect()
    }

    /// Starts a daemon and waits for its `started` line.
    fn daemon(&self) -> Proc {
        let before = self.count("started ");
        let child = spawn_child("daemon", &self.dir, self.times, Stdio::null(), 0);
        let d = Proc { child };
        assert!(
            wait_until(Duration::from_secs(10), || self.count("started ") > before),
            "the daemon did not start; log:\n{}",
            self.log()
        );
        d
    }

    fn conn(&self) -> Connection {
        Connection::open(&self.inst, Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("open: {e:?}; log:\n{}", self.log()))
    }

    /// A hold on a connection of its own.
    fn hold(&self, opts: HoldOptions) -> Watch {
        Watch::on(&self.conn(), opts)
    }

    fn status(&self) -> proto::Status {
        client::status(&self.inst)
            .unwrap_or_else(|e| panic!("status: {e:?}; log:\n{}", self.log()))
            .status
    }
}

impl Drop for T4 {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// A child process, killed on drop so that a failing test leaves none behind.
struct Proc {
    child: Child,
}

impl Proc {
    fn pid(&self) -> i32 {
        i32::try_from(self.child.id()).unwrap()
    }

    /// A crash: SIGKILL, no `Terminate`.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let mut status = None;
        wait_until(limit, || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        status
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Spawns a client child that takes `holds` holds on one connection, and waits until they are
/// all active.
fn holding_child(t: &T4, holds: usize) -> Proc {
    let mut client = Proc {
        child: spawn_child("client", &t.dir, t.times, Stdio::piped(), holds),
    };
    let (tx, rx) = mpsc::channel();
    let out = client.child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let active = wait_until(Duration::from_secs(10), || {
        rx.try_recv().is_ok_and(|l| l.ends_with(CLIENT_ACTIVE))
    });
    assert!(active, "the client did not hold; log:\n{}", t.log());
    client
}

/// A client hold and the events it delivered, each with its arrival time.
struct Watch {
    rx: Receiver<(Duration, HoldEvent)>,
    hold: Option<Hold>,
}

impl Watch {
    fn on(conn: &Connection, opts: HoldOptions) -> Watch {
        let (tx, rx) = mpsc::channel();
        let hold = conn
            .acquire(opts, move |e| {
                let _ = tx.send((now(), e));
            })
            .unwrap();
        Watch {
            rx,
            hold: Some(hold),
        }
    }

    fn next(&self, limit: Duration) -> Option<(Duration, HoldEvent)> {
        self.rx.recv_timeout(limit).ok()
    }

    /// The next event is `want`, within `limit`; returns when it arrived.
    fn expect(&self, want: &HoldEvent, limit: Duration) -> Duration {
        match self.next(limit) {
            Some((at, e)) if e == *want => at,
            other => panic!("expected {want:?}, got {other:?}"),
        }
    }

    fn quiet(&self, limit: Duration) {
        if let Some(e) = self.next(limit) {
            panic!("expected no event, got {e:?}");
        }
    }

    fn update(&self, opts: HoldOptions) {
        self.hold.as_ref().unwrap().update(opts).unwrap();
    }

    fn release(&mut self) {
        self.hold = None;
    }
}

/// What a raw read found.
#[derive(Debug)]
enum Got {
    Msg(Message),
    Eof,
    Timeout,
}

/// A framed connection by hand, for what `client` never sends.
struct Raw {
    s: UnixStream,
    frames: FrameDecoder,
}

impl Raw {
    fn connect(inst: &Instance) -> Raw {
        Raw {
            s: UnixStream::connect(&inst.socket).unwrap(),
            frames: FrameDecoder::new(),
        }
    }

    /// The next frame body, `Err(Got::Eof)` at EOF or `Err(Got::Timeout)` after `limit`. Bytes
    /// from the daemon that are not frames fail the test.
    fn body(&mut self, limit: Duration) -> Result<Vec<u8>, Got> {
        let end = now() + limit;
        loop {
            match self.frames.next_frame() {
                Ok(Some(body)) => return Ok(body),
                Ok(None) => {}
                Err(e) => panic!("the daemon sent a bad frame: {e}"),
            }
            let left = end.saturating_sub(now());
            if left.is_zero() {
                return Err(Got::Timeout);
            }
            // EINVAL once the daemon has closed; the read below then returns at once.
            let _ = self.s.set_read_timeout(Some(left));
            let mut chunk = [0u8; 16 * 1024];
            match self.s.read(&mut chunk) {
                Ok(0) => return Err(Got::Eof),
                Ok(n) => {
                    if let Err(e) = self.frames.push(&chunk[..n]) {
                        panic!("the daemon sent a bad frame: {e}");
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err(Got::Eof),
            }
        }
    }

    fn read(&mut self, limit: Duration) -> Got {
        match self.body(limit) {
            Ok(body) => Got::Msg(
                Message::decode(&body)
                    .unwrap_or_else(|e| panic!("the daemon sent garbage: {e}: {body:?}")),
            ),
            Err(got) => got,
        }
    }

    /// The next message, within `limit`.
    fn next(&mut self, limit: Duration) -> Message {
        match self.read(limit) {
            Got::Msg(m) => m,
            other => panic!("expected a message, got {other:?}"),
        }
    }

    fn expect(&mut self, want: &Message, limit: Duration) {
        let got = self.read(limit);
        assert!(
            matches!(&got, Got::Msg(m) if m == want),
            "expected {want:?}, got {got:?}"
        );
    }

    /// The daemon closes, with nothing more said, within `limit`.
    fn expect_eof(&mut self, limit: Duration) {
        let got = self.read(limit);
        assert!(matches!(got, Got::Eof), "expected EOF, got {got:?}");
    }

    /// No message within `limit`, and still open.
    fn quiet(&mut self, limit: Duration) {
        let got = self.read(limit);
        assert!(matches!(got, Got::Timeout), "expected nothing, got {got:?}");
    }

    fn greeted(inst: &Instance) -> Raw {
        let mut r = Raw::connect(inst);
        match r.next(Duration::from_secs(5)) {
            Message::Hello(g) => {
                assert_eq!(g.proto, PROTO);
                assert_eq!(g.instance, "dev");
                assert_eq!(g.build, BUILD_ID);
            }
            other => panic!("expected the greeting, got {other:?}"),
        }
        r
    }

    fn send_bytes(&mut self, bytes: &[u8]) {
        self.s.write_all(bytes).unwrap();
    }

    fn send(&mut self, request: &Request) {
        self.send_bytes(&frame(request));
    }

    /// Acquires `hold`, granted and active.
    fn acquire(&mut self, hold: HoldId, spec: HoldSpec) {
        self.send(&Request::Acquire { hold, spec });
        self.expect(&Message::Ok { hold }, Duration::from_secs(5));
        self.expect(&active(hold), Duration::from_secs(5));
    }

    /// A raw connection with hold 1 granted and active.
    fn hold(inst: &Instance, spec: HoldSpec) -> Raw {
        let mut r = Raw::greeted(inst);
        r.acquire(1, spec);
        r
    }

    fn status(&mut self) -> proto::Status {
        self.send(&Request::Status);
        match self.next(Duration::from_secs(2)) {
            Message::Status(s) => s,
            other => panic!("expected a status, got {other:?}"),
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // A shutdown, not only a close: a child that another test spawns meanwhile may hold a
        // copy of this fd from before std set close-on-exec on it.
        let _ = self.s.shutdown(Shutdown::Both);
    }
}

fn active(hold: HoldId) -> Message {
    Message::State { hold, paused: None }
}

fn ended(hold: HoldId, reason: End) -> Message {
    Message::Ended { hold, reason }
}

/// A frame around `body`, which need not be JSON.
fn raw_frame(body: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(body.len()).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(body);
    out
}

/// A header announcing one byte more than `MAX_FRAME`.
fn oversized_header() -> Vec<u8> {
    u32::try_from(MAX_FRAME + 1).unwrap().to_be_bytes().to_vec()
}

fn named(name: &str) -> HoldSpec {
    HoldSpec {
        name: Some(name.to_owned()),
        ..HoldSpec::default()
    }
}

fn hold_opts(f: impl FnOnce(&mut HoldOptions)) -> HoldOptions {
    let mut o = HoldOptions::default();
    f(&mut o);
    o
}

fn my_pid() -> i32 {
    i32::try_from(std::process::id()).unwrap()
}

// SIGKILL of a holding child: the fake setting reads 0 within 100 ms.
#[test]
fn t4_01_sigkill_of_a_holding_child_releases_within_100ms() {
    let t = T4::new("01", Times::default());
    let _d = t.daemon();
    let mut client = holding_child(&t, 1);
    assert_eq!(t.setting(), Some(true));
    assert!(t.record());
    let killed = now();
    client.child.kill().unwrap();
    let cleared = wait_until(Duration::from_secs(2), || t.setting() == Some(false));
    let took = now().saturating_sub(killed);
    assert!(cleared, "log:\n{}", t.log());
    assert!(took < ms(100), "took {took:?}");
    assert!(wait_until(ms(500), || !t.record()));
}

// SIGKILL of a child with three holds on one connection: the close releases them all at once.
#[test]
fn t4_01_sigkill_of_a_child_with_several_holds_releases_them_all() {
    let t = T4::new("01m", Times::default());
    let _d = t.daemon();
    let mut client = holding_child(&t, 3);
    let holds = t.status().holds;
    assert_eq!(holds.len(), 3, "{holds:?}");
    assert!(
        holds.iter().all(|h| h.client_pid == client.pid()),
        "{holds:?}"
    );
    let killed = now();
    client.child.kill().unwrap();
    let cleared = wait_until(Duration::from_secs(2), || t.setting() == Some(false));
    let took = now().saturating_sub(killed);
    assert!(cleared, "log:\n{}", t.log());
    assert!(took < ms(100), "took {took:?}");
    assert!(wait_until(ms(500), || !t.record()));
    assert_eq!(t.status().holds, []);
    let closed = t
        .log()
        .lines()
        .filter(|l| l.starts_with("hold ") && l.ends_with(" ended reason=closed"))
        .count();
    assert_eq!(closed, 3, "log:\n{}", t.log());
}

// 64 open connections: the 65th gets the greeting and refusal 2 busy, then the close; existing
// holds are unaffected.
#[test]
fn t4_02_the_65th_connection_is_busy() {
    let _turn = MANY_SOCKETS.lock().unwrap_or_else(PoisonError::into_inner);
    let t = T4::new("02", Times::default());
    let _d = t.daemon();
    let w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    let mut raws: Vec<Raw> = (0..63)
        .map(|_| Raw::hold(&t.inst, HoldSpec::default()))
        .collect();
    let mut extra = Raw::greeted(&t.inst);
    extra.expect(&Refusal::Busy.message(None), Duration::from_secs(5));
    extra.expect_eof(Duration::from_secs(2));
    w.quiet(ms(300));
    assert_eq!(t.setting(), Some(true));
    raws.pop();
    let st = wait_until(Duration::from_secs(2), || {
        client::status(&t.inst).is_ok_and(|s| s.status.holds.len() == 63)
    });
    assert!(st, "STATUS lists the 63 holds left");
    w.quiet(ms(100));
}

// A silent connection, or one that sent half a frame, gets refusal 6 timeout at about 2 s; a
// connection that made a request is never timed out. Oversized, empty and malformed frames and
// JSON outside the grammar get refusal 1 bad-request and the close.
#[test]
fn t4_03_a_silent_connection_times_out_and_bad_frames_are_refused() {
    let t = T4::new("03", Times::default());
    let _d = t.daemon();
    let mut silent = Raw::greeted(&t.inst);
    let mut half = Raw::greeted(&t.inst);
    half.send_bytes(&frame(&Request::Status)[..6]);
    let mut talker = Raw::greeted(&t.inst);
    talker.status();
    let from = now();
    silent.expect(&Refusal::Timeout.message(None), Duration::from_secs(4));
    let took = now().saturating_sub(from);
    assert!(took >= ms(1_900) && took < ms(2_500), "took {took:?}");
    silent.expect_eof(Duration::from_secs(1));
    half.expect(&Refusal::Timeout.message(None), Duration::from_secs(1));
    half.expect_eof(Duration::from_secs(1));
    // F1 only waits for the first request.
    talker.status();

    let name65 = "x".repeat(65);
    let acquire = |spec: &str| {
        raw_frame(format!(r#"{{"type":"acquire","hold":1,"spec":{spec}}}"#).as_bytes())
    };
    let bad: Vec<(&str, Vec<u8>)> = vec![
        ("an oversized header", oversized_header()),
        ("an empty frame", vec![0; 4]),
        ("the 0.9 line protocol", b"HOLD\n".to_vec()),
        ("not JSON", raw_frame(b"\x00\xff\xfe")),
        ("a JSON array", raw_frame(b"[]")),
        ("no type", raw_frame(b"{}")),
        ("an unknown type", raw_frame(br#"{"type":"hold"}"#)),
        ("a server message", raw_frame(br#"{"type":"ok","hold":1}"#)),
        (
            "an unknown field",
            raw_frame(br#"{"type":"status","extra":1}"#),
        ),
        ("an unknown spec field", acquire(r#"{"colour":"red"}"#)),
        ("no spec", raw_frame(br#"{"type":"acquire","hold":1}"#)),
        (
            "a negative hold",
            raw_frame(br#"{"type":"acquire","hold":-1,"spec":{}}"#),
        ),
        (
            "a string hold",
            raw_frame(br#"{"type":"release","hold":"1"}"#),
        ),
        ("floor 101", acquire(r#"{"floor":101}"#)),
        ("floor -1", acquire(r#"{"floor":-1}"#)),
        ("deadline 0", acquire(r#"{"deadline":0}"#)),
        (
            "deadline over 365 days",
            acquire(r#"{"deadline":31536001}"#),
        ),
        ("on_behalf_of 0", acquire(r#"{"on_behalf_of":0}"#)),
        ("on_behalf_of 99999", acquire(r#"{"on_behalf_of":99999}"#)),
        ("an empty name", acquire(r#"{"name":""}"#)),
        (
            "a control character in the name",
            acquire(r#"{"name":"a\nb"}"#),
        ),
        (
            "a 65-byte name",
            acquire(&format!(r#"{{"name":"{name65}"}}"#)),
        ),
        ("a mistyped flag", acquire(r#"{"resume":1}"#)),
        ("trailing bytes", raw_frame(br#"{"type":"status"} x"#)),
        (
            "a duplicate key",
            raw_frame(br#"{"type":"release","hold":1,"hold":2}"#),
        ),
        ("a duplicate spec key", acquire(r#"{"floor":1,"floor":2}"#)),
    ];
    for (what, bytes) in &bad {
        let mut r = Raw::greeted(&t.inst);
        r.send_bytes(bytes);
        let got = r.read(Duration::from_secs(2));
        assert!(
            matches!(&got, Got::Msg(m) if *m == Refusal::BadRequest.message(None)),
            "{what}: {got:?}"
        );
        let got = r.read(Duration::from_secs(1));
        assert!(matches!(got, Got::Eof), "{what}: {got:?}");
    }
    assert_eq!(
        t.count("connection refused: bad request: "),
        bad.len(),
        "log:\n{}",
        t.log()
    );
    assert_eq!(
        t.count("hold "),
        0,
        "nothing was granted; log:\n{}",
        t.log()
    );
    assert_eq!(t.writes(), [false; 0]);
    assert!(client::status(&t.inst).is_ok());
}

// Daemon restart with the record present: both holds of one connection hear `Reconnecting`,
// then `Active` again, and the fake's write log never shows 0 in between.
#[test]
fn t4_04_restart_with_the_record_present_reconnects_without_a_clear() {
    let t = T4::new(
        "04a",
        Times {
            grace: 3_000,
            ..Times::default()
        },
    );
    let mut d = t.daemon();
    let conn = t.conn();
    let mut a = Watch::on(&conn, HoldOptions::default());
    let mut b = Watch::on(&conn, hold_opts(|o| o.resume = true));
    drop(conn);
    for w in [&a, &b] {
        w.expect(&HoldEvent::Active, Duration::from_secs(5));
    }
    d.kill();
    for w in [&a, &b] {
        w.expect(&HoldEvent::Reconnecting, Duration::from_secs(2));
    }
    assert_eq!(t.setting(), Some(true));
    assert!(t.record());
    let _d2 = t.daemon();
    for w in [&a, &b] {
        w.expect(&HoldEvent::Active, Duration::from_secs(5));
    }
    assert!(!t.writes().contains(&false), "log:\n{}", t.log());
    assert_eq!(t.setting(), Some(true));
    assert_eq!(t.status().holds.len(), 2);
    a.release();
    b.quiet(ms(300));
    assert_eq!(t.setting(), Some(true));
    b.release();
    assert!(
        wait_until(Duration::from_secs(6), || t.setting() == Some(false)),
        "log:\n{}",
        t.log()
    );
    assert!(wait_until(Duration::from_secs(1), || !t.record()));
}

// Grace expiry with no client: 0, record gone.
#[test]
fn t4_04_grace_expiry_with_no_client_clears_and_removes() {
    let t = T4::new(
        "04b",
        Times {
            grace: 1_500,
            ..Times::default()
        },
    );
    let mut d = t.daemon();
    let raw = Raw::hold(&t.inst, HoldSpec::default());
    d.kill();
    drop(raw);
    assert_eq!(t.setting(), Some(true));
    let restarted = now();
    let _d2 = t.daemon();
    let cleared = wait_until(Duration::from_secs(5), || t.setting() == Some(false));
    let took = now().saturating_sub(restarted);
    assert!(cleared, "log:\n{}", t.log());
    assert!(
        took >= ms(1_500),
        "cleared {took:?} after the restart, inside the grace"
    );
    assert!(wait_until(Duration::from_secs(1), || !t.record()));
}

// 0 written to the fake during an owned hold: `Ended(Override)` within one poll, record removed,
// no 1 written afterwards.
#[test]
fn t4_05_a_hand_clear_ends_the_hold_with_override() {
    let t = T4::new("05", Times::default());
    let _d = t.daemon();
    let w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    assert!(t.record());
    let writes = t.writes();
    t.put("SleepDisabled", "0\n");
    let from = now();
    let at = w.expect(
        &HoldEvent::Ended(EndReason::Override),
        Duration::from_secs(2),
    );
    assert!(
        at.saturating_sub(from) < ms(300 + 150),
        "took {:?}",
        at.saturating_sub(from)
    );
    assert!(wait_until(Duration::from_secs(1), || !t.record()));
    std::thread::sleep(ms(700));
    assert_eq!(t.writes(), writes, "nothing written after the override");
    assert_eq!(t.setting(), Some(false));
}

// Three holds with different specs on one connection. 14% on battery, floor=15: resume=1 →
// paused battery, resume=0 → ended battery; AC → active no earlier than 60 s after the trip.
// floor=0 at 1% trips nothing. A new hold at the floor without resume is refused (3 battery).
// Power error trips nothing and logs one error: power-unreadable … line. (The 60 s minimum pause
// is 1 s here.)
#[test]
fn t4_06_the_battery_floor_pauses_ends_and_resumes() {
    let t = T4::new("06", Times::default());
    t.put("power", "source=ac percent=80\n");
    let _d = t.daemon();
    let conn = t.conn();
    let a = Watch::on(&conn, hold_opts(|o| o.resume = true));
    let b = Watch::on(&conn, hold_opts(|o| o.resume = false));
    let c = Watch::on(&conn, hold_opts(|o| o.battery_floor = 0));
    for w in [&a, &b, &c] {
        w.expect(&HoldEvent::Active, Duration::from_secs(5));
    }
    let trip = now();
    t.put("power", "source=battery percent=14\n");
    a.expect(&HoldEvent::Paused(Limit::Battery), Duration::from_secs(2));
    b.expect(
        &HoldEvent::Ended(EndReason::Battery),
        Duration::from_secs(2),
    );
    let refused = Watch::on(&conn, hold_opts(|o| o.resume = false));
    refused.expect(
        &HoldEvent::Refused(ClientError::Refused {
            code: 3,
            name: "battery".to_owned(),
        }),
        Duration::from_secs(2),
    );
    t.put("power", "source=ac percent=14\n");
    let resumed = a.expect(&HoldEvent::Active, Duration::from_secs(3));
    assert!(
        resumed.saturating_sub(trip) >= ms(1_000),
        "resumed {:?} after the trip",
        resumed.saturating_sub(trip)
    );
    c.quiet(ms(100));

    t.put("power", "source=battery percent=1\n");
    a.expect(&HoldEvent::Paused(Limit::Battery), Duration::from_secs(2));
    c.quiet(ms(400));
    assert_eq!(t.setting(), Some(true), "floor=0 keeps holding");

    t.put("power", "error\n");
    std::thread::sleep(ms(600));
    c.quiet(ms(100));
    a.quiet(ms(100));
    assert_eq!(t.setting(), Some(true));
    assert_eq!(
        t.count("error: power-unreadable 0x"),
        1,
        "log:\n{}",
        t.log()
    );
}

// thermal=1 resume=1: sleeping pauses; trapping resumes it after 60 s (the lid is open).
// resume=0: sleeping ends it. thermal=0: sleeping does nothing.
#[test]
fn t4_07_the_heat_rule_pauses_ends_and_resumes() {
    let t = T4::new("07", Times::default());
    let _d = t.daemon();
    let a = t.hold(hold_opts(|o| o.resume = true));
    let b = t.hold(hold_opts(|o| o.resume = false));
    let c = t.hold(hold_opts(|o| o.thermal = false));
    for w in [&a, &b, &c] {
        w.expect(&HoldEvent::Active, Duration::from_secs(5));
    }
    let trip = now();
    t.put("thermal", "sleeping\n");
    a.expect(&HoldEvent::Paused(Limit::Thermal), Duration::from_secs(2));
    b.expect(
        &HoldEvent::Ended(EndReason::Thermal),
        Duration::from_secs(2),
    );
    t.put("thermal", "trapping\n");
    let resumed = a.expect(&HoldEvent::Active, Duration::from_secs(3));
    assert!(
        resumed.saturating_sub(trip) >= ms(1_000),
        "resumed {:?} after the trip",
        resumed.saturating_sub(trip)
    );
    c.quiet(ms(100));
    assert_eq!(t.setting(), Some(true));
}

// §4.2: with the lid closed (and closing it sleeps the Mac), a thermal pause does not resume
// when the Mac cools; it resumes once the power source changes after the pause, or the lid opens.
// A lid closed on an external display is not open (the Mac may only be dark-waking there).
#[test]
fn t4_07_a_thermal_pause_with_the_lid_closed_resumes_only_on_evidence_of_use() {
    let t = T4::new("07l", Times::default());
    t.put("lid", "closed\n");
    t.put("power", "source=ac percent=80\n");
    let _d = t.daemon();
    let a = t.hold(hold_opts(|o| o.resume = true));
    a.expect(&HoldEvent::Active, Duration::from_secs(5));

    t.put("thermal", "sleeping\n");
    a.expect(&HoldEvent::Paused(Limit::Thermal), Duration::from_secs(2));
    t.put("thermal", "nominal\n");
    a.quiet(ms(1_500));
    t.put("power", "source=battery percent=80\n");
    a.expect(&HoldEvent::Active, Duration::from_secs(2));

    t.put("thermal", "sleeping\n");
    a.expect(&HoldEvent::Paused(Limit::Thermal), Duration::from_secs(2));
    t.put("thermal", "nominal\n");
    a.quiet(ms(1_500));
    t.put("lid", "closed-display\n");
    a.quiet(ms(1_500));
    t.put("lid", "open\n");
    a.expect(&HoldEvent::Active, Duration::from_secs(2));
    assert_eq!(t.setting(), Some(true));
}

// SIGTERM: `Ended{shutdown}`, then refusal 5 and the close; setting 0, exit 0.
#[test]
fn t4_08_sigterm_ends_holds_clears_and_exits_0() {
    let t = T4::new("08", Times::default());
    let mut d = t.daemon();
    let mut raw = Raw::hold(&t.inst, HoldSpec::default());
    assert_eq!(t.setting(), Some(true));
    proc::signal(d.pid(), libc::SIGTERM).unwrap();
    raw.expect(&ended(1, End::Shutdown), Duration::from_secs(3));
    raw.expect(&Refusal::ShuttingDown.message(None), Duration::from_secs(1));
    raw.expect_eof(Duration::from_secs(1));
    let status = d.exit_within(Duration::from_secs(3)).expect("exited");
    assert_eq!(status.code(), Some(0), "log:\n{}", t.log());
    assert_eq!(t.setting(), Some(false));
    assert!(!t.record());
}

// Setting already 1 with no record: hold and release leave it at 1, since a setting made by hand
// is never undone.
#[test]
fn t4_09_a_setting_made_by_hand_survives_hold_and_release() {
    let t = T4::new("09", Times::default());
    t.put("SleepDisabled", "1\n");
    let _d = t.daemon();
    let mut w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    assert!(!t.record());
    w.release();
    std::thread::sleep(ms(800));
    assert_eq!(t.setting(), Some(true));
    assert!(!t.record());
    assert_eq!(t.writes(), [false; 0], "log:\n{}", t.log());
}

// deadline=1: `Ended(Deadline)` within 1.1 s.
#[test]
fn t4_10_deadline_1_ends_within_1_1s() {
    let t = T4::new("10", Times::default());
    let _d = t.daemon();
    let conn = t.conn();
    let from = now();
    let w = Watch::on(
        &conn,
        hold_opts(|o| o.deadline = Some(Duration::from_secs(1))),
    );
    w.expect(&HoldEvent::Active, Duration::from_secs(2));
    let at = w.expect(
        &HoldEvent::Ended(EndReason::Deadline),
        Duration::from_secs(2),
    );
    assert!(
        at.saturating_sub(from) <= ms(1_100),
        "took {:?}",
        at.saturating_sub(from)
    );
    assert!(wait_until(Duration::from_secs(1), || t.setting() == Some(false)));
}

// The last hold ends with the fake lid closed: one sleep, 2 s after the clear. The lid opening
// within those 2 s cancels the next one.
#[test]
fn t4_the_last_hold_ending_with_the_lid_closed_sleeps_the_mac() {
    let t = T4::new(
        "lid",
        Times {
            idle: 10_000,
            ..Times::default()
        },
    );
    t.put("lid", "closed\n");
    let _d = t.daemon();
    let sleeps = || t.log().lines().filter(|l| *l == "fake-sleep").count();
    let mut w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    w.release();
    assert!(wait_until(Duration::from_secs(2), || t.setting() == Some(false)));
    let cleared = now();
    assert!(
        wait_until(Duration::from_secs(5), || sleeps() == 1),
        "log:\n{}",
        t.log()
    );
    let took = now().saturating_sub(cleared);
    assert!(took >= ms(1_900), "slept {took:?} after the clear");
    assert!(
        t.log()
            .contains("sleep requested (lid closed, no active hold)\nfake-sleep\n"),
        "log:\n{}",
        t.log()
    );

    let mut w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    w.release();
    assert!(wait_until(Duration::from_secs(2), || t.setting() == Some(false)));
    t.put("lid", "open\n");
    std::thread::sleep(ms(2_500));
    assert_eq!(sleeps(), 1, "log:\n{}", t.log());
}

/// Replaces the per-run values of a status frame's JSON with the golden's placeholders, and puts
/// each hold on a line of its own.
fn normalise_status(body: &str) -> String {
    let mut s = body.to_owned();
    for key in ["since", "uid", "client_pid"] {
        let pat = format!("\"{key}\":");
        let mut out = String::new();
        let mut rest = s.as_str();
        while let Some(i) = rest.find(&pat) {
            let (head, tail) = rest.split_at(i + pat.len());
            out.push_str(head);
            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
            let _ = write!(out, "\"<{key}>\"");
            rest = &tail[digits..];
        }
        out.push_str(rest);
        s = out;
    }
    let mut s = s
        .replace("\"holds\":[", "\"holds\":[\n")
        .replace("},{\"id\":", "},\n{\"id\":")
        .replace("}]}", "}\n]}");
    s.push('\n');
    s
}

// A status with 64 holds and 64-byte multi-byte names, all on one connection, arrives complete
// and equals the golden JSON. The 65th hold is refused (2 busy) and the connection stays.
#[test]
fn t4_11_status_with_64_holds_equals_the_golden() {
    let t = T4::new("11", Times::default());
    let _d = t.daemon();
    let mut holder = Raw::greeted(&t.inst);
    let mut batch = Vec::new();
    for i in 1..=64 {
        let name = format!("{i:02}{}", "é".repeat(31));
        assert_eq!(name.len(), 64);
        batch.extend(frame(&Request::Acquire {
            hold: i,
            spec: named(&name),
        }));
    }
    holder.send_bytes(&batch);
    let mut oks = 0;
    let mut actives = 0;
    while oks + actives < 128 {
        match holder.next(Duration::from_secs(5)) {
            Message::Ok { .. } => oks += 1,
            Message::State { paused: None, .. } => actives += 1,
            other => panic!("expected Ok or State, got {other:?}"),
        }
    }
    holder.send(&Request::Acquire {
        hold: 65,
        spec: HoldSpec::default(),
    });
    holder.expect(&Refusal::Busy.message(Some(65)), Duration::from_secs(2));

    let mut r = Raw::greeted(&t.inst);
    r.send(&Request::Status);
    // Read late, so the daemon must queue what the socket buffer cannot take (rule 4).
    std::thread::sleep(ms(300));
    let body = r.body(Duration::from_secs(3)).unwrap();
    assert!(body.len() > 8 * 1024, "{} bytes", body.len());
    let Ok(Message::Status(status)) = Message::decode(&body) else {
        panic!("not a status: {body:?}");
    };
    assert_eq!(status.holds.len(), 64);
    for h in &status.holds {
        assert_eq!(h.client_pid, my_pid(), "{h:?}");
        assert_eq!(h.uid, caffeinate2_sys::user::euid(), "{h:?}");
    }
    let got = normalise_status(std::str::from_utf8(&body).unwrap());
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/helper_status/status_64.json");
    let golden = fs::read_to_string(&path).unwrap_or_default();
    if got != golden {
        let actual = t.dir.join("status_64.json");
        fs::write(&actual, &got).unwrap();
        panic!(
            "the status differs from {}; this run's is {}",
            path.display(),
            actual.display()
        );
    }
    assert_eq!(holder.status().holds.len(), 64, "the holder is still open");
}

// FakePlatform applies the first SetSleep(true) 2 s after reporting Err: `Ended(error:set-failed)`;
// the record stays until the fake reads 0 after our clear; then it is removed and the daemon
// idles out with the setting at 0.
#[test]
fn t4_12_a_set_that_fails_and_lands_late_is_cleared_before_the_record_goes() {
    let t = T4::new(
        "12",
        Times {
            fault: Some(SetFault::ErrThenLands(ms(2_000))),
            idle: 1_500,
            ..Times::default()
        },
    );
    let mut d = t.daemon();
    let w = t.hold(HoldOptions::default());
    w.expect(
        &HoldEvent::Ended(EndReason::Error("set-failed".to_owned())),
        Duration::from_secs(5),
    );
    let status = d.exit_within(Duration::from_secs(6)).expect("idled out");
    assert_eq!(status.code(), Some(0));
    assert_eq!(t.setting(), Some(false));
    assert!(!t.record());
    let log = t.log();
    let at = |needle: &str| {
        log.lines()
            .position(|l| l.starts_with(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in:\n{log}"))
    };
    assert!(at("error: set-failed 0x") < at("fake-write 1"), "{log}");
    assert!(at("fake-write 1") < at("fake-write 0"), "{log}");
    assert!(
        at("fake-write 0") < at("sleep enabled (record removed)"),
        "{log}"
    );
    assert!(
        at("sleep enabled (record removed)") < at("exiting reason=idle"),
        "{log}"
    );
    assert_eq!(t.writes(), [true, false]);
}

// Dropping the hold is the release, also while the client is reconnecting: no event follows and
// no hold reappears when the helper comes back.
#[test]
fn t4_client_a_hold_dropped_while_reconnecting_stays_released() {
    let t = T4::new(
        "cl",
        Times {
            grace: 1_000,
            ..Times::default()
        },
    );
    let mut d = t.daemon();
    let mut w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    d.kill();
    w.expect(&HoldEvent::Reconnecting, Duration::from_secs(2));
    w.release();
    let _d2 = t.daemon();
    assert!(
        wait_until(Duration::from_secs(4), || t.setting() == Some(false)),
        "log:\n{}",
        t.log()
    );
    let st = client::status(&t.inst).unwrap();
    assert_eq!(st.status.holds, []);
    assert_eq!(st.greeting.instance, "dev");
    w.quiet(ms(1_200));
}

// The event loop's own limits: garbage, floods of connections and a reader that never reads do
// not stall or exhaust the daemon. A reader whose unread output passes 256 KiB is dropped, with
// its hold.
#[test]
fn t4_robustness_garbage_floods_and_a_slow_reader() {
    let _turn = MANY_SOCKETS.lock().unwrap_or_else(PoisonError::into_inner);
    let t = T4::new("rb", Times::default());
    let _d = t.daemon();
    let w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));

    // A flood: connections that close at once, send garbage, take holds and close, or stay silent
    // past the limit.
    let mut busy = frame(&Request::Acquire {
        hold: 1,
        spec: HoldSpec {
            resume: true,
            ..HoldSpec::default()
        },
    });
    busy.extend(frame(&Request::Acquire {
        hold: 2,
        spec: HoldSpec::default(),
    }));
    busy.extend(frame(&Request::Status));
    for round in 0..4 {
        let mut open = Vec::new();
        for i in 0..80 {
            let Ok(mut s) = UnixStream::connect(&t.inst.socket) else {
                continue;
            };
            match i % 4 {
                0 => {
                    let _ = s.shutdown(Shutdown::Both);
                }
                1 => {
                    let _ = s.write_all(&[0xff; 600]);
                }
                2 => {
                    let _ = s.write_all(&busy);
                }
                _ => {}
            }
            open.push(s);
        }
        for s in &open {
            let _ = s.shutdown(Shutdown::Both);
        }
        // EOFs and the next accept may arrive in one batch in any order, so `busy` is possible
        // for a moment.
        let served = wait_until(Duration::from_secs(3), || {
            client::status(&t.inst).is_ok_and(|s| s.status.holds.len() == 1)
        });
        assert!(served, "round {round}; log:\n{}", t.log());
    }

    // A slow reader: a status for 60 named holds is beyond the socket buffer, and nobody reads
    // the 40 it asks for.
    let mut holder = Raw::greeted(&t.inst);
    let mut batch = Vec::new();
    for i in 1..=58 {
        batch.extend(frame(&Request::Acquire {
            hold: i,
            spec: named(&"é".repeat(32)),
        }));
    }
    holder.send_bytes(&batch);
    assert!(
        wait_until(Duration::from_secs(3), || t.status().holds.len() == 59),
        "log:\n{}",
        t.log()
    );
    let mut slow = Raw::hold(&t.inst, named(&"é".repeat(32)));
    let from = now();
    let st = client::status(&t.inst).expect("served beside a stalled reader");
    assert_eq!(st.status.holds.len(), 60);
    let mut flood = Vec::new();
    for _ in 0..40 {
        flood.extend(frame(&Request::Status));
    }
    slow.send_bytes(&flood);
    let st = client::status(&t.inst).expect("served beside a stalled reader");
    assert!(now().saturating_sub(from) < ms(500));
    // Over 256 KiB unread: the slow reader is an EOF, and its hold goes.
    let dropped = wait_until(Duration::from_secs(2), || t.status().holds.len() == 59);
    assert!(
        dropped,
        "{} holds; log:\n{}",
        st.status.holds.len(),
        t.log()
    );
    let mut statuses = 0;
    loop {
        match slow.read(Duration::from_secs(1)) {
            Got::Msg(Message::Status(_)) => statuses += 1,
            Got::Msg(m) => panic!("{m:?}"),
            Got::Eof => break,
            Got::Timeout => panic!("the slow reader was not closed"),
        }
    }
    assert!(statuses < 40, "the replies were cut off ({statuses})");
    w.quiet(ms(10));
    assert_eq!(t.setting(), Some(true));
}

// Rule 2: before a request that reads, the daemon reads the setting. With the setting poll at
// 60 s, a status shows a change made by hand a moment ago.
#[test]
fn t4_rule2_status_shows_a_setting_changed_by_hand() {
    let t = T4::new(
        "r2",
        Times {
            poll: 60_000,
            idle: 60_000,
            ..Times::default()
        },
    );
    let _d = t.daemon();
    let read = || t.status().sleep_disabled;
    assert_eq!(read(), Some(false));
    t.put("SleepDisabled", "1\n");
    assert_eq!(read(), Some(true));
    t.put("SleepDisabled", "0\n");
    assert_eq!(read(), Some(false));
    t.put("SleepDisabled", "on\n");
    assert_eq!(read(), None, "a failed read is unknown");
}

// Rule 1: a write counts only once a read-back shows it, reading at 15, 65, 165 ms … up to
// 0.9 s. A write that reports Ok but shows 300 ms later: `Active` comes only once the setting
// reads 1.
#[test]
fn t4_rule1_a_write_that_shows_late_is_read_back_before_active() {
    let t = T4::new(
        "r1a",
        Times {
            fault: Some(SetFault::OkThenLands(ms(300))),
            ..Times::default()
        },
    );
    let _d = t.daemon();
    let conn = t.conn();
    let from = now();
    let w = Watch::on(&conn, HoldOptions::default());
    let at = w.expect(&HoldEvent::Active, Duration::from_secs(5));
    assert_eq!(t.setting(), Some(true), "Active before the setting showed");
    let took = at.saturating_sub(from);
    assert!(took >= ms(300) && took < ms(1_000), "took {took:?}");
    assert_eq!(t.count("error:"), 0, "log:\n{}", t.log());
}

// Rule 1: a write that reports Ok and never shows ends the hold with `error:set-failed` once the
// 0.9 s of read-backs are over. The daemon then clears the setting, removes the record and idles
// out with the setting at 0.
#[test]
fn t4_rule1_a_write_that_never_shows_ends_the_hold_with_set_failed() {
    let t = T4::new(
        "r1b",
        Times {
            fault: Some(SetFault::OkButLost),
            idle: 1_500,
            ..Times::default()
        },
    );
    let mut d = t.daemon();
    let conn = t.conn();
    let from = now();
    let w = Watch::on(&conn, HoldOptions::default());
    let at = w.expect(
        &HoldEvent::Ended(EndReason::Error("set-failed".to_owned())),
        Duration::from_secs(5),
    );
    let took = at.saturating_sub(from);
    assert!(
        took >= ms(800) && took < ms(1_500),
        "ended after {took:?}; the read-backs take up to 0.9 s"
    );
    drop(conn);
    let status = d.exit_within(Duration::from_secs(6)).expect("idled out");
    assert_eq!(status.code(), Some(0));
    assert_eq!(t.setting(), Some(false));
    assert!(!t.record());
    let log = t.log();
    let at = |needle: &str| {
        log.lines()
            .position(|l| l.starts_with(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in:\n{log}"))
    };
    assert!(at("error: set-failed 0x") < at("fake-write 0"), "{log}");
    assert!(
        at("fake-write 0") < at("sleep enabled (record removed)"),
        "{log}"
    );
    assert_eq!(t.writes(), [false], "the lost write never landed");
}

/// Sends a valid `Acquire` and `bad` in one write, and checks that the connection is refused
/// with nothing applied: no write of the setting, no record, no hold.
fn good_then_bad_in_one_write(tag: &str, bad: &[(&str, Vec<u8>)]) {
    let t = T4::new(tag, Times::default());
    let _d = t.daemon();
    for (what, bytes) in bad {
        let mut r = Raw::greeted(&t.inst);
        let mut both = frame(&Request::Acquire {
            hold: 1,
            spec: HoldSpec::default(),
        });
        both.extend_from_slice(bytes);
        r.send_bytes(&both);
        let got = r.read(Duration::from_secs(2));
        assert!(
            matches!(&got, Got::Msg(m) if *m == Refusal::BadRequest.message(None)),
            "{what}: {got:?}"
        );
        let got = r.read(Duration::from_secs(1));
        assert!(matches!(got, Got::Eof), "{what}: {got:?}");
    }
    // Long enough for a write and its read-back to have shown in the log.
    std::thread::sleep(ms(300));
    assert_eq!(t.writes(), [false; 0], "log:\n{}", t.log());
    assert!(!t.record());
    assert_eq!(t.setting(), Some(false));
    assert_eq!(t.status().holds, []);
    assert_eq!(
        t.count("hold "),
        0,
        "nothing was granted; log:\n{}",
        t.log()
    );
    assert_eq!(
        t.count("connection refused: bad request: "),
        bad.len(),
        "log:\n{}",
        t.log()
    );
}

// Rule 3: a valid `Acquire` followed in the same write by a frame outside the grammar is refused
// whole (1 bad-request, then the close), and `SleepDisabled` is never written.
#[test]
fn t4_rule3_a_bad_frame_after_a_good_one_never_flips_sleep_disabled() {
    good_then_bad_in_one_write(
        "r3a",
        &[
            (
                "a value out of range",
                raw_frame(br#"{"type":"acquire","hold":2,"spec":{"floor":101}}"#),
            ),
            ("an unknown type", raw_frame(br#"{"type":"hold"}"#)),
            ("not JSON", raw_frame(b"garbage")),
        ],
    );
}

// Rule 3, the header variant: an oversized or empty frame header right behind a valid `Acquire`.
#[test]
fn t4_rule3_a_bad_header_after_a_good_frame_never_flips_sleep_disabled() {
    good_then_bad_in_one_write(
        "r3b",
        &[
            ("an oversized header", oversized_header()),
            ("an empty frame", vec![0; 4]),
        ],
    );
}

// Rule 3 on a live connection: a bad frame after its holds were granted refuses the connection
// (1 bad-request, then the close) and ends its holds; the setting goes back to 0.
#[test]
fn t4_rule3_a_bad_frame_on_a_live_connection_ends_its_holds() {
    let t = T4::new("r3c", Times::default());
    let _d = t.daemon();
    let mut r = Raw::hold(&t.inst, HoldSpec::default());
    r.acquire(2, HoldSpec::default());
    assert_eq!(t.setting(), Some(true));
    r.send_bytes(&raw_frame(b"y"));
    r.expect(&Refusal::BadRequest.message(None), Duration::from_secs(2));
    r.expect_eof(Duration::from_secs(1));
    assert!(wait_until(Duration::from_secs(1), || t.setting() == Some(false)));
    assert_eq!(t.status().holds, []);
    assert_eq!(
        t.count("connection refused: bad request: "),
        1,
        "log:\n{}",
        t.log()
    );
    let refused = t
        .log()
        .lines()
        .filter(|l| l.starts_with("hold ") && l.ends_with(" ended reason=bad-request"))
        .count();
    assert_eq!(refused, 2, "log:\n{}", t.log());
}

// Without `name`, the daemon uses `proc_name(client_pid)`.
#[test]
fn t4_a_hold_without_a_name_is_named_after_the_client_process() {
    let t = T4::new("nm", Times::default());
    let _d = t.daemon();
    let _raw = Raw::hold(&t.inst, HoldSpec::default());
    let holds = t.status().holds;
    let exe = std::env::current_exe().unwrap();
    let me = exe.file_name().unwrap().to_str().unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].name, me);
    assert_eq!(holds[0].client_pid, my_pid());
}

// One `Connection` carries several holds with different specs. Releasing one ends only that one
// (`hold N ended reason=released`); the others stay, also after the `Connection` handle is gone,
// and the setting goes to 0 only when the last is released.
#[test]
fn t4_one_connection_carries_several_holds() {
    let t = T4::new("mx", Times::default());
    let _d = t.daemon();
    let conn = t.conn();
    let opts = |name: &str| HoldOptions {
        name: Some(name.to_owned()),
        ..HoldOptions::default()
    };
    let mut a = Watch::on(&conn, opts("a"));
    let mut b = Watch::on(
        &conn,
        HoldOptions {
            resume: true,
            ..opts("b")
        },
    );
    let mut c = Watch::on(
        &conn,
        HoldOptions {
            deadline: Some(Duration::from_secs(60)),
            battery_floor: 0,
            ..opts("c")
        },
    );
    for w in [&a, &b, &c] {
        w.expect(&HoldEvent::Active, Duration::from_secs(5));
    }
    let holds = t.status().holds;
    let names: Vec<&str> = holds.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);
    assert!(holds.iter().all(|h| h.client_pid == my_pid()));
    assert_eq!(
        (holds[1].resume, holds[2].floor, holds[2].deadline.is_some()),
        (true, 0, true)
    );

    a.release();
    b.quiet(ms(300));
    c.quiet(ms(10));
    let names: Vec<String> = t.status().holds.into_iter().map(|h| h.name).collect();
    assert_eq!(names, ["b", "c"]);
    assert_eq!(
        t.count("hold 1 ended reason=released"),
        1,
        "log:\n{}",
        t.log()
    );
    drop(conn);
    b.quiet(ms(200));
    assert_eq!(t.setting(), Some(true));
    b.release();
    c.quiet(ms(200));
    assert_eq!(t.setting(), Some(true));
    c.release();
    assert!(wait_until(Duration::from_secs(2), || t.setting() == Some(false)));
    assert!(wait_until(Duration::from_secs(1), || !t.record()));
}

// A macOS without `IOPMSetSystemPowerSetting` (the fake `unsupported` file): the daemon boots and
// stays up, the client's hold is refused with 11 unsupported, status says so, and nothing is
// ever written.
#[test]
fn t4_a_missing_setter_refuses_holds_with_unsupported() {
    let t = T4::new("un", Times::default());
    fs::write(t.fake("unsupported"), "").unwrap();
    let mut d = t.daemon();
    let w = t.hold(HoldOptions::default());
    w.expect(
        &HoldEvent::Refused(ClientError::Refused {
            code: 11,
            name: "unsupported".to_owned(),
        }),
        Duration::from_secs(5),
    );
    assert!(t.status().unsupported);
    assert!(d.child.try_wait().unwrap().is_none(), "the daemon exited");
    assert!(t.writes().is_empty(), "log:\n{}", t.log());
    assert!(t.log().contains("error: unsupported"), "log:\n{}", t.log());
}

// Per-hold requests on a raw connection: `Release` answers `Ended{released}` and leaves the other
// hold; a `Release` or `Update` of a hold the connection does not have is refused 9
// unknown-hold, an `Acquire` with a live id 10 duplicate-hold, and the connection stays.
#[test]
fn t4_per_hold_requests_and_refusals() {
    let t = T4::new("ph", Times::default());
    let _d = t.daemon();
    let mut r = Raw::hold(&t.inst, named("one"));
    r.acquire(2, named("two"));
    r.send(&Request::Release { hold: 1 });
    r.expect(&ended(1, End::Released), Duration::from_secs(2));
    r.quiet(ms(300));
    let names: Vec<String> = r.status().holds.into_iter().map(|h| h.name).collect();
    assert_eq!(names, ["two"]);
    assert_eq!(t.setting(), Some(true));

    r.send(&Request::Release { hold: 1 });
    r.expect(
        &Refusal::UnknownHold.message(Some(1)),
        Duration::from_secs(2),
    );
    r.send(&Request::Update {
        hold: 7,
        spec: HoldSpec::default(),
    });
    r.expect(
        &Refusal::UnknownHold.message(Some(7)),
        Duration::from_secs(2),
    );
    r.send(&Request::Acquire {
        hold: 2,
        spec: HoldSpec::default(),
    });
    r.expect(
        &Refusal::DuplicateHold.message(Some(2)),
        Duration::from_secs(2),
    );
    // The id of a released hold may be used again.
    r.acquire(1, named("one again"));
    assert_eq!(r.status().holds.len(), 2);
    assert_eq!(t.setting(), Some(true));
}

// `Hold::update`: tags the hold with the program it is for (status shows `pid`), renames it,
// and restarts its deadline from the update; nothing is delivered for the update itself.
#[test]
fn t4_update_tags_the_pid_and_changes_the_deadline() {
    let t = T4::new("up", Times::default());
    let _d = t.daemon();
    let w = t.hold(hold_opts(|o| o.deadline = Some(Duration::from_secs(60))));
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    assert_eq!(t.status().holds[0].pid, None);
    let from = now();
    w.update(HoldOptions {
        on_behalf_of: Some(4_242),
        name: Some("updated".to_owned()),
        deadline: Some(Duration::from_secs(1)),
        ..HoldOptions::default()
    });
    let tagged = wait_until(Duration::from_secs(1), || {
        let h = &t.status().holds[0];
        h.pid == Some(4_242) && h.name == "updated"
    });
    assert!(tagged, "{:?}", t.status().holds);
    let at = w.expect(
        &HoldEvent::Ended(EndReason::Deadline),
        Duration::from_secs(3),
    );
    let took = at.saturating_sub(from);
    assert!(
        took >= ms(900) && took < ms(1_600),
        "ended {took:?} after the update"
    );
    let line = t
        .log()
        .lines()
        .find(|l| l.starts_with("hold 1 updated "))
        .map(str::to_owned);
    assert!(
        line.as_deref()
            .is_some_and(|l| l.contains(" pid=4242 ") && l.contains(" name=\"updated\" ")),
        "log:\n{}",
        t.log()
    );
}

// `Hold::update` applies the limits at once: a floor above the battery pauses a resuming hold,
// and dropping `resume` from a paused hold ends it with the pause's reason.
#[test]
fn t4_update_applies_the_limits_at_once() {
    let t = T4::new("ul", Times::default());
    t.put("power", "source=battery percent=50\n");
    let _d = t.daemon();
    let w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    w.update(hold_opts(|o| {
        o.battery_floor = 60;
        o.resume = true;
    }));
    w.expect(&HoldEvent::Paused(Limit::Battery), Duration::from_secs(1));
    w.update(hold_opts(|o| {
        o.battery_floor = 60;
        o.resume = false;
    }));
    w.expect(
        &HoldEvent::Ended(EndReason::Battery),
        Duration::from_secs(1),
    );
    assert!(wait_until(Duration::from_secs(1), || t.setting() == Some(false)));
}

// `SubscribeStatus` on a raw connection: a status at once, then one pushed when another
// connection takes a hold, and again when it releases it.
#[test]
fn t4_subscribe_status_pushes_changes() {
    let t = T4::new("ss", Times::default());
    let _d = t.daemon();
    let mut sub = Raw::greeted(&t.inst);
    sub.send(&Request::SubscribeStatus);
    match sub.next(Duration::from_secs(2)) {
        Message::Status(s) => {
            assert_eq!(s.holds, []);
            assert_eq!(s.sleep_disabled, Some(false));
        }
        other => panic!("expected a status, got {other:?}"),
    }
    sub.quiet(ms(300));
    let mut w = t.hold(hold_opts(|o| o.name = Some("pushed".to_owned())));
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    let mut until = |done: &dyn Fn(&proto::Status) -> bool| {
        let mut seen = Vec::new();
        loop {
            match sub.read(Duration::from_secs(2)) {
                Got::Msg(Message::Status(s)) if done(&s) => return,
                Got::Msg(Message::Status(s)) => seen.push(s),
                other => panic!("expected a pushed status, got {other:?} after {seen:?}"),
            }
        }
    };
    until(&|s| s.holds.len() == 1 && s.holds[0].name == "pushed" && s.sleep_disabled == Some(true));
    w.release();
    until(&|s| s.holds.is_empty() && s.sleep_disabled == Some(false));
    // A subscriber is past its first request: it is never timed out.
    std::thread::sleep(ms(2_200));
    assert_eq!(sub.status().holds, []);
}

// A reconnect resends the same parameters, with the deadline reduced by the time elapsed on
// `CLOCK_MONOTONIC_RAW`. A 4 s hold whose daemon is killed after 1 s still ends 4 s after it
// began, not 4 s after the reconnect.
#[test]
fn t4_a_reconnected_hold_keeps_its_deadline() {
    let t = T4::new(
        "dl",
        Times {
            grace: 6_000,
            ..Times::default()
        },
    );
    let mut d = t.daemon();
    let conn = t.conn();
    let from = now();
    let w = Watch::on(
        &conn,
        hold_opts(|o| o.deadline = Some(Duration::from_secs(4))),
    );
    w.expect(&HoldEvent::Active, Duration::from_secs(2));
    std::thread::sleep((from + Duration::from_secs(1)).saturating_sub(now()));
    d.kill();
    w.expect(&HoldEvent::Reconnecting, Duration::from_secs(2));
    let _d2 = t.daemon();
    let ended = loop {
        match w.next(Duration::from_secs(6)) {
            Some((_, HoldEvent::Active)) => {}
            Some((at, HoldEvent::Ended(EndReason::Deadline))) => break at,
            other => panic!("expected Active or Ended(Deadline), got {other:?}"),
        }
    };
    let took = ended.saturating_sub(from);
    assert!(
        took >= Duration::from_secs(4) && took < ms(5_000),
        "ended {took:?} after the hold began"
    );
}

// `Ended{shutdown}` means "reconnect with the same parameters".
#[test]
fn t4_end_shutdown_makes_the_client_reconnect() {
    let t = T4::new("sd", Times::default());
    let mut d = t.daemon();
    let w = t.hold(HoldOptions::default());
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    proc::signal(d.pid(), libc::SIGTERM).unwrap();
    w.expect(&HoldEvent::Reconnecting, Duration::from_secs(3));
    let status = d.exit_within(Duration::from_secs(3)).expect("exited");
    assert_eq!(status.code(), Some(0));
    assert_eq!(t.setting(), Some(false));
    let _d2 = t.daemon();
    w.expect(&HoldEvent::Active, Duration::from_secs(5));
    assert_eq!(t.setting(), Some(true));
}

// Rule 4: a connection `step` has closed whose output has not drained does not count toward the
// connection limit, so readers that never read must not use up the daemon's files. The daemon
// runs with 80 files beside 40 named holds; 100 connections each leave status replies beyond the
// socket buffer unread and are then refused for a bad frame. Each is still accepted, and an
// `Acquire` sent afterwards is granted rather than refused for a failed read (8 unavailable).
#[test]
fn t4_robustness_unread_replies_of_closed_connections_cannot_use_up_the_files() {
    let _turn = MANY_SOCKETS.lock().unwrap_or_else(PoisonError::into_inner);
    let t = T4::new(
        "fl",
        Times {
            max: 48,
            nofile: 80,
            ..Times::default()
        },
    );
    let _d = t.daemon();
    let mut holder = Raw::greeted(&t.inst);
    let mut batch = Vec::new();
    for i in 1..=40 {
        batch.extend(frame(&Request::Acquire {
            hold: i,
            spec: named(&"é".repeat(32)),
        }));
    }
    holder.send_bytes(&batch);
    assert!(
        wait_until(Duration::from_secs(3), || t.status().holds.len() == 40),
        "log:\n{}",
        t.log()
    );
    let mut late = Raw::greeted(&t.inst);
    late.status();
    let three = [
        frame(&Request::Status),
        frame(&Request::Status),
        frame(&Request::Status),
    ]
    .concat();
    let mut flood = Vec::new();
    for _ in 0..100 {
        let mut r = Raw::connect(&t.inst);
        if !matches!(r.read(Duration::from_secs(1)), Got::Msg(Message::Hello(_))) {
            break;
        }
        r.send_bytes(&three);
        // One byte of the replies, so the requests were applied before the bad frame comes.
        let mut one = [0u8; 1];
        r.s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        if r.s.read_exact(&mut one).is_err() {
            break;
        }
        r.send_bytes(&[0xff; 4]);
        flood.push(r);
    }
    std::thread::sleep(ms(100));
    late.send(&Request::Acquire {
        hold: 1,
        spec: HoldSpec::default(),
    });
    let ok = late.read(Duration::from_secs(3));
    assert!(
        matches!(ok, Got::Msg(Message::Ok { hold: 1 })),
        "{ok:?} after {} unread replies; log:\n{}",
        flood.len(),
        t.log()
    );
    late.expect(&active(1), Duration::from_secs(3));
    assert_eq!(flood.len(), 100, "every connection was accepted");
    assert_eq!(t.count("error:"), 0, "log:\n{}", t.log());
    assert_eq!(
        t.count("connection refused: bad request: "),
        100,
        "log:\n{}",
        t.log()
    );
    assert_eq!(t.status().holds.len(), 41);
}

// Rule 5: an accept error such as EMFILE stops accepting for 1 s instead of spinning. macOS
// discards the waiting connection whose accept fails (its client sees EOF), so a spinning accept
// would throw away every connection waiting behind the limit. The daemon runs with 60 files and
// 70 connections arrive: about one a second is lost while it is out of files, and the rest are
// greeted once the first ones time out (2 s) and free theirs.
#[test]
fn t4_robustness_out_of_files_pauses_accepting() {
    let _turn = MANY_SOCKETS.lock().unwrap_or_else(PoisonError::into_inner);
    let t = T4::new(
        "ap",
        Times {
            nofile: 60,
            ..Times::default()
        },
    );
    let _d = t.daemon();
    let mut conns: Vec<Raw> = (0..70).map(|_| Raw::connect(&t.inst)).collect();
    let mut lost = Vec::new();
    for (i, r) in conns.iter_mut().enumerate() {
        match r.read(Duration::from_secs(6)) {
            Got::Msg(Message::Hello(g)) => assert_eq!(g.instance, "dev", "{i}"),
            Got::Eof => lost.push(i),
            other => panic!("{i}: {other:?}"),
        }
    }
    assert!(
        (1..=4).contains(&lost.len()),
        "lost {lost:?}; log:\n{}",
        t.log()
    );
    assert!(client::status(&t.inst).is_ok());
}

// A daemon that cannot start exits 1 and says why in the log as well as on stderr, since launchd
// sends stderr to /dev/null and restarts the daemon every 10 s; the log ends with `exiting
// reason=fatal`.
#[test]
fn t4_a_failed_start_is_logged() {
    let t = T4::new("ft", Times::default());
    // A directory where the socket goes: the DEV daemon can neither unlink nor bind it.
    fs::create_dir_all(t.inst.socket.join("in-the-way")).unwrap();
    let mut d = Proc {
        child: spawn_child("daemon", &t.dir, t.times, Stdio::null(), 0),
    };
    let status = d.exit_within(Duration::from_secs(10)).expect("exited");
    assert_eq!(status.code(), Some(1));
    let log = t.log();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "{log}");
    assert!(lines[0].starts_with("fatal: cannot listen on "), "{log}");
    assert_eq!(lines[1], "exiting reason=fatal");
    let stderr = fs::read_to_string(t.dir.join("daemon.stderr")).unwrap();
    assert!(
        stderr.contains("caffeinate2-helper: cannot listen on "),
        "{stderr}"
    );
}

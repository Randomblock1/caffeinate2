//! The probe utility of the integration tests: it reports `getppid`, its signal dispositions (INT,
//! QUIT, PIPE, HUP, CHLD) and its fds, and can trap and log signals, exit with a code, kill or stop
//! itself, reap until ECHILD and sleep.
//!
//! It is its own test target (`[[test]] name = "probe"`, `harness = false`) and `#![no_main]`,
//! because a libtest binary, or any std `main`, sets SIGPIPE to `SIG_IGN` before user code runs and
//! prints to stdout; the inheritance tests (`t_sig_08_*`) need the dispositions exactly as
//! inherited and the empty-stdout rule needs silence. Its contract:
//! - It acts only when `argv[1]` is the word `probe`; with anything else (no arguments, or the
//!   `--ignored --test-threads=1` that `cargo test -- …` passes to every test target) it prints
//!   nothing and exits 0, so `cargo test` runs it as a passing no-op.
//! - Arguments come from `std::env::args_os`, which works under `no_main` on macOS.
//! - `tests/differential.rs`, `tests/cli.rs` and `tests/cli_lid_closed.rs` find it with
//!   `caffeinate2_test_support::locate`.
//!
//! `probe STEP...` runs its steps in order, then exits 0. It never writes stdout; reports go to
//! the log file:
//! - `log=PATH`: append every later report and trapped signal to PATH.
//! - `report`: one line `pid=N ppid=N pgrp=N INT=dfl QUIT=ign PIPE=dfl HUP=dfl CHLD=dfl
//!   fds=0,1,2` (dispositions `dfl`, `ign` or `handler`; open fds below 256, the log's own left
//!   out).
//! - `argv`: one line `argv=` and, in hex and comma-separated, the arguments after `--`.
//! - `--`: the end of the steps; the rest are data for `argv` (any bytes).
//! - `trap=SIG:MS:CODE`: on SIG, log `got SIG`, sleep MS milliseconds, `_exit(CODE)`.
//! - `note=SIG`: on each SIG, log `got SIG` and carry on.
//! - `sleep=MS`; `kill=SIG` (send SIG to itself: `kill=TSTP` stops it, `kill=SEGV` dies by it);
//!   `reap` (`wait` until ECHILD); `exit=CODE`; `unblock=SIG` (remove SIG from the inherited
//!   signal mask, so a later `kill=SIG` is delivered).
//!
//! SIG is a name without `SIG`: HUP INT QUIT KILL SEGV PIPE TERM USR1 USR2 CHLD TSTP STOP CONT.

#![no_main]
#![allow(unsafe_code, reason = "`#[unsafe(no_mangle)] extern \"C\" fn main`")]

use std::ffi::{OsStr, c_char, c_int};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

const SIGNALS: [(&str, c_int); 13] = [
    ("HUP", libc::SIGHUP),
    ("INT", libc::SIGINT),
    ("QUIT", libc::SIGQUIT),
    ("KILL", libc::SIGKILL),
    ("SEGV", libc::SIGSEGV),
    ("PIPE", libc::SIGPIPE),
    ("TERM", libc::SIGTERM),
    ("USR1", libc::SIGUSR1),
    ("USR2", libc::SIGUSR2),
    ("CHLD", libc::SIGCHLD),
    ("TSTP", libc::SIGTSTP),
    ("STOP", libc::SIGSTOP),
    ("CONT", libc::SIGCONT),
];

/// The log's fd for the signal handler, -1 when there is no log.
static LOG_FD: AtomicI32 = AtomicI32::new(-1);
/// Per signal number (below 32): the trap's sleep in milliseconds and exit code.
static TRAP_MS: [AtomicI32; 32] = [const { AtomicI32::new(0) }; 32];
static TRAP_CODE: [AtomicI32; 32] = [const { AtomicI32::new(0) }; 32];
/// The `TRAP_CODE` of a `note=` trap, which returns instead of exiting.
const NOTE: i32 = -1;

// The `no_mangle` obligation: no other definition of `main` may exist in the linked program, and
// the signature must match what the C runtime calls. `#![no_main]` stops rustc from emitting its
// own (and `harness = false` keeps libtest's out); the signature is C's `int main(int, char **)`,
// and the pointers are not read.
#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: c_int, _argv: *const *const c_char) -> c_int {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).map(|arg| arg.as_bytes()) != Some(b"probe") {
        return 0;
    }
    let mut log: Option<File> = None;
    let steps = &args[2..];
    let end = steps
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(steps.len());
    let data = steps.get(end + 1..).unwrap_or_default();
    for step in &steps[..end] {
        let Some(step) = step.to_str() else {
            return bad(step);
        };
        let (word, value) = step.split_once('=').unwrap_or((step, ""));
        match word {
            "log" => match OpenOptions::new().create(true).append(true).open(value) {
                Ok(file) => {
                    LOG_FD.store(file.as_raw_fd(), Ordering::SeqCst);
                    log = Some(file);
                }
                Err(_) => return bad(OsStr::new(step)),
            },
            "report" => write_log(log.as_ref(), &report()),
            "argv" => {
                let hex: Vec<String> = data.iter().map(|arg| hex(arg.as_bytes())).collect();
                write_log(log.as_ref(), &format!("argv={}\n", hex.join(",")));
            }
            "trap" => {
                let parts: Vec<&str> = value.split(':').collect();
                let (Some(signal), Some(ms), Some(code)) = (
                    parts.first().and_then(|name| signal(name)),
                    parts.get(1).and_then(|ms| ms.parse().ok()),
                    parts.get(2).and_then(|code| code.parse().ok()),
                ) else {
                    return bad(OsStr::new(step));
                };
                trap(signal, ms, code);
            }
            "note" => match signal(value) {
                Some(signal) => trap(signal, 0, NOTE),
                None => return bad(OsStr::new(step)),
            },
            "sleep" => match value.parse() {
                Ok(ms) => std::thread::sleep(Duration::from_millis(ms)),
                Err(_) => return bad(OsStr::new(step)),
            },
            "kill" => match signal(value) {
                Some(signal) => raise(signal),
                None => return bad(OsStr::new(step)),
            },
            "reap" => reap(),
            "unblock" => match signal(value) {
                Some(signal) => unblock(signal),
                None => return bad(OsStr::new(step)),
            },
            "exit" => return value.parse().unwrap_or(2),
            _ => return bad(OsStr::new(step)),
        }
    }
    0
}

fn bad(step: &OsStr) -> c_int {
    let mut line = b"probe: bad step ".to_vec();
    line.extend_from_slice(step.as_bytes());
    line.push(b'\n');
    let _ = std::io::stderr().write_all(&line);
    2
}

fn signal(name: &str) -> Option<c_int> {
    SIGNALS.iter().find(|(n, _)| *n == name).map(|&(_, s)| s)
}

fn signal_name(number: c_int) -> &'static str {
    SIGNALS
        .iter()
        .find(|&&(_, s)| s == number)
        .map_or("?", |&(n, _)| n)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn write_log(log: Option<&File>, line: &str) {
    if let Some(mut file) = log {
        let _ = file.write_all(line.as_bytes());
    }
}

fn report() -> String {
    let dispositions: Vec<String> = ["INT", "QUIT", "PIPE", "HUP", "CHLD"]
        .iter()
        .map(|name| format!("{name}={}", disposition(signal(name).unwrap_or(0))))
        .collect();
    let log = LOG_FD.load(Ordering::SeqCst);
    let fds: Vec<String> = (0..256)
        .filter(|&fd| fd != log && is_open(fd))
        .map(|fd| fd.to_string())
        .collect();
    // SAFETY:
    // Operation: `getpgrp()` (getpgrp(2)).
    // Contract: none; it cannot fail and touches no memory.
    let pgrp = unsafe { libc::getpgrp() };
    format!(
        "pid={} ppid={} pgrp={pgrp} {} fds={}\n",
        std::process::id(),
        std::os::unix::process::parent_id(),
        dispositions.join(" "),
        fds.join(",")
    )
}

fn disposition(signal: c_int) -> &'static str {
    let mut old = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY:
    // Operation: `sigaction(sig, NULL, oact)` (sigaction(2)), a query that changes nothing.
    // Contract: `oact` must be writable for one `struct sigaction`; a null `act` is never read.
    // Evidence: `old` is a local `MaybeUninit<sigaction>`, exclusively borrowed for the call.
    let rc = unsafe { libc::sigaction(signal, std::ptr::null(), old.as_mut_ptr()) };
    if rc != 0 {
        return "?";
    }
    // SAFETY:
    // Operation: `MaybeUninit::assume_init`.
    // Contract: the value must be fully initialized and valid. Evidence: `zeroed()` initialized
    // every byte and `sigaction` returned 0, having written the whole struct; every field is an
    // integer or a `usize` handler address, valid for any initialized bits (Reference).
    let old = unsafe { old.assume_init() };
    match old.sa_sigaction {
        libc::SIG_DFL => "dfl",
        libc::SIG_IGN => "ign",
        _ => "handler",
    }
}

fn is_open(fd: c_int) -> bool {
    // SAFETY:
    // Operation: `fcntl(fd, F_GETFD)` (fcntl(2)).
    // Contract: `F_GETFD` takes no third argument and only reads the fd's flags; a closed fd is
    // EBADF. It changes no state, so no owner of the fd is affected.
    unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
}

fn raise(signal: c_int) {
    // SAFETY:
    // Operation: `kill(getpid(), sig)` (kill(2)).
    // Contract: none on memory; delivery runs the signal's disposition, which is the default, an
    // ignore, or `on_signal` (async-signal-safe, see there).
    unsafe { libc::kill(std::process::id().cast_signed(), signal) };
}

fn unblock(signal: c_int) {
    let mut set: libc::sigset_t = 0;
    // SAFETY:
    // Operation: `sigemptyset`, then `sigaddset` (sigsetops(3)). Contract: `set` writable for
    // one `sigset_t`. Evidence: `set` is a local, exclusively borrowed for each call.
    unsafe { libc::sigemptyset(&raw mut set) };
    // SAFETY: as above; a bad signal number is only EINVAL.
    unsafe { libc::sigaddset(&raw mut set, signal) };
    // SAFETY:
    // Operation: `sigprocmask(SIG_UNBLOCK, set, NULL)` (sigprocmask(2)). Contract: `set`
    // readable for one `sigset_t`; a null `oset` is not written. Evidence: `set` is the local
    // initialized above.
    unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut()) };
}

fn reap() {
    loop {
        // SAFETY:
        // Operation: `wait(NULL)` (wait(2)).
        // Contract: a null status pointer is allowed and nothing is written.
        let pid = unsafe { libc::wait(std::ptr::null_mut()) };
        if pid == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
            return;
        }
    }
}

fn trap(signal: c_int, ms: i32, code: i32) {
    let Some(slot) = usize::try_from(signal).ok().filter(|&s| s < 32) else {
        return;
    };
    TRAP_MS[slot].store(ms, Ordering::SeqCst);
    TRAP_CODE[slot].store(code, Ordering::SeqCst);
    // SAFETY:
    // Operation: `signal(sig, handler)` (signal(3)).
    // Contract: the handler must be an `extern "C" fn(c_int)` that only calls async-signal-safe
    // functions. Evidence: `on_signal` has that type and calls only `write`, `nanosleep` and
    // `_exit` (all async-signal-safe, POSIX XSH 2.4.3) and atomic loads. A `note=` handler
    // returns; `signal(3)` installs it with `SA_RESTART`, and std's sleep resumes after EINTR.
    unsafe {
        libc::signal(
            signal,
            on_signal as extern "C" fn(c_int) as libc::sighandler_t,
        )
    };
}

extern "C" fn on_signal(signal: c_int) {
    let slot = usize::try_from(signal).unwrap_or(0) % 32;
    let line = format_signal(signal);
    let fd = LOG_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY:
        // Operation: `write(fd, buf, n)` (write(2)), async-signal-safe.
        // Contract: `buf` readable for `n` bytes. Evidence: `line` is a local array (TYPE FACT)
        // and `n` is at most its length. The fd is the log, open for the probe's whole run.
        unsafe { libc::write(fd, line.0.as_ptr().cast(), line.1) };
    }
    let code = TRAP_CODE[slot].load(Ordering::SeqCst);
    if code == NOTE {
        return;
    }
    let ms = i64::from(TRAP_MS[slot].load(Ordering::SeqCst));
    let pause = libc::timespec {
        tv_sec: ms / 1000,
        tv_nsec: (ms % 1000) * 1_000_000,
    };
    // SAFETY:
    // Operation: `nanosleep(req, NULL)`, async-signal-safe. Contract: `req` readable for one
    // `timespec`; a null `rem` is allowed. Evidence: `pause` is a local, initialized `timespec`.
    unsafe { libc::nanosleep(&raw const pause, std::ptr::null_mut()) };
    // SAFETY:
    // Operation: `_exit(code)`, async-signal-safe; it ends the process and has no precondition.
    unsafe { libc::_exit(code) };
}

/// `got NAME\n` without allocating (the handler may not call `malloc`).
fn format_signal(signal: c_int) -> ([u8; 16], usize) {
    let mut buf = [0u8; 16];
    let mut n = 0;
    for &b in b"got "
        .iter()
        .chain(signal_name(signal).as_bytes())
        .chain(b"\n")
    {
        buf[n] = b;
        n += 1;
    }
    (buf, n)
}

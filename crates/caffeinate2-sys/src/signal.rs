//! Signal dispositions, sets and masks: `SignalSet`, `ignore_signal` and `set_default` (which
//! keep the one record of what this process moved from `SIG_DFL` to `SIG_IGN`, for
//! `switched_to_ignore`), `disposition`, and dying or stopping the way a child did (`reraise`,
//! `stop_like`).

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::c_int;
use std::io;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};

/// A set of signals 1 to 31 (all macOS has), as bits: bit `n` for signal `n`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignalSet(u32);

impl SignalSet {
    /// No signal.
    pub const EMPTY: SignalSet = SignalSet(0);

    /// The set of `signals`; a number outside 1 to 31 is left out.
    #[must_use]
    pub fn of(signals: &[c_int]) -> SignalSet {
        signals.iter().fold(SignalSet::EMPTY, |set, &s| set.with(s))
    }

    /// This set plus `signal` (unchanged for a number outside 1 to 31).
    #[must_use]
    pub const fn with(self, signal: c_int) -> SignalSet {
        match bit(signal) {
            Some(b) => SignalSet(self.0 | b),
            None => self,
        }
    }

    /// Whether `signal` is in the set.
    #[must_use]
    pub const fn contains(self, signal: c_int) -> bool {
        match bit(signal) {
            Some(b) => self.0 & b != 0,
            None => false,
        }
    }

    /// The signals, lowest first.
    pub fn iter(self) -> impl Iterator<Item = c_int> {
        (1..32).filter(move |&s| self.contains(s))
    }

    /// The set as a `sigset_t`, for spawn attributes and masks.
    #[must_use]
    pub fn to_sigset(self) -> libc::sigset_t {
        let mut set: libc::sigset_t = 0;
        // SAFETY:
        // Operation: `sigemptyset(set)` (sigsetops(3)).
        // Contract: `set` must be writable for one `sigset_t`. Evidence: LOCAL FACT: `set` is a
        // local, exclusively borrowed for the call.
        unsafe { libc::sigemptyset(&raw mut set) };
        for signal in self.iter() {
            // SAFETY:
            // Operation: `sigaddset(set, signo)`. Contract: as above; `signo` is 1 to 31.
            // Evidence: LOCAL FACT: `set` is a live local, exclusively borrowed for the call.
            unsafe { libc::sigaddset(&raw mut set, signal) };
        }
        set
    }
}

const fn bit(signal: c_int) -> Option<u32> {
    if signal >= 1 && signal < 32 {
        Some(1 << signal)
    } else {
        None
    }
}

/// The signals this process moved from `SIG_DFL` to `SIG_IGN` and has not set back:
/// [`ignore_signal`] adds, [`set_default`] removes. The one record, for every spawner.
static SWITCHED: AtomicU32 = AtomicU32::new(0);

/// Sets `signal`'s disposition to `SIG_IGN`, process-wide, so that a kqueue reports it instead
/// of its default action. Ignoring SIGPIPE makes a write to a closed socket an `EPIPE` error.
/// A signal that was at `SIG_DFL` is remembered for [`switched_to_ignore`].
///
/// # Errors
/// signal(3)'s errno (`EINVAL` for SIGKILL, SIGSTOP or a bad number).
pub fn ignore_signal(signal: c_int) -> io::Result<()> {
    // SAFETY:
    // Operation: `signal(sig, SIG_IGN)` (signal(3)).
    // Contract: the handler must be `SIG_DFL`, `SIG_IGN` or a function safe to run as a signal
    // handler; changing a disposition is process-wide, which is the caller's intent.
    // Evidence: LOCAL FACT: the handler is `SIG_IGN`, so no code runs on delivery.
    let previous = unsafe { libc::signal(signal, libc::SIG_IGN) };
    if previous == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    if previous == libc::SIG_DFL
        && let Some(b) = bit(signal)
    {
        SWITCHED.fetch_or(b, Ordering::Relaxed);
    }
    Ok(())
}

/// The signals this process moved from `SIG_DFL` to `SIG_IGN` with [`ignore_signal`], lowest
/// first (the tray's TERM, INT and HUP, caff's forwarded signals and PIPE). An ignored signal
/// stays ignored across exec, so a child spawned with these at `SIG_DFL`
/// (`POSIX_SPAWN_SETSIGDEF`) starts as if this process had not touched them; one this process
/// inherited ignored stays ignored.
#[must_use]
pub fn switched_to_ignore() -> SignalSet {
    SignalSet(SWITCHED.load(Ordering::Relaxed))
}

/// A signal's disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// `SIG_DFL`.
    Default,
    /// `SIG_IGN`.
    Ignore,
    /// A handler (never inherited across exec).
    Handler,
}

fn query(signal: c_int) -> io::Result<libc::sigaction> {
    let mut old = MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY:
    // Operation: `sigaction(sig, NULL, oact)` (sigaction(2)), a query that changes nothing.
    // Contract: `oact` must be writable for one `struct sigaction`; a null `act` is not read.
    // Evidence: LOCAL FACT: `old` is a local `MaybeUninit<sigaction>`, exclusively borrowed
    // through the pointer for the call.
    let rc = unsafe { libc::sigaction(signal, ptr::null(), old.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY:
    // Operation: `MaybeUninit::assume_init`.
    // Contract (std): the value must be initialized and valid for `sigaction`.
    // Evidence: `zeroed()` initialized every byte, and `sigaction` returned 0 having written
    // the struct; TYPE FACT: its fields are integers and a `usize` handler address, valid for
    // any initialized bits.
    Ok(unsafe { old.assume_init() })
}

/// `signal`'s current disposition.
///
/// # Errors
/// sigaction(2)'s errno (`EINVAL` for a bad number).
pub fn disposition(signal: c_int) -> io::Result<Disposition> {
    Ok(match query(signal)?.sa_sigaction {
        libc::SIG_DFL => Disposition::Default,
        libc::SIG_IGN => Disposition::Ignore,
        _ => Disposition::Handler,
    })
}

/// Sets `signal` to `SIG_DFL`, process-wide; it is no longer in [`switched_to_ignore`].
///
/// # Errors
/// signal(3)'s errno.
pub fn set_default(signal: c_int) -> io::Result<()> {
    // SAFETY:
    // Operation: `signal(sig, SIG_DFL)` (signal(3)).
    // Contract: the handler must be `SIG_DFL`, `SIG_IGN` or a function safe as a signal
    // handler; the change is process-wide, which is the intent. Evidence: LOCAL FACT: the
    // handler is `SIG_DFL`, so no code of ours runs on delivery.
    let previous = unsafe { libc::signal(signal, libc::SIG_DFL) };
    if previous == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    if let Some(b) = bit(signal) {
        SWITCHED.fetch_and(!b, Ordering::Relaxed);
    }
    Ok(())
}

fn one(signal: c_int) -> libc::sigset_t {
    SignalSet::EMPTY.with(signal).to_sigset()
}

/// Changes this thread's mask with `how` and `set`, returning the old mask.
fn mask(how: c_int, set: &libc::sigset_t) -> libc::sigset_t {
    let mut old: libc::sigset_t = 0;
    // SAFETY:
    // Operation: `pthread_sigmask(how, set, oset)` (pthread_sigmask(3)).
    // Contract: `set` readable and `oset` writable for one `sigset_t` each.
    // Evidence: LOCAL FACT: `set` is a live shared borrow and `old` a local, exclusively
    // borrowed; both are `sigset_t` (TYPE FACT).
    unsafe { libc::pthread_sigmask(how, set, &raw mut old) };
    old
}

fn kill_this_thread(signal: c_int) {
    // SAFETY:
    // Operation: `pthread_self()` (pthread_self(3)). Contract: none; it cannot fail.
    let me = unsafe { libc::pthread_self() };
    // SAFETY:
    // Operation: `pthread_kill(thread, sig)` (pthread_kill(2)).
    // Contract: `thread` must be a live thread; delivery runs the signal's disposition.
    // Evidence: `me` is the calling thread, alive for the call. The callers set the
    // disposition to `SIG_DFL` (or use SIGSTOP), so no handler of ours runs.
    unsafe { libc::pthread_kill(me, signal) };
}

/// Dies by `signal`: its disposition to `SIG_DFL`, unblocked in this thread, then sent to this
/// thread, whose delivery happens before `pthread_kill` returns; `_exit(128 + signal)` if that did
/// not kill. Thread-directed, so the helper client's thread cannot take the signal while this one
/// exits first.
pub fn reraise(signal: c_int) -> ! {
    let _ = set_default(signal);
    mask(libc::SIG_UNBLOCK, &one(signal));
    kill_this_thread(signal);
    // SAFETY:
    // Operation: `_exit(status)` (_exit(2)); it ends the process and has no precondition.
    unsafe { libc::_exit(128 + signal) }
}

/// Stops this process the way the child stopped: with `signal` at `SIG_DFL` and unblocked, or
/// SIGSTOP when `signal` is ignored here; returns once the process is continued, with the
/// disposition and mask restored.
pub fn stop_like(signal: c_int) {
    let ignored = disposition(signal).map_or(true, |d| d == Disposition::Ignore);
    if signal == libc::SIGSTOP || ignored {
        kill_this_thread(libc::SIGSTOP);
        return;
    }
    let Ok(old) = query(signal) else {
        kill_this_thread(libc::SIGSTOP);
        return;
    };
    let _ = set_default(signal);
    let old_mask = mask(libc::SIG_UNBLOCK, &one(signal));
    kill_this_thread(signal);
    mask(libc::SIG_SETMASK, &old_mask);
    // SAFETY:
    // Operation: `sigaction(sig, act, NULL)`, restoring the disposition read before.
    // Contract: `act` readable for one `struct sigaction` whose handler is `SIG_DFL`,
    // `SIG_IGN` or a valid handler. Evidence: LOCAL FACT: `old` is what `query` returned for
    // this signal, so its handler is the one installed before (TYPE FACT: a plain value).
    unsafe { libc::sigaction(signal, &raw const old, ptr::null_mut()) };
}

#[cfg(test)]
mod tests {
    use super::{
        Disposition, SignalSet, disposition, ignore_signal, set_default, switched_to_ignore,
    };

    #[test]
    fn signal_set_bits() {
        let set = SignalSet::of(&[libc::SIGPIPE, libc::SIGINT, 0, 32, -1]);
        assert_eq!(
            set.iter().collect::<Vec<_>>(),
            [libc::SIGINT, libc::SIGPIPE]
        );
        assert!(set.contains(libc::SIGINT) && !set.contains(libc::SIGHUP));
        assert!(!SignalSet::EMPTY.with(99).contains(99));
    }

    // SIGXFSZ is used by no other test, so the process-wide record is this test's alone.
    #[test]
    fn the_switched_record_follows_ignore_and_default() {
        let s = libc::SIGXFSZ;
        assert_eq!(disposition(s).unwrap(), Disposition::Default);
        ignore_signal(s).unwrap();
        assert!(switched_to_ignore().contains(s));
        set_default(s).unwrap();
        assert!(
            !switched_to_ignore().contains(s),
            "set back: no longer switched"
        );
        assert_eq!(disposition(s).unwrap(), Disposition::Default);
    }

    #[test]
    fn dispositions_read_back() {
        assert_eq!(disposition(libc::SIGWINCH).unwrap(), Disposition::Default);
    }
}

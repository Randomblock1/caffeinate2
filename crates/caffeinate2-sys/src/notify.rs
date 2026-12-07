//! notify(3) tokens on one fd for power-source and thermal-pressure changes, another fd for any
//! power assertion change, and `notify_get_state` for the thermal level through one token
//! registered for the life of the process.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::io;
use std::os::fd::{BorrowedFd, RawFd};
use std::sync::OnceLock;

/// `kIOPSNotifyAnyPowerSource` (`IOPowerSources.h`).
const POWER_SOURCES: &CStr = c"com.apple.system.powersources";
/// `kOSThermalNotificationPressureLevelName` (`libkern/OSThermalNotification.h`).
const THERMAL_PRESSURE: &CStr = c"com.apple.system.thermalpressurelevel";

/// `kIOPMAssertionsAnyChangedNotifyString` (`IOPMLibPrivate.h`): posted when any assertion is
/// created, changed or released, but only while some process has asked powerd for it with
/// `IOPMAssertionNotify`. Checked live on macOS 27: with no process asking, nothing is posted;
/// while one asks, every listener hears it within about 30 ms of a create and of a release.
const ASSERTIONS_ANY_CHANGE: &CStr = c"com.apple.system.powermanagement.assertions.anychange";
/// `kIOPMNotifyRegister` (`IOPMLibPrivate.h`).
const IOPM_NOTIFY_REGISTER: c_int = 1;

/// `NOTIFY_REUSE` and `NOTIFY_STATUS_OK` (`notify.h`).
const NOTIFY_REUSE: c_int = 1;
const NOTIFY_STATUS_OK: u32 = 0;

#[link(name = "System")]
unsafe extern "C" {
    // `notify.h`; each returns a `NOTIFY_STATUS_*` code.
    fn notify_register_file_descriptor(
        name: *const c_char,
        notify_fd: *mut c_int,
        flags: c_int,
        out_token: *mut c_int,
    ) -> u32;
    fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state64: *mut u64) -> u32;
    fn notify_cancel(token: c_int) -> u32;
}

/// What a notification was about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// A power source changed.
    Power,
    /// The thermal pressure level changed.
    Thermal,
}

/// The two registrations (power sources and thermal level) sharing one fd. The fd belongs to
/// notify(3), which closes it when the last token on it is cancelled (`notify.h`, `notify_cancel`),
/// so it is cancelled, never closed, on drop.
#[derive(Debug)]
pub struct Notifications {
    // Safety invariant: `fd` is the open descriptor notify(3) created for `power`, and both
    // tokens are registered on it until `drop`, which alone cancels them.
    fd: RawFd,
    power: c_int,
    thermal: c_int,
    /// The first bytes of a token a read split (notify writes 4-byte big-endian tokens; a pipe
    /// read can return part of one), and how many there are.
    partial: Cell<([u8; 4], usize)>,
}

/// `notify_register_file_descriptor(name, fd, flags, &token)`.
fn register(name: &CStr, fd: &mut c_int, flags: c_int) -> io::Result<c_int> {
    let mut token: c_int = -1;
    // SAFETY:
    // Operation: `notify_register_file_descriptor(name, notify_fd, flags, out_token)`.
    // Contract (`notify.h`): `name` must be a NUL-terminated string; `notify_fd` must point to a
    // readable and writable `int` (read when NOTIFY_REUSE is set, written otherwise); `out_token`
    // must point to a writable `int`.
    // Evidence: TYPE FACT: `name` is a `&CStr`, NUL-terminated and alive for the call. LOCAL
    // FACT: `fd` is a `&mut c_int` and `&raw mut token` points to the live local `token`, both
    // valid for reads and writes and not referred to elsewhere during the call.
    let status =
        unsafe { notify_register_file_descriptor(name.as_ptr(), fd, flags, &raw mut token) };
    if status == NOTIFY_STATUS_OK {
        Ok(token)
    } else {
        Err(io::Error::other(format!("notify status {status}")))
    }
}

fn cancel(token: c_int) {
    // SAFETY:
    // Operation: `notify_cancel(token)` (`notify.h`).
    // Contract: none on memory; an unknown token returns an error status.
    let _ = unsafe { notify_cancel(token) };
}

impl Notifications {
    /// Registers both names on one new, non-blocking fd.
    ///
    /// # Errors
    /// A registration's status, or fcntl(2)'s errno.
    pub fn register() -> io::Result<Notifications> {
        let mut fd: c_int = -1;
        let power = register(POWER_SOURCES, &mut fd, 0)?;
        let thermal = match register(THERMAL_PRESSURE, &mut fd, NOTIFY_REUSE) {
            Ok(t) => t,
            Err(e) => {
                cancel(power);
                return Err(e);
            }
        };
        let this = Notifications {
            fd,
            power,
            thermal,
            partial: Cell::new(([0; 4], 0)),
        };
        // On an error `this` drops, which cancels both tokens and so closes the fd.
        cloexec_nonblocking(this.fd)?;
        Ok(this)
    }

    /// The fd to watch for reads.
    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        // SAFETY:
        // Operation: `BorrowedFd::borrow_raw(fd)`.
        // Contract (std): `fd` must stay open for the returned lifetime.
        // Evidence: INVARIANT of `Notifications`: `fd` is open until `drop`, and the returned
        // borrow is tied to `&self`, so it ends before `drop` can run.
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }

    /// Reads every pending notification without blocking (a read interrupted by a signal is
    /// retried; a token split across reads is joined). A value matching neither token (none
    /// should) is reported as both.
    #[must_use]
    pub fn drain(&self) -> Vec<Notice> {
        let mut seen = Seen::default();
        drain_tokens(self.fd, &self.partial, |token| {
            seen.add(token, self.power, self.thermal);
        });
        seen.notices()
    }
}

/// Makes a descriptor notify(3) created close-on-exec (notify leaves it inheritable: a spawned
/// child would keep it open) and non-blocking.
fn cloexec_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY:
    // Operation: `fcntl(fd, F_SETFD, FD_CLOEXEC)` (fcntl(2)).
    // Contract: none on memory for `F_SETFD`; a closed fd gives `EBADF`.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY:
    // Operation: `fcntl(fd, F_GETFL)` (fcntl(2)).
    // Contract: none on memory for `F_GETFL`; a closed fd gives `EBADF`.
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY:
    // Operation: `fcntl(fd, F_SETFL, flags | O_NONBLOCK)` (fcntl(2)).
    // Contract: none on memory for `F_SETFL`; a closed fd gives `EBADF`.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reads every pending token of the non-blocking notify fd `fd` (a read interrupted by a signal is
/// retried; a token split across reads is joined through `partial`) and calls `each` with each.
fn drain_tokens(fd: RawFd, partial: &Cell<([u8; 4], usize)>, mut each: impl FnMut(c_int)) {
    let mut buf = [0u8; 256];
    loop {
        // SAFETY:
        // Operation: `read(fd, buf, nbyte)` (read(2)).
        // Contract: `buf` must be valid for writes of `nbyte` bytes; a closed fd gives `EBADF`.
        // Evidence: LOCAL FACT: `buf` is a live local array of exactly `buf.len()` bytes, not
        // referred to elsewhere.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        let Ok(n) = usize::try_from(n) else {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        };
        if n == 0 {
            break;
        }
        let mut p = partial.get();
        tokens(&mut p, &buf[..n.min(buf.len())], &mut each);
        partial.set(p);
    }
}

/// `IOReturn IOPMAssertionNotify(char *name, int req_type)`, from `IOPMLibPrivate.h` (`IOKitUser`,
/// <https://github.com/apple-oss-distributions/IOKitUser/blob/main/pwr_mgt.subproj/IOPMLibPrivate.h>).
/// It sends the request to powerd and keeps no pointer to `name`; `IOReturn` is `kern_return_t`,
/// an `int`.
type AssertionNotify = unsafe extern "C" fn(name: *const c_char, req_type: c_int) -> c_int;

/// The SPI, looked up once in the images already loaded (IOKit is: libcaff links it), so a macOS
/// without it fails [`AssertionChanges::register`] instead of the binary failing to load.
fn assertion_notify() -> Option<AssertionNotify> {
    static FOUND: OnceLock<Option<AssertionNotify>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY:
        // Operation: `dlsym(RTLD_DEFAULT, symbol)` (dlsym(3)).
        // Contract: `symbol` must be a NUL-terminated string; `RTLD_DEFAULT` searches every
        // loaded image. It returns the address or NULL and keeps no pointer.
        // Evidence: TYPE FACT: the `c"..."` literal is a `&'static CStr`.
        let raw = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"IOPMAssertionNotify".as_ptr()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY:
        // Operation: `mem::transmute::<*mut c_void, AssertionNotify>(raw)`.
        // Contract (std): both types have the same size (a pointer), and the value must be valid
        // for the target type: a non-null pointer to a function with that ABI and signature.
        // Evidence: LOCAL FACT: `raw` is non-null. DEPENDENCY LEMMA: on arm64 and x86_64 macOS,
        // `dlsym` of a function symbol returns its entry point, and the symbol
        // `IOPMAssertionNotify` exported by IOKit is the C function declared in
        // `IOPMLibPrivate.h` with the prototype `AssertionNotify` mirrors (above).
        Some(unsafe { std::mem::transmute::<*mut c_void, AssertionNotify>(raw) })
    })
}

/// A notify(3) registration, on its own fd, for any power assertion change by any process:
/// created, changed or released. One change may arrive as several tokens (a release by timeout
/// and the holder's exit each post); [`AssertionChanges::drain`] folds them. Cancelled on drop,
/// which closes the fd.
#[derive(Debug)]
pub struct AssertionChanges {
    // Safety invariant: `fd` is the open descriptor notify(3) created for `token`, which stays
    // registered on it until `drop`, which alone cancels it.
    fd: RawFd,
    token: c_int,
    partial: Cell<([u8; 4], usize)>,
}

impl AssertionChanges {
    /// Asks powerd to post the change notification, then registers for it on a new, non-blocking
    /// fd. The request lasts as long as this process (powerd forgets it when the process exits,
    /// checked live), so there is nothing to undo, and undoing it is not done: it is not known
    /// whether powerd counts requests per process or once for all.
    ///
    /// # Errors
    /// `Unsupported` when this macOS has no `IOPMAssertionNotify`, its `IOReturn` when it fails,
    /// a registration's status, or fcntl(2)'s errno.
    pub fn register() -> io::Result<AssertionChanges> {
        let Some(ask) = assertion_notify() else {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        };
        // SAFETY:
        // Operation: `IOPMAssertionNotify(name, kIOPMNotifyRegister)`.
        // Contract (`IOPMLibPrivate.h`): `name` must be a NUL-terminated string, read only during
        // the call.
        // Evidence: TYPE FACT: `ASSERTIONS_ANY_CHANGE` is a `&'static CStr`. `ask` is the SPI
        // with this prototype (`assertion_notify`).
        let rc = unsafe { ask(ASSERTIONS_ANY_CHANGE.as_ptr(), IOPM_NOTIFY_REGISTER) };
        if rc != 0 {
            return Err(io::Error::other(format!("IOPMAssertionNotify 0x{rc:08x}")));
        }
        let mut fd: c_int = -1;
        let token = register(ASSERTIONS_ANY_CHANGE, &mut fd, 0)?;
        let this = AssertionChanges {
            fd,
            token,
            partial: Cell::new(([0; 4], 0)),
        };
        // On an error `this` drops, which cancels the token and so closes the fd.
        cloexec_nonblocking(this.fd)?;
        Ok(this)
    }

    /// The fd to watch for reads.
    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        // SAFETY:
        // Operation: `BorrowedFd::borrow_raw(fd)`.
        // Contract (std): `fd` must stay open for the returned lifetime.
        // Evidence: INVARIANT of `AssertionChanges`: `fd` is open until `drop`, and the returned
        // borrow is tied to `&self`, so it ends before `drop` can run.
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }

    /// Reads every pending notification without blocking: whether any arrived.
    #[must_use]
    pub fn drain(&self) -> bool {
        let mut any = false;
        drain_tokens(self.fd, &self.partial, |_| any = true);
        any
    }
}

impl Drop for AssertionChanges {
    fn drop(&mut self) {
        cancel(self.token);
    }
}

/// Which notices a drain saw.
#[derive(Debug, Default)]
struct Seen {
    power: bool,
    thermal: bool,
}

impl Seen {
    fn add(&mut self, token: c_int, power: c_int, thermal: c_int) {
        if token == power {
            self.power = true;
        } else if token == thermal {
            self.thermal = true;
        } else {
            self.power = true;
            self.thermal = true;
        }
    }

    /// Power first, each at most once.
    fn notices(&self) -> Vec<Notice> {
        [(self.power, Notice::Power), (self.thermal, Notice::Thermal)]
            .into_iter()
            .filter_map(|(on, n)| on.then_some(n))
            .collect()
    }
}

/// Calls `each` with every whole 4-byte big-endian token of `partial`'s bytes followed by
/// `bytes`, and leaves the incomplete rest in `partial`.
fn tokens(partial: &mut ([u8; 4], usize), mut bytes: &[u8], mut each: impl FnMut(c_int)) {
    while !bytes.is_empty() {
        let (word, have) = partial;
        let take = (4 - *have).min(bytes.len());
        word[*have..*have + take].copy_from_slice(&bytes[..take]);
        *have += take;
        bytes = &bytes[take..];
        if *have == 4 {
            each(c_int::from_be_bytes(*word));
            *have = 0;
        }
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        cancel(self.thermal);
        cancel(self.power);
    }
}

/// The current `OSThermalPressureLevel` (`notify_get_state` of the thermal-pressure name):
/// 0 nominal … 4 sleeping, `None` when it cannot be read.
///
/// The first call registers a check token that lives as long as the process (the helper, the
/// tray and `caff status` read the level repeatedly); a failed registration is retried on the
/// next call.
#[must_use]
pub fn thermal_state() -> Option<u64> {
    static TOKEN: OnceLock<c_int> = OnceLock::new();
    let token = if let Some(&t) = TOKEN.get() {
        t
    } else {
        let t = register_check(THERMAL_PRESSURE)?;
        // Two threads may both register; the loser cancels its own.
        let kept = *TOKEN.get_or_init(|| t);
        if kept != t {
            cancel(t);
        }
        kept
    };
    let mut state: u64 = 0;
    // SAFETY:
    // Operation: `notify_get_state(token, state64)` (`notify.h`).
    // Contract: `state64` must point to a writable `uint64_t`; an unknown token returns an
    // error status.
    // Evidence: LOCAL FACT: `&raw mut state` points to the live local `state`; `token` is the
    // process-wide registration, never cancelled.
    let status = unsafe { notify_get_state(token, &raw mut state) };
    (status == NOTIFY_STATUS_OK).then_some(state)
}

/// `notify_register_check(name, &token)`.
fn register_check(name: &CStr) -> Option<c_int> {
    let mut token: c_int = -1;
    // SAFETY:
    // Operation: `notify_register_check(name, out_token)` (`notify.h`).
    // Contract: `name` must be a NUL-terminated string; `out_token` must point to a writable int.
    // Evidence: TYPE FACT: `name` is a `&CStr`, alive for the call. LOCAL FACT: `&raw mut token`
    // points to the live local `token`.
    let status = unsafe { notify_register_check(name.as_ptr(), &raw mut token) };
    (status == NOTIFY_STATUS_OK).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::{Notice, Notifications, Seen, assertion_notify, thermal_state, tokens};

    // Only the lookup: registering would make powerd post for as long as the test runs.
    #[test]
    fn the_assertion_notify_spi_is_found() {
        assert!(assertion_notify().is_some());
    }

    #[test]
    fn tokens_split_across_reads_are_joined() {
        let mut partial = ([0; 4], 0);
        let mut got = Vec::new();
        let bytes = [0, 0, 0, 7, 0, 0, 1, 2];
        tokens(&mut partial, &bytes[..3], |t| got.push(t));
        assert_eq!(got, []);
        tokens(&mut partial, &bytes[3..6], |t| got.push(t));
        assert_eq!(got, [7]);
        tokens(&mut partial, &bytes[6..], |t| got.push(t));
        assert_eq!(got, [7, 258]);
        assert_eq!(partial.1, 0);
    }

    #[test]
    fn notices_are_power_first_and_unknown_is_both() {
        let mut seen = Seen::default();
        seen.add(5, 4, 5);
        seen.add(5, 4, 5);
        assert_eq!(seen.notices(), [Notice::Thermal]);
        seen.add(9, 4, 5);
        assert_eq!(seen.notices(), [Notice::Power, Notice::Thermal]);
    }

    #[test]
    #[ignore = "live: registers with notifyd and reads the thermal state"]
    fn register_and_read() {
        let n = Notifications::register().unwrap();
        let _ = n.drain();
        drop(n);
        assert!(thermal_state().is_some_and(|s| s <= 4));
        assert_eq!(
            thermal_state(),
            thermal_state(),
            "the kept token reads again"
        );
    }
}

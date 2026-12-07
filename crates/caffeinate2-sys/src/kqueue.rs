//! The one kqueue wrapper of every binary (the helper, `caff`, the drop-in and the tray): read and
//! write filters, `EVFILT_SIGNAL`, `EVFILT_TIMER` on the continuous or the uptime clock,
//! `EVFILT_PROC`, `EVFILT_USER` and `EVFILT_VNODE`. Waits fill a caller-owned [`Events`] buffer,
//! so a loop allocates nothing per wait.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::c_int;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;
use std::time::Duration;

/// Which kind of event a [`Kevent`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Filter {
    /// `EVFILT_READ`: the fd is readable (or at EOF).
    Read,
    /// `EVFILT_WRITE`: the fd accepts writes.
    Write,
    /// `EVFILT_SIGNAL`: a delivery of signal `ident` was attempted.
    Signal,
    /// `EVFILT_TIMER`: timer `ident` fired.
    Timer,
    /// `EVFILT_PROC`: process `ident` exited.
    Proc,
    /// `EVFILT_USER`: user event `ident` was triggered.
    User,
    /// `EVFILT_VNODE`: the file `ident` changed; [`Kevent::fflags`] says how.
    Vnode,
    /// Anything else.
    Other(i16),
}

impl Filter {
    fn of(raw: i16) -> Filter {
        match raw {
            libc::EVFILT_READ => Filter::Read,
            libc::EVFILT_WRITE => Filter::Write,
            libc::EVFILT_SIGNAL => Filter::Signal,
            libc::EVFILT_TIMER => Filter::Timer,
            libc::EVFILT_PROC => Filter::Proc,
            libc::EVFILT_USER => Filter::User,
            libc::EVFILT_VNODE => Filter::Vnode,
            other => Filter::Other(other),
        }
    }
}

/// One event returned by [`Kqueue::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kevent {
    /// The filter that fired.
    pub filter: Filter,
    /// The fd, signal number, timer id, pid or user id.
    pub ident: usize,
    /// The value given when the event was registered.
    pub udata: u64,
    /// `EV_EOF`: the peer closed (read and write filters) or the process exited.
    pub eof: bool,
    /// Filter data: bytes readable or writable, signal count, exit status.
    pub data: i64,
    /// Filter flags: for [`Filter::Vnode`], which of the watched [`vnode`] changes happened.
    pub fflags: u32,
}

/// The `EVFILT_VNODE` changes [`Kqueue::watch_vnode`] can report (`sys/event.h`).
pub mod vnode {
    /// The file was unlinked.
    pub const DELETE: u32 = libc::NOTE_DELETE;
    /// The file's contents were written.
    pub const WRITE: u32 = libc::NOTE_WRITE;
    /// The file grew.
    pub const EXTEND: u32 = libc::NOTE_EXTEND;
    /// The file's attributes changed.
    pub const ATTRIB: u32 = libc::NOTE_ATTRIB;
    /// The file was renamed.
    pub const RENAME: u32 = libc::NOTE_RENAME;
    /// Access to the file was revoked (its volume was unmounted).
    pub const REVOKE: u32 = libc::NOTE_REVOKE;
}

/// Which clock a timer counts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerClock {
    /// Keeps counting while the Mac sleeps (`NOTE_MACH_CONTINUOUS_TIME`): a timer that came due
    /// during sleep fires as soon as the CPU runs. Deadlines in wall time use it.
    Continuous,
    /// Stops while the Mac sleeps, like `dispatch_after(DISPATCH_TIME_NOW, …)`: the drop-in's
    /// `-t`, as Apple's caffeinate counts it.
    Uptime,
}

/// A caller-owned buffer for [`Kqueue::wait`]: allocated once, reused by every wait.
#[derive(Debug)]
pub struct Events {
    // Every element is initialized (zeroed at creation, then written only by the kernel), so the
    // buffer is always valid to read; `len` counts the ones the last wait filled.
    buf: Vec<libc::kevent>,
    len: usize,
}

impl Events {
    /// Room for `max` events per wait (clamped to 1..=1024).
    #[must_use]
    pub fn with_capacity(max: usize) -> Events {
        let empty = libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        };
        Events {
            buf: vec![empty; max.clamp(1, 1024)],
            len: 0,
        }
    }

    /// The events of the last wait.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Kevent> + '_ {
        self.buf[..self.len].iter().map(|e| Kevent {
            filter: Filter::of(e.filter),
            ident: e.ident,
            udata: u64::try_from(e.udata.addr()).unwrap_or(0),
            eof: e.flags & libc::EV_EOF != 0,
            data: i64::try_from(e.data).unwrap_or(i64::MAX),
            fflags: e.fflags,
        })
    }

    /// How many events the last wait returned.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the last wait returned none (it timed out or was interrupted).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// A kqueue, closed on drop. Close-on-exec, and not inherited across `fork` (kqueue(2)).
#[derive(Debug)]
pub struct Kqueue {
    fd: OwnedFd,
}

impl Kqueue {
    /// `kqueue()`, marked close-on-exec.
    ///
    /// # Errors
    /// kqueue(2)'s or fcntl(2)'s errno.
    pub fn new() -> io::Result<Kqueue> {
        // SAFETY:
        // Operation: `kqueue()` (kqueue(2)).
        // Contract: none on memory; it returns a new descriptor or -1.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY:
        // Operation: `OwnedFd::from_raw_fd(raw)`.
        // Contract (std): `raw` must be an open descriptor that nothing else owns or closes.
        // Evidence: LOCAL FACT: `raw >= 0` was just returned by `kqueue()`, which creates a new
        // descriptor, and it has not been given to anything else.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY:
        // Operation: `fcntl(fd, F_SETFD, FD_CLOEXEC)` (fcntl(2)).
        // Contract: none on memory for `F_SETFD`; it takes integer arguments. `fd` is open: it
        // is owned by `fd` for the call.
        let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Kqueue { fd })
    }

    fn change(
        &self,
        ident: usize,
        filter: i16,
        flags: u16,
        note: u32,
        data: isize,
        udata: u64,
    ) -> io::Result<()> {
        let change = libc::kevent {
            ident,
            filter,
            flags,
            fflags: note,
            data,
            // An opaque tag, never dereferenced: no provenance needed.
            udata: ptr::without_provenance_mut(usize::try_from(udata).unwrap_or(0)),
        };
        // SAFETY:
        // Operation: `kevent(kq, changelist, 1, NULL, 0, NULL)` (kqueue(2)).
        // Contract: `changelist` must be readable for `nchanges` `struct kevent`s; `eventlist`
        // may be NULL when `nevents` is 0; a NULL `timeout` is not waited on when `nevents` is 0.
        // The kernel stores `udata` as an opaque value and never dereferences it.
        // Evidence: LOCAL FACT: `&raw const change` points to the live local `change`, one
        // `libc::kevent` (libc 0.2.191's mirror of the SDK struct), and `nchanges` is 1.
        // `self.fd` is the open kqueue. A bad `ident` only yields an errno.
        let rc = unsafe {
            libc::kevent(
                self.fd.as_raw_fd(),
                &raw const change,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Reports `fd` readable (level-triggered) with `udata`. A closed fd's registrations go away
    /// with it.
    ///
    /// # Errors
    /// kevent(2)'s errno.
    pub fn watch_read(&self, fd: BorrowedFd<'_>, udata: u64) -> io::Result<()> {
        self.change(fd_ident(fd)?, libc::EVFILT_READ, libc::EV_ADD, 0, 0, udata)
    }

    /// Turns the read registration of `fd` off or back on (`EV_DISABLE`, `EV_ENABLE`).
    ///
    /// # Errors
    /// kevent(2)'s errno, `ENOENT` if `fd` has no read registration.
    pub fn enable_read(&self, fd: BorrowedFd<'_>, udata: u64, on: bool) -> io::Result<()> {
        let flags = if on {
            libc::EV_ENABLE
        } else {
            libc::EV_DISABLE
        };
        self.change(fd_ident(fd)?, libc::EVFILT_READ, flags, 0, 0, udata)
    }

    /// Removes the read registration of `fd`; none is fine.
    ///
    /// # Errors
    /// kevent(2)'s errno other than `ENOENT`.
    pub fn unwatch_read(&self, fd: BorrowedFd<'_>) -> io::Result<()> {
        missing_ok(self.change(fd_ident(fd)?, libc::EVFILT_READ, libc::EV_DELETE, 0, 0, 0))
    }

    /// Reports `fd` writable once (`EV_ONESHOT`) with `udata`.
    ///
    /// # Errors
    /// kevent(2)'s errno.
    pub fn watch_write_once(&self, fd: BorrowedFd<'_>, udata: u64) -> io::Result<()> {
        let flags = libc::EV_ADD | libc::EV_ONESHOT;
        self.change(fd_ident(fd)?, libc::EVFILT_WRITE, flags, 0, 0, udata)
    }

    /// Reports every attempt to deliver `signal`. The filter coexists with the signal's
    /// disposition, so callers that handle it here first set it to `SIG_IGN`
    /// ([`crate::signal::ignore_signal`]).
    ///
    /// # Errors
    /// kevent(2)'s errno.
    pub fn watch_signal(&self, signal: c_int) -> io::Result<()> {
        let ident =
            usize::try_from(signal).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.change(ident, libc::EVFILT_SIGNAL, libc::EV_ADD, 0, 0, 0)
    }

    /// Reports the exit of process `pid` once, with `udata` (`EVFILT_PROC`, `NOTE_EXIT`). The
    /// pid is sign-extended as Apple's `(uintptr_t)pid_t` ident is, so a negative pid gets the
    /// kernel's `ESRCH`, as in Apple's caffeinate. Only `NOTE_EXIT`: `NOTE_EXITSTATUS` is refused
    /// for other users' processes.
    ///
    /// # Errors
    /// kevent(2)'s errno; `ESRCH` when the process is already gone (or the pid is not one).
    pub fn watch_exit(&self, pid: i32, udata: u64) -> io::Result<()> {
        let ident = isize::try_from(pid).unwrap_or(-1).cast_unsigned();
        let flags = libc::EV_ADD | libc::EV_ONESHOT;
        self.change(ident, libc::EVFILT_PROC, flags, libc::NOTE_EXIT, 0, udata)
    }

    /// Reports the `changes` ([`vnode`] flags) of the file open as `fd`, with `udata`, cleared
    /// when reported (`EV_CLEAR`). The watch follows the file, not its path: after a rename over
    /// the path (an atomic replace) the caller reopens the path and watches again.
    ///
    /// # Errors
    /// kevent(2)'s errno.
    pub fn watch_vnode(&self, fd: BorrowedFd<'_>, changes: u32, udata: u64) -> io::Result<()> {
        let flags = libc::EV_ADD | libc::EV_CLEAR;
        self.change(fd_ident(fd)?, libc::EVFILT_VNODE, flags, changes, 0, udata)
    }

    /// Registers user event `ident` (`EVFILT_USER`, cleared when reported). Its events carry
    /// `udata` = `ident`, because a trigger rewrites the stored value.
    ///
    /// # Errors
    /// kevent(2)'s errno.
    pub fn add_user(&self, ident: usize) -> io::Result<()> {
        let flags = libc::EV_ADD | libc::EV_CLEAR;
        self.change(ident, libc::EVFILT_USER, flags, 0, 0, ident as u64)
    }

    /// Triggers user event `ident`, from any thread.
    ///
    /// # Errors
    /// kevent(2)'s errno; `ENOENT` when `ident` was not added.
    pub fn trigger_user(&self, ident: usize) -> io::Result<()> {
        self.change(
            ident,
            libc::EVFILT_USER,
            0,
            libc::NOTE_TRIGGER,
            0,
            ident as u64,
        )
    }

    /// Sets timer `ident` to fire once, `after` from now on the continuous clock, which keeps
    /// counting while the Mac sleeps (`NOTE_MACH_CONTINUOUS_TIME`, `sys/event.h`); a
    /// timer that came due during sleep fires as soon as the CPU runs. `None` removes it.
    ///
    /// # Errors
    /// kevent(2)'s errno.
    pub fn set_timer(&self, ident: usize, after: Option<Duration>) -> io::Result<()> {
        self.set_timer_on(ident, after, TimerClock::Continuous)
    }

    /// [`Kqueue::set_timer`] on either clock.
    ///
    /// # Errors
    /// kevent(2)'s errno, for example `EINVAL` for an interval the kernel finds too large.
    pub fn set_timer_on(
        &self,
        ident: usize,
        after: Option<Duration>,
        clock: TimerClock,
    ) -> io::Result<()> {
        let Some(after) = after else {
            return missing_ok(self.change(ident, libc::EVFILT_TIMER, libc::EV_DELETE, 0, 0, 0));
        };
        // At least 1 ns: a zero interval would fire at once and forever if re-armed.
        let nanos = isize::try_from(after.as_nanos())
            .unwrap_or(isize::MAX)
            .max(1);
        let flags = libc::EV_ADD | libc::EV_ONESHOT;
        let note = match clock {
            TimerClock::Continuous => libc::NOTE_NSECONDS | libc::NOTE_MACH_CONTINUOUS_TIME,
            TimerClock::Uptime => libc::NOTE_NSECONDS,
        };
        self.change(ident, libc::EVFILT_TIMER, flags, note, nanos, 0)
    }

    /// Waits for events into `events` (as many as it holds), at most `timeout` (`None` waits
    /// indefinitely), and returns how many arrived. A signal interrupting the wait returns 0.
    ///
    /// # Errors
    /// kevent(2)'s errno other than `EINTR`.
    pub fn wait(&self, events: &mut Events, timeout: Option<Duration>) -> io::Result<usize> {
        events.len = 0;
        let ts = timeout.map(|t| libc::timespec {
            tv_sec: libc::time_t::try_from(t.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(t.subsec_nanos()),
        });
        let ts_ptr = ts.as_ref().map_or(ptr::null(), ptr::from_ref);
        let n = c_int::try_from(events.buf.len()).unwrap_or(c_int::MAX);
        // SAFETY:
        // Operation: `kevent(kq, NULL, 0, eventlist, nevents, timeout)` (kqueue(2)).
        // Contract: `eventlist` must be valid for writes of `nevents` `struct kevent`s; `timeout`
        // is NULL or points to a readable `timespec`; the kernel writes at most `nevents` events
        // and returns how many. It keeps no pointer.
        // Evidence: LOCAL FACT: `events.buf` holds `n` initialized `libc::kevent`s (its length,
        // at most 1024), exclusively borrowed through `&mut events` for the call, so
        // `as_mut_ptr()` is aligned and valid for writes of `n` of them. TYPE FACT:
        // `libc::kevent` holds integers and a raw pointer, so any bytes the kernel writes are
        // valid values. `ts_ptr` is NULL or points to the local `ts`, alive until after the
        // call. `self.fd` is the open kqueue.
        // Postcondition: on success the first `rc` elements hold the events.
        let rc = unsafe {
            libc::kevent(
                self.fd.as_raw_fd(),
                ptr::null(),
                0,
                events.buf.as_mut_ptr(),
                n,
                ts_ptr,
            )
        };
        let Ok(count) = usize::try_from(rc) else {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(0)
            } else {
                Err(e)
            };
        };
        events.len = count.min(events.buf.len());
        Ok(events.len)
    }

    /// Blocks until at least one event arrives, retrying after a signal interrupts the wait.
    ///
    /// # Errors
    /// kevent(2)'s errno other than `EINTR`.
    pub fn wait_for_any(&self, events: &mut Events) -> io::Result<()> {
        while self.wait(events, None)? == 0 {}
        Ok(())
    }
}

/// The kqueue's own fd is readable while events are pending, so another loop (a dispatch read
/// source, an outer kqueue) can wait on it and then [`Kqueue::wait`] with a zero timeout.
impl AsFd for Kqueue {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

fn fd_ident(fd: BorrowedFd<'_>) -> io::Result<usize> {
    usize::try_from(fd.as_raw_fd()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn missing_ok(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::{Events, Filter, Kevent, Kqueue, TimerClock, vnode};
    use crate::clock::monotonic;

    /// One wait, collected for assertions.
    fn wait(kq: &Kqueue, timeout: Option<Duration>) -> Vec<Kevent> {
        let mut events = Events::with_capacity(8);
        kq.wait(&mut events, timeout).unwrap();
        events.iter().collect()
    }

    #[test]
    fn read_write_and_eof() {
        let kq = Kqueue::new().unwrap();
        let (a, mut b) = UnixStream::pair().unwrap();
        kq.watch_read(a.as_fd(), 7).unwrap();
        assert_eq!(wait(&kq, Some(Duration::ZERO)), []);
        b.write_all(b"hi").unwrap();
        let ev = wait(&kq, Some(Duration::from_secs(1)));
        assert_eq!(ev.len(), 1);
        assert_eq!(
            (ev[0].filter, ev[0].udata, ev[0].data),
            (Filter::Read, 7, 2)
        );
        kq.watch_write_once(a.as_fd(), 8).unwrap();
        let ev = wait(&kq, Some(Duration::from_secs(1)));
        assert!(ev.iter().any(|e| e.filter == Filter::Write && e.udata == 8));
        // A shutdown, not a drop: a child spawned meanwhile by another test may hold a copy of
        // `b` from before std marked it close-on-exec.
        b.shutdown(std::net::Shutdown::Write).unwrap();
        kq.unwatch_read(a.as_fd()).unwrap();
        kq.unwatch_read(a.as_fd()).unwrap();
        kq.watch_read(a.as_fd(), 9).unwrap();
        let ev = wait(&kq, Some(Duration::from_secs(1)));
        assert!(
            ev.iter().any(|e| e.filter == Filter::Read && e.eof),
            "{ev:?}"
        );
    }

    #[test]
    fn timer_fires_once_after_its_interval() {
        let kq = Kqueue::new().unwrap();
        let start = monotonic();
        kq.set_timer(1, Some(Duration::from_millis(30))).unwrap();
        let ev = wait(&kq, Some(Duration::from_secs(2)));
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].filter, Filter::Timer);
        assert!(monotonic().saturating_sub(start) >= Duration::from_millis(29));
        assert_eq!(wait(&kq, Some(Duration::from_millis(60))), []);
        kq.set_timer(1, Some(Duration::from_secs(60))).unwrap();
        kq.set_timer(1, None).unwrap();
        kq.set_timer(1, None).unwrap();
        assert_eq!(wait(&kq, Some(Duration::from_millis(10))), []);
    }

    #[test]
    fn user_event_from_another_thread() {
        let kq = std::sync::Arc::new(Kqueue::new().unwrap());
        kq.add_user(3).unwrap();
        let k = kq.clone();
        std::thread::spawn(move || k.trigger_user(3).unwrap())
            .join()
            .unwrap();
        let ev = wait(&kq, Some(Duration::from_secs(1)));
        assert_eq!(
            (ev[0].filter, ev[0].ident, ev[0].udata),
            (Filter::User, 3, 3)
        );
        assert_eq!(wait(&kq, Some(Duration::ZERO)), [], "EV_CLEAR");
    }

    #[test]
    fn process_exit() {
        let kq = Kqueue::new().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        // The child may already have exited; then the registration fails with ESRCH.
        if kq.watch_exit(pid, 5).is_ok() {
            let ev = wait(&kq, Some(Duration::from_secs(10)));
            assert_eq!((ev[0].filter, ev[0].udata), (Filter::Proc, 5));
        }
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn the_buffer_is_reused_and_holds_at_most_its_capacity() {
        let kq = Kqueue::new().unwrap();
        for ident in 1..=3 {
            kq.add_user(ident).unwrap();
            kq.trigger_user(ident).unwrap();
        }
        let mut events = Events::with_capacity(2);
        assert_eq!(kq.wait(&mut events, Some(Duration::ZERO)).unwrap(), 2);
        assert_eq!(events.iter().len(), 2);
        assert_eq!(kq.wait(&mut events, Some(Duration::ZERO)).unwrap(), 1);
        assert_eq!(kq.wait(&mut events, Some(Duration::ZERO)).unwrap(), 0);
        assert!(events.is_empty());
    }

    #[test]
    fn uptime_timer_fires() {
        let kq = Kqueue::new().unwrap();
        kq.set_timer_on(2, Some(Duration::from_millis(5)), TimerClock::Uptime)
            .unwrap();
        let mut events = Events::with_capacity(1);
        kq.wait_for_any(&mut events).unwrap();
        assert_eq!(events.iter().next().unwrap().filter, Filter::Timer);
    }

    #[test]
    fn negative_pid_is_the_kernels_esrch() {
        let kq = Kqueue::new().unwrap();
        let err = kq.watch_exit(-1, 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn vnode_write_and_rename() {
        let dir = std::env::temp_dir().join(format!("c2-kq-vnode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("watched");
        std::fs::write(&path, "a").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let kq = Kqueue::new().unwrap();
        let all = vnode::WRITE | vnode::EXTEND | vnode::DELETE | vnode::RENAME;
        kq.watch_vnode(file.as_fd(), all, 11).unwrap();
        assert_eq!(wait(&kq, Some(Duration::ZERO)), []);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"b")
            .unwrap();
        let ev = wait(&kq, Some(Duration::from_secs(1)));
        assert_eq!((ev[0].filter, ev[0].udata), (Filter::Vnode, 11));
        assert_ne!(ev[0].fflags & (vnode::WRITE | vnode::EXTEND), 0);
        assert_eq!(wait(&kq, Some(Duration::ZERO)), [], "EV_CLEAR");
        // An atomic replace renames another file over the path: the old file is unlinked.
        crate::fs::atomic_write(&path, b"c", 0o644, crate::fs::Durability::Rename).unwrap();
        let ev = wait(&kq, Some(Duration::from_secs(1)));
        assert_ne!(ev[0].fflags & vnode::DELETE, 0, "{ev:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

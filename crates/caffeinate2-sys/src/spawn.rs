//! Child processes: `SpawnBuilder`, the one `posix_spawn` of every binary (explicit
//! environment, `POSIX_SPAWN_CLOEXEC_DEFAULT`, `POSIX_SPAWN_SETSIGDEF`), `waitpid`, and caff's
//! terminal calls (`tcgetpgrp`/`getpgrp`, `isatty`, moving fds above 2 with `F_DUPFD_CLOEXEC`).
//! Signal dispositions and masks are `sys::signal`'s.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_short};
use std::io;

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::ptr;
use std::sync::OnceLock;

use crate::signal::SignalSet;

unsafe extern "C" {
    // SAFETY (declaration): `spawn.h` (macOS SDK, available since 10.7):
    // `int posix_spawn_file_actions_addinherit_np(posix_spawn_file_actions_t *, int)`. Under
    // `POSIX_SPAWN_CLOEXEC_DEFAULT` it marks `filedes` to be passed to the child unchanged. It
    // returns 0 or an errno, and keeps no pointer beyond the call. libc 0.2.189 lacks it.
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        filedes: c_int,
    ) -> c_int;
}

/// `POSIX_SPAWN_SETSID` (`sys/spawn.h`, macOS 10.15+), missing from libc 0.2.189.
const POSIX_SPAWN_SETSID: c_int = 0x0400;

/// `isatty(fd)`.
#[must_use]
pub fn is_tty(fd: c_int) -> bool {
    // SAFETY:
    // Operation: `isatty(fd)` (isatty(3)). Contract: none on memory; a closed fd gives 0.
    unsafe { libc::isatty(fd) == 1 }
}

/// Whether `fd` is open in this process.
#[must_use]
pub fn is_open(fd: c_int) -> bool {
    // SAFETY:
    // Operation: `fcntl(fd, F_GETFD)` (fcntl(2)). Contract: `F_GETFD` takes no third
    // argument and only reads the fd's flags; a closed fd is EBADF.
    unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
}

/// Which of fds 0-2 were open at entry, and the close-on-exec `/dev/null` placeholders that
/// keep the closed ones taken while caff runs, so no fd caff or the helper client makes later
/// lands on 0-2 and writes protocol bytes to a descriptor the caller meant to be closed. The
/// placeholders are never passed to the command.
#[derive(Debug)]
pub struct Stdio {
    /// fds 0, 1, 2 open at entry.
    pub open: [bool; 3],
    /// The fds of 3 or more open at entry: the caller's (`3>log`, a make jobserver, a `flock`
    /// fd, `<(…)`), since nothing of this process exists yet when they are recorded.
    pub above: Vec<c_int>,
    _placeholders: Vec<OwnedFd>,
}

impl Stdio {
    /// The fds a tool this process runs for itself inherits (`sudo`, `launchctl`): those of 0-2
    /// open at entry.
    #[must_use]
    pub fn inherited(&self) -> Vec<c_int> {
        (0..3)
            .zip(self.open)
            .filter_map(|(fd, open)| open.then_some(fd))
            .collect()
    }

    /// The fds the user's command inherits: those of 0-2 open at entry and every fd of 3 or more
    /// the caller gave this process. Nothing this process opened is among them, whatever its
    /// close-on-exec flag, so a helper socket a client thread opens mid-spawn cannot leak.
    #[must_use]
    pub fn for_command(&self) -> Vec<c_int> {
        let mut fds = self.inherited();
        fds.extend(&self.above);
        fds
    }
}

/// Records fds 0-2 and fills the closed ones, once per process: `caff`'s `main` calls it before
/// anything can create an fd, and later calls return that first record.
#[must_use]
pub fn reserve_stdio() -> &'static Stdio {
    static STDIO: OnceLock<Stdio> = OnceLock::new();
    STDIO.get_or_init(reserve)
}

fn reserve() -> Stdio {
    let open = [is_open(0), is_open(1), is_open(2)];
    let above = open_fds().into_iter().filter(|&fd| fd > 2).collect();
    let mut placeholders = Vec::new();
    for (fd, was_open) in (0..3).zip(open) {
        if was_open {
            continue;
        }
        // SAFETY:
        // Operation: `open(path, O_RDWR | O_CLOEXEC)` (open(2)).
        // Contract: `path` must be NUL-terminated; the mode argument is not read without
        // `O_CREAT`. Evidence: TYPE FACT: a `c""` literal is NUL-terminated and static.
        let raw = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if raw < 0 {
            continue;
        }
        // SAFETY:
        // Operation: `OwnedFd::from_raw_fd(raw)`.
        // Contract (std): `raw` is open and owned by nothing else. Evidence: LOCAL FACT: it was
        // just returned by `open` and given to nothing else.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        // `open` takes the lowest free fd; anything else is not a placeholder and is closed.
        if raw == fd {
            placeholders.push(owned);
        }
    }
    Stdio {
        open,
        above,
        _placeholders: placeholders,
    }
}

/// This process's open fds in ascending order, from `proc_pidinfo(PROC_PIDLISTFDS)`; when that
/// fails (a sandbox that denies `proc_info`), every fd below `getdtablesize()` that `F_GETFD`
/// finds open.
#[must_use]
pub fn open_fds() -> Vec<c_int> {
    listed_fds().unwrap_or_else(|| {
        // SAFETY:
        // Operation: `getdtablesize()` (getdtablesize(2)). Contract: none; it returns the table
        // size.
        let size = unsafe { libc::getdtablesize() };
        (0..size).filter(|&fd| is_open(fd)).collect()
    })
}

fn listed_fds() -> Option<Vec<c_int>> {
    let pid = std::process::id().cast_signed();
    let record = std::mem::size_of::<libc::proc_fdinfo>();
    // Room for fds opened between the sizing and the read; a full buffer may be truncated.
    let mut room = 16;
    for _ in 0..4 {
        // SAFETY:
        // Operation: `proc_pidinfo(pid, PROC_PIDLISTFDS, 0, NULL, 0)` (libproc.h).
        // Contract: with a NULL buffer and size 0 it writes nothing and returns the byte size the
        // list needs, or 0 or less on failure.
        // Evidence: LOCAL FACT: the buffer is null and the size 0.
        let needed =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
        let count = usize::try_from(needed).ok().filter(|&n| n > 0)? / record + room;
        let empty = libc::proc_fdinfo {
            proc_fd: -1,
            proc_fdtype: 0,
        };
        let mut buf = vec![empty; count];
        let size = c_int::try_from(count * record).ok()?;
        // SAFETY:
        // Operation: `proc_pidinfo(pid, PROC_PIDLISTFDS, 0, buffer, buffersize)` (libproc.h).
        // Contract: `buffer` must be writable for `buffersize` bytes; the kernel writes at most
        // that many, whole `proc_fdinfo` records, returns the bytes written (0 or less on
        // failure) and keeps no pointer.
        // Evidence: LOCAL FACT: `buf` is an initialized `Vec<proc_fdinfo>` of `count` records,
        // `size` bytes, exclusively borrowed for the call; TYPE FACT: `proc_fdinfo` is two
        // integers, valid for any bytes written.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                size,
            )
        };
        let got = usize::try_from(written).ok().filter(|&w| w > 0)? / record;
        if got < count {
            let mut fds: Vec<c_int> = buf[..got].iter().map(|i| i.proc_fd).collect();
            fds.sort_unstable();
            return Some(fds);
        }
        room *= 8;
    }
    None
}

/// Points fds 0, 1 and 2 at `/dev/null`: a detached process (`caff start`'s session) lets go of
/// the terminal or pipe it was started with, so a reader of that pipe sees its end. Whatever
/// was on 0-2 is closed by the `dup2`.
///
/// # Errors
/// open(2)'s or dup2(2)'s errno.
pub fn detach_stdio() -> io::Result<()> {
    // SAFETY:
    // Operation: `open(path, O_RDWR | O_CLOEXEC)` (open(2)).
    // Contract: `path` must be NUL-terminated; the mode argument is not read without `O_CREAT`.
    // Evidence: TYPE FACT: a `c""` literal is NUL-terminated and static.
    let raw = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY:
    // Operation: `OwnedFd::from_raw_fd(raw)`.
    // Contract (std): `raw` is open and owned by nothing else. Evidence: LOCAL FACT: it was just
    // returned by `open` and given to nothing else.
    let null = unsafe { OwnedFd::from_raw_fd(raw) };
    for fd in 0..3 {
        if null.as_raw_fd() == fd {
            continue;
        }
        // SAFETY:
        // Operation: `dup2(fildes, fildes2)` (dup2(2)). Contract: none on memory; integer
        // arguments. `null` is open for the call (it owns its fd); fds 0-2 are the process's
        // standard streams, which std's handles write by number without owning them.
        if unsafe { libc::dup2(null.as_raw_fd(), fd) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // `null` itself is 0-2 only when one of them was closed; then it must stay open.
    if null.as_raw_fd() <= 2 {
        std::mem::forget(null);
    }
    Ok(())
}

/// `fd` itself if it is above 2, else a close-on-exec duplicate at 3 or more.
///
/// # Errors
/// fcntl(2)'s errno.
pub fn above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() > 2 {
        return Ok(fd);
    }
    // SAFETY:
    // Operation: `fcntl(fd, F_DUPFD_CLOEXEC, 3)` (fcntl(2)). Contract: none on memory; integer
    // arguments. `fd` is open: it is owned by `fd` for the call.
    let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY:
    // Operation: `OwnedFd::from_raw_fd(raw)`. Contract (std): `raw` is open and owned by
    // nothing else. Evidence: LOCAL FACT: `fcntl` just created it.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// The controlling terminal (`/dev/tty`), close-on-exec and above 2; `None` without one.
#[must_use]
pub fn open_tty() -> Option<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY:
    // Operation: `open(path, flags)` (open(2)). Contract: `path` NUL-terminated; no mode is
    // read without `O_CREAT`. Evidence: TYPE FACT: a `c""` literal.
    let raw = unsafe { libc::open(c"/dev/tty".as_ptr(), flags) };
    if raw < 0 {
        return None;
    }
    // SAFETY:
    // Operation: `OwnedFd::from_raw_fd(raw)`. Contract (std): `raw` is open and owned by
    // nothing else. Evidence: LOCAL FACT: just returned by `open`.
    above_stdio(unsafe { OwnedFd::from_raw_fd(raw) }).ok()
}

/// Whether this process is in the foreground process group of `tty`; `false` without a tty.
#[must_use]
pub fn in_foreground(tty: Option<BorrowedFd<'_>>) -> bool {
    let Some(tty) = tty else {
        return false;
    };
    // SAFETY:
    // Operation: `tcgetpgrp(fd)` (tcgetpgrp(3)). Contract: none on memory; an fd that is not
    // a terminal gives -1. `tty` is open: borrowed for the call.
    let fg = unsafe { libc::tcgetpgrp(tty.as_raw_fd()) };
    // SAFETY:
    // Operation: `getpgrp()` (getpgrp(2)). Contract: none; it cannot fail.
    let me = unsafe { libc::getpgrp() };
    fg >= 0 && fg == me
}

/// The child's environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Env<'a> {
    /// This process's environment, read through std (which holds its environment lock), never
    /// through `environ` directly.
    Inherit,
    /// Exactly these `KEY=value` entries (what the root side's children get).
    Only(&'a [&'a str]),
}

/// What happens to one of the child's fds. Every fd not named here is closed in the child
/// (`POSIX_SPAWN_CLOEXEC_DEFAULT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FdAction {
    /// Passed as it is (`posix_spawn_file_actions_addinherit_np`).
    Inherit(c_int),
    /// The caller's first fd becomes the child's second (`adddup2`).
    Dup2(c_int, c_int),
    /// `/dev/null`, opened for writing (`addopen`).
    DevNull(c_int),
}

/// One `posix_spawn` of every caller (caff's command, the installer's and login item's tools):
/// only the fds named reach the child (`POSIX_SPAWN_CLOEXEC_DEFAULT`), the signals in `sigdef`
/// are `SIG_DFL` in it (`POSIX_SPAWN_SETSIGDEF`), and the environment is passed explicitly. The
/// cwd, process group, session and signal mask are inherited. std's `Command` is not used: it
/// passes every fd without `FD_CLOEXEC`, and std sets that flag after creating a socket, so a
/// socket made on another thread could reach the child.
#[derive(Debug, Clone)]
pub struct SpawnBuilder<'a> {
    argv: Vec<&'a [u8]>,
    search_path: bool,
    env: Env<'a>,
    sigdef: SignalSet,
    fds: Vec<FdAction>,
    setsid: bool,
}

impl<'a> SpawnBuilder<'a> {
    /// A spawn of `argv` (`argv[0]` is the program), with this process's environment, no fd
    /// and no signal reset.
    #[must_use]
    pub fn new(argv: impl IntoIterator<Item = &'a OsStr>) -> SpawnBuilder<'a> {
        SpawnBuilder {
            argv: argv.into_iter().map(OsStrExt::as_bytes).collect(),
            search_path: false,
            env: Env::Inherit,
            sigdef: SignalSet::EMPTY,
            fds: Vec::new(),
            setsid: false,
        }
    }

    /// Starts the child in a new session (`POSIX_SPAWN_SETSID`): no controlling terminal, its own
    /// process group, so neither a terminal's signals nor its hangup reach it.
    #[must_use]
    pub fn setsid(mut self, on: bool) -> SpawnBuilder<'a> {
        self.setsid = on;
        self
    }

    /// Look `argv[0]` up in `PATH` (`posix_spawnp`) instead of requiring an absolute path.
    #[must_use]
    pub fn search_path(mut self, on: bool) -> SpawnBuilder<'a> {
        self.search_path = on;
        self
    }

    /// The child's environment.
    #[must_use]
    pub fn env(mut self, env: Env<'a>) -> SpawnBuilder<'a> {
        self.env = env;
        self
    }

    /// The signals that are `SIG_DFL` in the child.
    #[must_use]
    pub fn sigdef(mut self, set: SignalSet) -> SpawnBuilder<'a> {
        self.sigdef = set;
        self
    }

    /// Passes this process's `fd` to the child unchanged. It must be open: a closed one fails the
    /// whole spawn with `EBADF`.
    #[must_use]
    pub fn inherit(mut self, fd: c_int) -> SpawnBuilder<'a> {
        self.fds.push(FdAction::Inherit(fd));
        self
    }

    /// Makes this process's `from` the child's `to`.
    #[must_use]
    pub fn dup2(mut self, from: c_int, to: c_int) -> SpawnBuilder<'a> {
        self.fds.push(FdAction::Dup2(from, to));
        self
    }

    /// Opens `/dev/null` for reading and writing as the child's `fd`.
    #[must_use]
    pub fn dev_null(mut self, fd: c_int) -> SpawnBuilder<'a> {
        self.fds.push(FdAction::DevNull(fd));
        self
    }

    /// Spawns the child and returns its pid.
    ///
    /// # Errors
    /// `InvalidInput` for an empty `argv`, a relative `argv[0]` without
    /// [`SpawnBuilder::search_path`], or a NUL byte in an argument or environment entry;
    /// otherwise the errno of the spawn (`ENOENT` when the program is not found).
    pub fn spawn(&self) -> io::Result<i32> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        let Some(&program) = self.argv.first() else {
            return Err(invalid());
        };
        if !self.search_path && !program.starts_with(b"/") {
            return Err(invalid());
        }
        let arguments = c_strings(self.argv.iter().map(|a| a.to_vec()))?;
        let entries = match self.env {
            Env::Inherit => c_strings(std::env::vars_os().map(|(k, v)| {
                let mut entry = k.into_vec();
                entry.push(b'=');
                entry.extend(v.into_vec());
                entry
            }))?,
            Env::Only(list) => c_strings(list.iter().map(|e| e.as_bytes().to_vec()))?,
        };
        let arg_ptrs = null_terminated(&arguments);
        let env_ptrs = null_terminated(&entries);

        let mut actions = Actions::new()?;
        for &action in &self.fds {
            match action {
                FdAction::Inherit(fd) => actions.inherit(fd)?,
                FdAction::Dup2(from, to) => actions.dup2(from, to)?,
                FdAction::DevNull(fd) => actions.dev_null(fd)?,
            }
        }
        let mut attr = Attr::new()?;
        attr.set_flags(self.sigdef, self.setsid)?;

        let spawn_fn = if self.search_path {
            libc::posix_spawnp
        } else {
            libc::posix_spawn
        };
        let mut pid: libc::pid_t = 0;
        // SAFETY:
        // Operation: `posix_spawn` or `posix_spawnp(pid, path, file_actions, attrp, argv, envp)`
        // (posix_spawn(2)); both have the same signature and contract.
        // Contract: `pid` points to a writable `pid_t`; `path` is a NUL-terminated string;
        // `file_actions` and `attrp` point to objects initialized by their `_init` functions and
        // not yet destroyed; `argv` and `envp` point to arrays of pointers to NUL-terminated
        // strings, each array ending with a null pointer, all readable for the call. The callee
        // does not write through any of them except `pid`, and keeps none after it returns.
        // Evidence: LOCAL FACT: `&raw mut pid` points to the live local. `arguments[0]` is a
        // live `CString` (`argv` is non-empty, checked above, and `c_strings` makes one
        // `CString` per item), so its pointer is NUL-terminated. INVARIANT of `Actions` and
        // `Attr` (their `Safety invariant`): each holds an initialized, not yet destroyed
        // object, and both live until the end of this function. The Safety-usable invariant of
        // `null_terminated`: `arg_ptrs` and `env_ptrs` hold one pointer per `CString` of
        // `arguments` and `entries`, then a null pointer, valid while those are neither mutated
        // nor dropped; LOCAL FACT: neither is touched after `null_terminated` and both live
        // until the end of this function. The environment is our own copy, so no other thread's
        // `setenv` can change it during the call.
        // Postcondition: on 0, `pid` holds the child's pid.
        let rc = unsafe {
            spawn_fn(
                &raw mut pid,
                arguments[0].as_ptr(),
                &raw const actions.0,
                &raw const attr.0,
                arg_ptrs.as_ptr(),
                env_ptrs.as_ptr(),
            )
        };
        check(rc)?;
        Ok(pid)
    }
}

/// `bytes` of each item as a `CString`.
fn c_strings(items: impl Iterator<Item = Vec<u8>>) -> io::Result<Vec<CString>> {
    items
        .map(|b| CString::new(b).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput)))
        .collect()
}

/// # Safety-usable invariant
///
/// The result holds `strings[i].as_ptr()` at index `i` for every `i < strings.len()`, then one
/// null pointer. The pointers stay valid while `strings` is neither mutated nor dropped.
fn null_terminated(strings: &[CString]) -> Vec<*mut c_char> {
    strings
        .iter()
        .map(|s| s.as_ptr().cast_mut())
        .chain([ptr::null_mut()])
        .collect()
}

fn check(rc: c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// A `posix_spawn_file_actions_t`, destroyed on drop.
struct Actions(
    // Safety invariant: initialized by `posix_spawn_file_actions_init` and not yet destroyed.
    libc::posix_spawn_file_actions_t,
);

impl Actions {
    fn new() -> io::Result<Actions> {
        let mut raw: libc::posix_spawn_file_actions_t = ptr::null_mut();
        // SAFETY:
        // Operation: `posix_spawn_file_actions_init(file_actions)` (posix_spawn_file_actions_init(3)).
        // Contract: `file_actions` must point to writable storage for a
        // `posix_spawn_file_actions_t`.
        // Evidence: LOCAL FACT: `&raw mut raw` points to the live local of that type.
        // Postcondition: on 0, `raw` is an initialized object that must be destroyed once.
        check(unsafe { libc::posix_spawn_file_actions_init(&raw mut raw) })?;
        Ok(Actions(raw))
    }

    /// Passes the caller's `fd` to the child as it is.
    fn inherit(&mut self, fd: c_int) -> io::Result<()> {
        // SAFETY:
        // Operation: `posix_spawn_file_actions_addinherit_np(file_actions, fd)` (declared above).
        // Contract: `file_actions` must point to an initialized, not yet destroyed object; `fd`
        // is only recorded (a bad one makes the spawn fail with EBADF).
        // Evidence: INVARIANT of `Actions`: `self.0` is such an object; `&raw mut self.0` points
        // to it through the exclusive borrow `&mut self`.
        check(unsafe { posix_spawn_file_actions_addinherit_np(&raw mut self.0, fd) })
    }

    /// Makes `from` the child's `to`.
    fn dup2(&mut self, from: c_int, to: c_int) -> io::Result<()> {
        // SAFETY:
        // Operation: `posix_spawn_file_actions_adddup2(file_actions, fildes, newfildes)`
        // (posix_spawn_file_actions_adddup2(3)).
        // Contract: `file_actions` must point to an initialized, not yet destroyed object.
        // Evidence: INVARIANT of `Actions`, as in `inherit`.
        check(unsafe { libc::posix_spawn_file_actions_adddup2(&raw mut self.0, from, to) })
    }

    /// Opens `/dev/null` for reading and writing as the child's `fd`.
    fn dev_null(&mut self, fd: c_int) -> io::Result<()> {
        // SAFETY:
        // Operation: `posix_spawn_file_actions_addopen(file_actions, fildes, path, oflag, mode)`
        // (posix_spawn_file_actions_addopen(3)).
        // Contract: `file_actions` must point to an initialized, not yet destroyed object and
        // `path` to a NUL-terminated string, which the function copies.
        // Evidence: INVARIANT of `Actions`, as in `inherit`; TYPE FACT: `c"/dev/null"` is a
        // `&'static CStr`, NUL-terminated.
        check(unsafe {
            libc::posix_spawn_file_actions_addopen(
                &raw mut self.0,
                fd,
                c"/dev/null".as_ptr(),
                libc::O_RDWR,
                0,
            )
        })
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY:
        // Operation: `posix_spawn_file_actions_destroy(file_actions)`.
        // Contract: `file_actions` must point to an initialized object, destroyed at most once.
        // Evidence: INVARIANT of `Actions`; `drop` runs once, and nothing uses `self.0` after.
        unsafe { libc::posix_spawn_file_actions_destroy(&raw mut self.0) };
    }
}

/// A `posix_spawnattr_t`, destroyed on drop.
struct Attr(
    // Safety invariant: initialized by `posix_spawnattr_init` and not yet destroyed.
    libc::posix_spawnattr_t,
);

impl Attr {
    fn new() -> io::Result<Attr> {
        let mut raw: libc::posix_spawnattr_t = ptr::null_mut();
        // SAFETY:
        // Operation: `posix_spawnattr_init(attr)` (posix_spawnattr_init(3)).
        // Contract: `attr` must point to writable storage for a `posix_spawnattr_t`.
        // Evidence: LOCAL FACT: `&raw mut raw` points to the live local of that type.
        // Postcondition: on 0, `raw` is an initialized object that must be destroyed once.
        check(unsafe { libc::posix_spawnattr_init(&raw mut raw) })?;
        Ok(Attr(raw))
    }

    /// Only fds named by a file action reach the child, `sigdef` are at `SIG_DFL` in it, and with
    /// `setsid` it starts a new session.
    fn set_flags(&mut self, sigdef: SignalSet, setsid: bool) -> io::Result<()> {
        let set = sigdef.to_sigset();
        // SAFETY:
        // Operation: `posix_spawnattr_setsigdefault(attr, sigdefault)`
        // (posix_spawnattr_setsigdefault(3)).
        // Contract: `attr` must point to an initialized, not yet destroyed object and
        // `sigdefault` to a readable `sigset_t`, which the function copies.
        // Evidence: INVARIANT of `Attr`; `&raw mut self.0` points to it through `&mut self`.
        // LOCAL FACT: `set` is a live local `sigset_t`.
        check(unsafe { libc::posix_spawnattr_setsigdefault(&raw mut self.0, &raw const set) })?;
        // 0x4000 | 0x0004 (| 0x0400), which fits the `short` flags word.
        let session = if setsid { POSIX_SPAWN_SETSID } else { 0 };
        let flags = c_short::try_from(
            libc::POSIX_SPAWN_CLOEXEC_DEFAULT | libc::POSIX_SPAWN_SETSIGDEF | session,
        )
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY:
        // Operation: `posix_spawnattr_setflags(attr, flags)` (posix_spawnattr_setflags(3)).
        // Contract: `attr` must point to an initialized, not yet destroyed object.
        // Evidence: INVARIANT of `Attr`; `&raw mut self.0` points to it through `&mut self`.
        check(unsafe { libc::posix_spawnattr_setflags(&raw mut self.0, flags) })
    }
}

impl Drop for Attr {
    fn drop(&mut self) {
        // SAFETY:
        // Operation: `posix_spawnattr_destroy(attr)`.
        // Contract: `attr` must point to an initialized object, destroyed at most once.
        // Evidence: INVARIANT of `Attr`; `drop` runs once, and nothing uses `self.0` after.
        unsafe { libc::posix_spawnattr_destroy(&raw mut self.0) };
    }
}

/// caff's command: `posix_spawnp` of `argv` with this process's environment, `sigdef` reset to
/// `SIG_DFL` in the child, and only the fds in `pass`. Returns the child's pid.
///
/// # Errors
/// The errno of the spawn: `ENOENT` when the command is not found (caff exits 127), any other for
/// exit 126; `EINVAL` for an empty `argv` or an argument with a NUL byte.
pub fn spawn(argv: &[OsString], sigdef: SignalSet, pass: &[c_int]) -> Result<i32, c_int> {
    let builder = pass.iter().fold(
        SpawnBuilder::new(argv.iter().map(OsString::as_os_str))
            .search_path(true)
            .sigdef(sigdef),
        |b, &fd| b.inherit(fd),
    );
    builder
        .spawn()
        .map_err(|e| e.raw_os_error().unwrap_or(libc::EINVAL))
}

/// The exit status of `pid`, or 128 plus the signal that ended it: a blocking `waitpid`, retried
/// after `EINTR`.
///
/// # Errors
/// waitpid(2)'s errno (`ECHILD` when `pid` is not our child).
pub fn wait_exit(pid: i32) -> io::Result<i32> {
    let mut status: c_int = 0;
    loop {
        // SAFETY:
        // Operation: `waitpid(pid, stat_loc, 0)` (wait(2)).
        // Contract: `stat_loc` must be null or point to a writable `int`.
        // Evidence: LOCAL FACT: `&raw mut status` points to the live local `status`.
        let rc = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        if rc == pid {
            break;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        128 + libc::WTERMSIG(status)
    })
}

/// What `waitpid` reported about the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Child {
    /// It exited with this status.
    Exited(i32),
    /// It died by this signal.
    Signaled(c_int),
    /// It was stopped by this signal.
    Stopped(c_int),
}

/// `waitpid(pid, WNOHANG | WUNTRACED)`: `None` when there is nothing (more) to report.
///
/// # Errors
/// waitpid(2)'s errno other than `EINTR` (`ECHILD` when `pid` is not our child).
pub fn wait_child(pid: i32) -> io::Result<Option<Child>> {
    wait_with(pid, libc::WNOHANG | libc::WUNTRACED)
}

/// [`wait_child`] that blocks until the child exits, dies or stops: the fallback when the event
/// loop that reports `SIGCHLD` fails, so the child is still reaped and its status passed on.
///
/// # Errors
/// waitpid(2)'s errno, other than `EINTR` (retried).
pub fn wait_child_blocking(pid: i32) -> io::Result<Child> {
    loop {
        if let Some(child) = wait_with(pid, libc::WUNTRACED)? {
            return Ok(child);
        }
    }
}

fn wait_with(pid: i32, options: c_int) -> io::Result<Option<Child>> {
    loop {
        let mut status: c_int = 0;
        // SAFETY:
        // Operation: `waitpid(pid, stat_loc, options)` (wait(2)). Contract: `stat_loc`
        // writable for one `int`. Evidence: LOCAL FACT: `status` is a local, exclusively
        // borrowed for the call.
        let rc = unsafe { libc::waitpid(pid, &raw mut status, options) };
        if rc == 0 {
            return Ok(None);
        }
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        return Ok(if libc::WIFEXITED(status) {
            Some(Child::Exited(libc::WEXITSTATUS(status)))
        } else if libc::WIFSIGNALED(status) {
            Some(Child::Signaled(libc::WTERMSIG(status)))
        } else if libc::WIFSTOPPED(status) {
            Some(Child::Stopped(libc::WSTOPSIG(status)))
        } else {
            None
        });
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{Child, SignalSet, spawn, wait_child};

    fn wait(pid: i32) -> Child {
        loop {
            if let Some(c) = wait_child(pid).unwrap() {
                return c;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn exit_status_and_signal_are_reported() {
        let pid = spawn(&args(&["sh", "-c", "exit 7"]), SignalSet::EMPTY, &[0, 1, 2]).unwrap();
        assert_eq!(wait(pid), Child::Exited(7));
        let pid = spawn(
            &args(&["sh", "-c", "kill -USR1 $$"]),
            SignalSet::EMPTY,
            &[0, 1, 2],
        )
        .unwrap();
        assert_eq!(wait(pid), Child::Signaled(libc::SIGUSR1));
    }

    #[test]
    fn not_found_is_enoent() {
        let err = spawn(
            &args(&["caff-no-such-command-x"]),
            SignalSet::EMPTY,
            &[0, 1, 2],
        )
        .unwrap_err();
        assert_eq!(err, libc::ENOENT);
        assert_eq!(spawn(&[], SignalSet::EMPTY, &[]).unwrap_err(), libc::EINVAL);
    }

    #[test]
    fn only_the_passed_fds_reach_the_child() {
        // An fd without close-on-exec at 200 or above, as a careless library might leave one.
        // SAFETY:
        // Operation: `fcntl(1, F_DUPFD, 200)` (fcntl(2)). Contract: none on memory; integer
        // arguments. The new fd is owned by this test alone and closed below.
        let fd = unsafe { libc::fcntl(1, libc::F_DUPFD, 200) };
        assert!(fd >= 200, "{fd}");
        let script = format!("[ -e /dev/fd/{fd} ] && exit 1; exit 0");
        let sh = args(&["sh", "-c", &script]);
        let pid = spawn(&sh, SignalSet::EMPTY, &[0, 1, 2]).unwrap();
        assert_eq!(wait(pid), Child::Exited(0), "fd {fd} leaked into the child");
        // The check sees an fd that is passed.
        let pid = spawn(&sh, SignalSet::EMPTY, &[0, 1, 2, fd]).unwrap();
        assert_eq!(wait(pid), Child::Exited(1));
        // SAFETY:
        // Operation: `close(fd)` (close(2)). Contract: none on memory; closing an fd another
        // owner still uses would be an I/O-safety bug. Evidence: `fd` came from the `fcntl`
        // above and no `OwnedFd` or other value owns it.
        unsafe { libc::close(fd) };
    }
}

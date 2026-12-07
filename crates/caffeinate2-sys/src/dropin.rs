//! The drop-in's process calls, made with no thread and no CF state before the fork: `fork`,
//! `execvp` (or `posix_spawnp` in place, for an explicit environment), `getppid`, the holder's
//! go-ahead pipe, closing fds from 3, `signal(SIG_IGN)` and `_exit`. Its exit timer and pid
//! watch use `kqueue::Kqueue`.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{CString, OsString, c_char, c_int, c_short};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::mem;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::parent_id;
use std::panic;
use std::ptr;

use crate::log;

/// The argument vector of `execvp`, built before the fork so the launched pid only has to call it.
#[derive(Debug)]
pub struct ExecArgs {
    args: Vec<CString>,
    // Safety invariant: `ptrs.len() == args.len() + 1`; `ptrs[i] == args[i].as_ptr()` for every
    // `i < args.len()` and the last entry is null. `args` is never mutated after construction.
    ptrs: Vec<*const c_char>,
}

/// `bytes` up to its first NUL byte, as a C string: all a C `argv` or `envp` entry can carry.
fn c_string(bytes: &[u8]) -> CString {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    CString::new(&bytes[..end]).unwrap_or_default()
}

/// `strings` as a C array: one pointer per string, then a null pointer.
///
/// # Safety-usable invariant
///
/// The result holds `strings[i].as_ptr()` at index `i` for every `i < strings.len()`, then one
/// null pointer; the pointers stay valid while `strings` is neither mutated nor dropped (a
/// `CString`'s heap buffer does not move when the `Vec` holding it moves).
fn null_terminated(strings: &[CString]) -> Vec<*const c_char> {
    strings
        .iter()
        .map(|s| s.as_ptr())
        .chain([ptr::null()])
        .collect()
}

impl ExecArgs {
    /// The vector for `argv`, or `None` when it is empty (there is no program to run). A NUL
    /// byte ends its argument there, which is all a C `argv` can carry.
    #[must_use]
    pub fn new(argv: &[OsString]) -> Option<ExecArgs> {
        if argv.is_empty() {
            return None;
        }
        let strings: Vec<CString> = argv.iter().map(|arg| c_string(arg.as_bytes())).collect();
        // Keeps the invariant (the Safety-usable invariant of `null_terminated`).
        let ptrs = null_terminated(&strings);
        Some(ExecArgs {
            args: strings,
            ptrs,
        })
    }

    /// The program name, `argv[0]`, as `perror(*argv)` prints it.
    #[must_use]
    pub fn name(&self) -> &[u8] {
        self.args.first().map_or(&[], |arg| arg.as_bytes())
    }
}

/// The environment the launched pid execs the utility with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEnv {
    /// This process's, as `execvp` passes it.
    Inherit,
    /// Exactly these `NAME=value` entries (each cut at a NUL byte).
    Only(Vec<OsString>),
}

/// What [`launch_utility`] returns instead of forking: the process has run a second thread, and
/// a forked child of a threaded process may not use CoreFoundation or IOKit (libcaff's `# Fork`
/// docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Threaded;

/// The holder's answer to a launched pid that waits for it before the exec (`gated` in
/// [`launch_utility`]). Dropping it unanswered makes the launched pid exit 1 without running the
/// utility. For a launched pid that does not wait it does nothing.
#[derive(Debug)]
pub struct Gate(Option<PipeWriter>);

impl Gate {
    /// A gate nobody waits on, for a holder run outside [`launch_utility`].
    #[must_use]
    pub const fn none() -> Gate {
        Gate(None)
    }

    /// The launched pid goes on and execs the utility.
    pub fn open(self) {
        self.send(0);
    }

    /// The launched pid exits with `status` (1 when 0 is given) and the utility never runs.
    pub fn refuse(self, status: u8) {
        self.send(status.max(1));
    }

    fn send(mut self, byte: u8) {
        if let Some(mut writer) = self.0.take() {
            // A launched pid that is gone reads nothing; the holder sees its exit anyway.
            let _ = writer.write_all(&[byte]);
        }
    }
}

/// In the launched pid: waits for the holder's answer. `None` to go on, or the status to exit
/// with; a holder gone without an answer is 1.
fn wait_for_gate(mut reader: PipeReader) -> Option<c_int> {
    let mut byte = [0u8];
    match reader.read_exact(&mut byte) {
        Ok(()) if byte[0] == 0 => None,
        Ok(()) => Some(c_int::from(byte[0])),
        Err(_) => Some(1),
    }
}

/// Apple's `forkChild` and what follows it (`PowerManagement` `caffeinate/caffeinate.c`).
///
/// After `fork()`, the calling process (the launched pid) execs `utility`; if that fails it
/// writes the `perror(*argv)` line and `_exit`s 127 (ENOENT) or 126. Before the exec it first
/// waits, when `gated`, for the holder's [`Gate`] answer (a refusal `_exit`s with its status),
/// then runs `prepare(plan)`, which may change this process (its credentials, say) and gives
/// the environment of the exec, or the status to `_exit` with instead. The forked child (the
/// holder) exits 0 at once if its parent is already pid 1; otherwise it closes every fd from 3
/// up but the gate's (the open ones, listed with `proc_pidinfo` into a buffer allocated before
/// the fork; every slot to `getdtablesize() - 1` when the list is unavailable), ignores SIGINT
/// and SIGQUIT, runs `holder(plan, ppid, gate)` and exits with its result (a panic in `holder`
/// aborts). If `fork()` fails, the `perror("")` line is written and the process exits 0; if the
/// gate's pipe cannot be made, the same line and exit 1.
///
/// Neither process ever returns into the caller's frames; the function returns only if the
/// process has ever run a second thread, and then without forking.
///
/// # Safety
///
/// The caller must ensure that, at the call:
/// 1. no file descriptor of 3 or more is owned by a value reachable from a `static`, a
///    thread-local or `plan` (values owned only by the caller's frames may own one: the holder
///    never returns into those frames, so it never uses or drops them);
/// 2. the process has made no CoreFoundation or IOKit call, directly or through the
///    `libcaff` library;
/// 3. `holder` calls no framework other than CoreFoundation and IOKit (directly or through the
///    `libcaff` library) and uses no file descriptor of 3 or more that it did not open itself,
///    other than through the [`Gate`] it is given. It may start threads and open descriptors of
///    its own: it runs in a fresh process forked from a single-threaded one, so no lock in it
///    is held by a thread that does not exist there.
pub unsafe fn launch_utility<P: std::panic::RefUnwindSafe>(
    utility: &ExecArgs,
    plan: &P,
    gated: bool,
    prepare: fn(&P) -> Result<ExecEnv, c_int>,
    holder: fn(&P, i32, Gate) -> c_int,
) -> Threaded {
    if !single_threaded() {
        return Threaded;
    }
    // Close-on-exec at creation (`std::io::pipe`), so neither end reaches the utility.
    let gate = if gated {
        match io::pipe() {
            Ok(ends) => Some(ends),
            Err(e) => {
                log::write_stderr(&perror_line(b"", e.raw_os_error().unwrap_or(0)));
                exit(1)
            }
        }
    } else {
        None
    };
    // Allocated here, so the child lists its fds without allocating.
    let mut open_fds = FdList::sized_for_this_process();
    // SAFETY:
    // Operation: `fork()` (fork(2)).
    // Contract: `fork` itself has no memory precondition. fork(2) CAVEATS: in the child every
    // framework or library API "should be assumed to be unsafe after a fork() unless explicitly
    // documented to be safe"; there is no exemption for a single-threaded parent.
    // Evidence:
    // - The launched pid (the parent) is the process that called `fork`, not the child, so the
    //   caveat does not apply to it: it reads the gate pipe, runs `prepare` and calls `execvp`
    //   or `posix_spawnp`, `write(2)` and `_exit`.
    // - The holder's framework use is CoreFoundation and IOKit only (PRECONDITION 3). The
    //   `libcaff` library documents itself as usable in a child forked by a single-threaded
    //   parent that made no CF or IOKit call before (DEPENDENCY LEMMA: its `# Fork` docs); CF's
    //   own fork check refuses a child's CF use only when `pthread_is_threaded_np()` was true at
    //   the fork. Both conditions hold: `single_threaded()` just returned true (LOCAL FACT: no
    //   second thread was ever created, and nothing between the check and the fork creates
    //   one: `io::pipe` and the fd list are a system call and an allocation), and no CF or
    //   IOKit call has been made (PRECONDITION 2). Since the parent had one thread, the child's
    //   copy of every lock (malloc's, std's) was free at the fork, so the holder may allocate,
    //   start threads and use std as any process does.
    // Postcondition: two processes run this code; `pid` is 0 in the child, the child's pid in
    // the parent, -1 (no child) on failure.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => {
            let error = errno();
            log::write_stderr(&perror_line(b"", error));
            exit(0)
        }
        0 => {
            let parent = parent_id().cast_signed();
            if parent == 1 {
                exit(0);
            }
            // The reader's fd is closed below with the rest; its owner is never dropped.
            let writer = gate.map(|(reader, writer)| {
                mem::forget(reader);
                writer
            });
            let keep = writer.as_ref().map(AsRawFd::as_raw_fd);
            // SAFETY:
            // Operation: `close_from(3, &mut open_fds, keep)`.
            // Contract (its `# Safety`): no value that owns a file descriptor of 3 or more,
            // other than `keep`, may be used or dropped after the call.
            // Evidence: such a value is owned either by a `static` or thread-local or by the
            // caller's frames, or it is one of the gate's two ends. The first kind does not
            // exist: none did at the call (PRECONDITION 1), and since then only
            // `single_threaded`, `io::pipe`, `FdList::sized_for_this_process`, `fork` and
            // `parent_id` ran (LOCAL FACT), which store nothing in a static (the pipe's ends and
            // the list are locals). The caller's frames are never resumed: the child leaves
            // through `exit` or `abort` below, which run no destructor of a stack frame (AXIOM:
            // `std::process::exit`, `std::process::abort` docs), and an unwinding panic in
            // `holder` is caught before it reaches them. Of the gate, the reader was forgotten
            // just above (never dropped) and the writer's fd is `keep`. `holder` cannot reach
            // any other: a `fn` pointer captures nothing (TYPE FACT), its argument `plan` owns
            // no such descriptor (PRECONDITION 1), and it uses no such descriptor it did not
            // open itself but the gate's (PRECONDITION 3).
            unsafe { close_from(3, &mut open_fds, keep) };
            ignore(libc::SIGINT);
            ignore(libc::SIGQUIT);
            let gate = Gate(writer);
            match panic::catch_unwind(move || holder(plan, parent, gate)) {
                Ok(code) => exit(code),
                Err(payload) => {
                    // Dropping the payload could run its code; the process ends here anyway.
                    mem::forget(payload);
                    std::process::abort()
                }
            }
        }
        _ => {
            if let Some((reader, writer)) = gate {
                // Only the holder's copy may stay open, so that its exit ends the read.
                drop(writer);
                if let Some(status) = wait_for_gate(reader) {
                    exit_now(status);
                }
            }
            let env = match prepare(plan) {
                Ok(env) => env,
                Err(status) => exit_now(status),
            };
            let error = utility.exec(&env);
            log::write_stderr(&perror_line(utility.name(), error));
            exit_now(if error == libc::ENOENT { 127 } else { 126 })
        }
    }
}

impl ExecArgs {
    /// `execvp(argv[0], argv)` with this process's environment, or the same search and
    /// replacement through `posix_spawnp` with `POSIX_SPAWN_SETEXEC` for an explicit one (the
    /// in-place spawn passes fds, signal dispositions and the mask on as `execve` does, since no
    /// file action or other flag is set). Returns only on failure, with its `errno`.
    fn exec(&self, env: &ExecEnv) -> c_int {
        let ExecEnv::Only(entries) = env else {
            // SAFETY:
            // Operation: `execvp(file, argv)` (execvp(3)).
            // Contract: `file` must be a NUL-terminated string and `argv` a null-terminated
            // array of pointers to NUL-terminated strings, all readable for the call. On
            // success the process image is replaced (nothing of this program runs again); on
            // failure it returns -1.
            // Evidence: INVARIANT of `ExecArgs::ptrs`: it holds one pointer per `CString` of
            // `args` (TYPE FACT: NUL-terminated, no interior NUL) and ends with null, and `args`
            // has not changed since. `ExecArgs::new` never builds an empty `args` (LOCAL FACT:
            // it returns `None` instead), so `ptrs[0]` is `args[0].as_ptr()`, a valid `file`.
            // `self` is borrowed for the whole call, so neither vector is dropped or mutated
            // while `execvp` reads them.
            unsafe { libc::execvp(self.ptrs[0], self.ptrs.as_ptr()) };
            return errno();
        };
        let strings: Vec<CString> = entries.iter().map(|e| c_string(e.as_bytes())).collect();
        let envp = null_terminated(&strings);
        let mut attr: libc::posix_spawnattr_t = ptr::null_mut();
        // SAFETY:
        // Operation: `posix_spawnattr_init(attr)` (posix_spawnattr_init(3)).
        // Contract: `attr` must point to writable storage for a `posix_spawnattr_t`.
        // Evidence: LOCAL FACT: `&raw mut attr` points to the live local of that type.
        // Postcondition: on 0, `attr` is an initialized object to destroy once.
        let rc = unsafe { libc::posix_spawnattr_init(&raw mut attr) };
        if rc != 0 {
            return rc;
        }
        // 0x0040, which fits the `short` flags word.
        let flags = c_short::try_from(libc::POSIX_SPAWN_SETEXEC).unwrap_or(0);
        // SAFETY:
        // Operation: `posix_spawnattr_setflags(attr, flags)` (posix_spawnattr_setflags(3)).
        // Contract: `attr` must point to an initialized, not yet destroyed object.
        // Evidence: POSTCONDITION of the successful `posix_spawnattr_init` above; it is
        // destroyed only at the end of this function.
        let mut rc = unsafe { libc::posix_spawnattr_setflags(&raw mut attr, flags) };
        if rc == 0 {
            // SAFETY:
            // Operation: `posix_spawnp(pid, file, file_actions, attrp, argv, envp)`
            // (posix_spawn(2)).
            // Contract: `pid` may be null (not reported); `file` is a NUL-terminated string;
            // `file_actions` may be null (none); `attrp` points to an initialized, not yet
            // destroyed object; `argv` and `envp` point to arrays of pointers to NUL-terminated
            // strings, each ending with a null pointer, all readable for the call. Nothing is
            // written through them and none is kept. With `POSIX_SPAWN_SETEXEC` a success
            // replaces this process image like `execve` and does not return.
            // Evidence: `self.ptrs` as for `execvp` above (INVARIANT of `ExecArgs::ptrs`);
            // `attr` as for `setflags` above; `envp` is the Safety-usable invariant of
            // `null_terminated` over `strings`, a live local neither mutated nor dropped before
            // the end of this function. The `*mut` casts only satisfy the C prototype, which
            // does not write through them.
            rc = unsafe {
                libc::posix_spawnp(
                    ptr::null_mut(),
                    self.ptrs[0],
                    ptr::null(),
                    &raw const attr,
                    self.ptrs.as_ptr().cast::<*mut c_char>(),
                    envp.as_ptr().cast::<*mut c_char>(),
                )
            };
        }
        // SAFETY:
        // Operation: `posix_spawnattr_destroy(attr)`.
        // Contract: `attr` must point to an initialized object, destroyed at most once.
        // Evidence: initialized above, and this is the only destroy.
        unsafe { libc::posix_spawnattr_destroy(&raw mut attr) };
        rc
    }
}

/// `perror(name)`'s bytes: `name: message\n`, or `message\n` when `name` is empty.
#[must_use]
pub fn perror_line(name: &[u8], error: c_int) -> Vec<u8> {
    let mut line = Vec::new();
    if !name.is_empty() {
        line.extend_from_slice(name);
        line.extend_from_slice(b": ");
    }
    line.extend_from_slice(&strerror(error));
    line.push(b'\n');
    line
}

/// `strerror(error)`'s text (`No such file or directory`, `Unknown error: 999`).
fn strerror(error: c_int) -> Vec<u8> {
    let mut buf = [0u8; 256];
    // SAFETY:
    // Operation: `strerror_r(errnum, strerrbuf, buflen)` (strerror(3)).
    // Contract: `strerrbuf` must be writable for `buflen` bytes; the function writes at most
    // `buflen` bytes, NUL-terminated when it fits (it returns ERANGE after truncating
    // otherwise), and keeps no pointer. It is thread-safe, unlike `strerror`.
    // Evidence: `buf` is a local array of 256 bytes (TYPE FACT), exclusively borrowed through
    // the pointer for the call, and `buflen` is its length.
    unsafe { libc::strerror_r(error, buf.as_mut_ptr().cast(), buf.len()) };
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    buf[..end].to_vec()
}

fn errno() -> c_int {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

unsafe extern "C" {
    // The block's obligation: the signature matches `<pthread/pthread.h>`, `int
    // pthread_is_threaded_np(void);` (no argument, `int` result is `c_int`). Declared `safe`: it
    // has no precondition and only reads a process-wide flag, so every call is sound.
    safe fn pthread_is_threaded_np() -> c_int;
}

/// Whether this process has never run a second thread: `pthread_is_threaded_np() == 0`, the
/// test CoreFoundation applies at a fork. The flag is set when the first other thread is created
/// and never cleared, and reading it is no syscall, so a sandbox cannot make it fail.
fn single_threaded() -> bool {
    pthread_is_threaded_np() == 0
}

/// A buffer for `proc_pidinfo(PROC_PIDLISTFDS)`, allocated before the fork so the child can list
/// its open fds without allocating.
struct FdList {
    buf: Vec<libc::proc_fdinfo>,
}

/// Room for this many more fds than the parent had at the sizing: the child's table is a copy
/// of the parent's, so only fds opened between the sizing and the fork need it.
const FD_HEADROOM: usize = 64;

impl FdList {
    /// Sized from `proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, NULL, 0)` (the bytes the list
    /// needs now) plus [`FD_HEADROOM`]; a failed sizing (a sandbox that denies `proc_info`)
    /// gives only the headroom, and the child then falls back to the full loop.
    fn sized_for_this_process() -> FdList {
        // SAFETY:
        // Operation: `proc_pidinfo(pid, PROC_PIDLISTFDS, 0, NULL, 0)` (libproc.h).
        // Contract: with a NULL buffer and size 0 it writes nothing and returns the byte size
        // the list needs, or 0 or less on failure.
        // Evidence: LOCAL FACT: the buffer is null and the size 0.
        let bytes = unsafe {
            libc::proc_pidinfo(
                std::process::id().cast_signed(),
                libc::PROC_PIDLISTFDS,
                0,
                ptr::null_mut(),
                0,
            )
        };
        let now = usize::try_from(bytes).unwrap_or(0) / mem::size_of::<libc::proc_fdinfo>();
        let empty = libc::proc_fdinfo {
            proc_fd: -1,
            proc_fdtype: 0,
        };
        FdList {
            buf: vec![empty; now + FD_HEADROOM],
        }
    }

    /// The open fds of this process, or `None` when the list cannot be read or may not fit (a
    /// full buffer may be truncated). Makes one syscall and no allocation.
    fn read(&mut self) -> Option<&[libc::proc_fdinfo]> {
        let size = c_int::try_from(mem::size_of_val(self.buf.as_slice())).ok()?;
        // SAFETY:
        // Operation: `proc_pidinfo(pid, PROC_PIDLISTFDS, 0, buffer, buffersize)` (libproc.h).
        // Contract: `buffer` must be writable for `buffersize` bytes; the kernel writes at most
        // that many, whole `proc_fdinfo` records, and returns the bytes written (0 or less on
        // failure). It keeps no pointer. It is a plain system call, safe in a forked child.
        // Evidence: LOCAL FACT: `self.buf` is an initialized `Vec<proc_fdinfo>` of exactly
        // `size` bytes, exclusively borrowed for the call; TYPE FACT: `proc_fdinfo` is two
        // integers, valid for any bytes written.
        let written = unsafe {
            libc::proc_pidinfo(
                std::process::id().cast_signed(),
                libc::PROC_PIDLISTFDS,
                0,
                self.buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                size,
            )
        };
        let written = usize::try_from(written).ok().filter(|&w| w > 0)?;
        let count = written / mem::size_of::<libc::proc_fdinfo>();
        (count < self.buf.len()).then(|| &self.buf[..count])
    }
}

/// For the benches: forks, closes every fd from 3 up in the child as the drop-in's holder does
/// (`listed`: from `PROC_PIDLISTFDS`, else the `getdtablesize()` loop) and waits for it.
///
/// # Errors
/// fork(2)'s or waitpid(2)'s errno, or `Other` when the child did not exit 0.
#[doc(hidden)]
pub fn close_from_in_child(listed: bool) -> io::Result<()> {
    let mut list = if listed {
        FdList::sized_for_this_process()
    } else {
        FdList { buf: Vec::new() }
    };
    // SAFETY:
    // Operation: `fork()` (fork(2)).
    // Contract: in the child of a multi-threaded process only async-signal-safe functions may
    // run until it execs or exits.
    // Evidence: the child below makes only system calls (`getpid`, `proc_pidinfo`,
    // `getdtablesize`, `close`, `_exit`) and touches only `list`, allocated before the fork.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // SAFETY:
        // Operation: `close_from(3, list, None)`. Contract: no owner of an fd of 3 or more is
        // used or dropped after it. Evidence: the child leaves through `_exit` right after and
        // drops nothing.
        unsafe { close_from(3, &mut list, None) };
        // SAFETY: `_exit(0)` ends the child without running anything of the parent's.
        unsafe { libc::_exit(0) };
    }
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut status = 0;
    // SAFETY:
    // Operation: `waitpid(pid, &status, 0)` (waitpid(2)).
    // Contract: `status` must be writable for one `int`. Evidence: LOCAL FACT: a live local.
    if unsafe { libc::waitpid(pid, &raw mut status, 0) } != pid {
        return Err(io::Error::last_os_error());
    }
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        Ok(())
    } else {
        Err(io::Error::other("the child failed"))
    }
}

/// Apple's "don't leak inherited FDs": closes every open fd from `first` up but `keep`. The open
/// fds come from one `proc_pidinfo(PROC_PIDLISTFDS)` into `list` (a few closes instead of one per
/// slot of the descriptor table, which can be a million); when that list is unavailable or may be
/// truncated it falls back to `close(fd)` for `first` to `getdtablesize() - 1`. Allocates
/// nothing.
///
/// # Safety
///
/// The caller must ensure that no Rust value that owns a file descriptor of `first` or more,
/// other than `keep`, is used or dropped after the call (I/O safety, `std::io`: the numbers are
/// reused by the next `open`, so such an owner would act on another resource).
unsafe fn close_from(first: c_int, list: &mut FdList, keep: Option<c_int>) {
    if let Some(open) = list.read() {
        for info in open {
            if info.proc_fd >= first && Some(info.proc_fd) != keep {
                // SAFETY:
                // Operation: `close(fd)` (close(2)).
                // Contract: the kernel rejects a closed fd with EBADF and touches no memory.
                // I/O safety (std::io) forbids closing an fd that a Rust owner still uses or
                // later drops.
                // Evidence: `fd >= first` and it is not `keep` (LOCAL FACT: the check above),
                // and no owner of such an fd is used or dropped after this function
                // (PRECONDITION).
                unsafe { libc::close(info.proc_fd) };
            }
        }
        return;
    }
    // SAFETY:
    // Operation: `getdtablesize()` (getdtablesize(2)).
    // Contract: none beyond the declaration; it returns the size of the descriptor table.
    // DEPENDENCY LEMMA: `libc` declares it as `fn getdtablesize() -> c_int`, Apple's signature.
    let max = unsafe { libc::getdtablesize() };
    for fd in (first..max).filter(|&fd| Some(fd) != keep) {
        // SAFETY:
        // Operation: `close(fd)` (close(2)).
        // Contract: the kernel rejects a closed fd with EBADF and touches no memory. I/O safety
        // (std::io) forbids closing an fd that a Rust owner still uses or later drops.
        // Evidence: `fd >= first` and it is not `keep` (LOCAL FACT: the filtered loop range),
        // and no owner of such an fd is used or dropped after this function (PRECONDITION).
        unsafe { libc::close(fd) };
    }
}

fn ignore(signal: c_int) {
    // SAFETY:
    // Operation: `signal(sig, SIG_IGN)` (signal(3)).
    // Contract: `sig` must be a valid signal number (otherwise EINVAL, no effect); installing
    // `SIG_IGN` runs no code on delivery, so no handler has to be async-signal-safe.
    // Evidence: the two callers pass `libc::SIGINT` and `libc::SIGQUIT` (LOCAL FACT).
    unsafe { libc::signal(signal, libc::SIG_IGN) };
}

/// Apple's `exit(EXIT_SUCCESS)` and friends: libc `exit`, which flushes stdio and runs atexit
/// handlers, as Apple's tool does.
#[expect(
    clippy::exit,
    reason = "the holder and the fork failure exit like Apple's tool"
)]
fn exit(code: c_int) -> ! {
    std::process::exit(code)
}

/// Apple's `_exit` after a failed `execvp`.
fn exit_now(code: c_int) -> ! {
    // SAFETY:
    // Operation: `_exit(status)` (_exit(2)).
    // Contract: none; it ends the process without running atexit handlers or destructors.
    // Skipping Rust destructors is allowed (std: `mem::forget` is safe), and no thread can
    // observe a half-done state because the process ends.
    unsafe { libc::_exit(code) }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{ExecArgs, ExecEnv, FD_HEADROOM, FdList, Gate, perror_line, single_threaded};

    #[test]
    fn the_fd_list_names_this_process_s_open_fds() {
        let mut list = FdList::sized_for_this_process();
        assert!(list.buf.len() >= FD_HEADROOM);
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let open = list.read().expect("listed");
        assert!(open.iter().any(|i| i.proc_fd == fd), "{fd} listed");
        assert!(
            open.iter()
                .any(|i| i.proc_fd == 0 || i.proc_fd == 1 || i.proc_fd == 2)
        );
    }

    const CLOSE_FROM: &str = "CAFFEINATE2_CLOSE_FROM_ALONE";
    const CLOSE_FROM_TEST: &str = "dropin::tests::close_from_closes_every_fd_from_first_up";

    // The real path, in a forked child that makes only system calls: every fd from 3 up but the
    // kept one is closed, with the list and with the fallback, and fd 2 stays open. Forking from
    // libtest's
    // runner made the result depend on the other test threads (fds they opened, closed or
    // passed around the fork, locks they held), so the test re-runs itself in a copy of this
    // binary that runs only this test, on one thread, and forks there.
    #[test]
    #[expect(
        clippy::exit,
        reason = "the re-run reports through its exit status, without libtest's output"
    )]
    fn close_from_closes_every_fd_from_first_up() {
        if std::env::var_os(CLOSE_FROM).is_some() {
            let failed = [true, false]
                .into_iter()
                .position(|use_list| !closes_in_a_forked_child(use_list));
            // 40: both passed (not 0, which a re-run that ran no test would give); 41: the list
            // failed; 42: the fallback failed.
            std::process::exit(failed.map_or(40, |at| 41 + i32::try_from(at).unwrap_or(0)));
        }
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CLOSE_FROM_TEST, "--test-threads=1"])
            .env(CLOSE_FROM, "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            ran.status.code(),
            Some(40),
            "41: with the list, 42: with the fallback\n{}{}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
    }

    /// Opens `/dev/null` twice, forks, and has the child close everything from 3 up but the
    /// second and report whether the first is closed and the second and fd 2 still open.
    fn closes_in_a_forked_child(use_list: bool) -> bool {
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let kept = std::fs::File::open("/dev/null").unwrap();
        let keep = std::os::fd::AsRawFd::as_raw_fd(&kept);
        assert!(fd >= 3 && keep >= 3);
        let mut list = if use_list {
            FdList::sized_for_this_process()
        } else {
            FdList { buf: Vec::new() }
        };
        // SAFETY:
        // Operation: `fork()`. Contract: in the child of a multi-threaded process only
        // async-signal-safe functions may run; the child below makes only system calls
        // (`getpid`, `proc_pidinfo`, `getdtablesize`, `close`, `fcntl`, `_exit`) and touches
        // only the preallocated `list`.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY:
            // Operation: `close_from(3, list, keep)`. Contract: no owner of an fd of 3 or more
            // but `keep` is used or dropped after it. Evidence: the child leaves through `_exit`
            // below and never drops `file`, `kept` or any other owner.
            unsafe { super::close_from(3, &mut list, Some(keep)) };
            // SAFETY: `fcntl(fd, F_GETFD)` and `_exit` take integers only.
            let closed = unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1;
            // SAFETY: as above.
            let stdio = unsafe { libc::fcntl(2, libc::F_GETFD) } != -1;
            // SAFETY: as above.
            let still = unsafe { libc::fcntl(keep, libc::F_GETFD) } != -1;
            // SAFETY: `_exit` ends the child without running anything of the parent's.
            unsafe { libc::_exit(i32::from(!(closed && stdio && still))) };
        }
        assert!(pid > 0);
        let mut status = 0;
        // SAFETY: `waitpid(pid, &status, 0)`: `status` is a live local int.
        assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }

    #[test]
    fn the_gate_answers_go_a_status_or_1_when_dropped() {
        let answer = |send: fn(Gate)| {
            let (reader, writer) = std::io::pipe().unwrap();
            send(Gate(Some(writer)));
            super::wait_for_gate(reader)
        };
        assert_eq!(answer(Gate::open), None);
        assert_eq!(answer(|g| g.refuse(3)), Some(3));
        assert_eq!(answer(|g| g.refuse(0)), Some(1));
        assert_eq!(answer(drop), Some(1));
        // Nobody waits: nothing to send to.
        Gate::none().refuse(2);
    }

    const EXEC_ENV: &str = "CAFFEINATE2_EXEC_ENV";
    const EXEC_ENV_TEST: &str = "dropin::tests::an_explicit_environment_replaces_this_one";

    // `posix_spawnp` in place replaces the process, so the test re-runs itself and the re-run
    // becomes `sh`, which reports the environment it got on fd 2.
    #[test]
    fn an_explicit_environment_replaces_this_one() {
        if std::env::var_os(EXEC_ENV).is_some() {
            let sh = ExecArgs::new(&[
                OsString::from("sh"),
                OsString::from("-c"),
                OsString::from("echo \"$C2_ONE:${EXEC_ENV_GONE-unset}\" >&2"),
            ])
            .unwrap();
            let error = sh.exec(&ExecEnv::Only(vec![
                OsString::from("C2_ONE=one"),
                OsString::from("PATH=/usr/bin:/bin"),
            ]));
            panic!("exec failed: {error}");
        }
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", EXEC_ENV_TEST, "--test-threads=1"])
            .env(EXEC_ENV, "1")
            .env("EXEC_ENV_GONE", "set")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(0));
        assert!(!ran.stdout.windows(11).any(|w| w == b"test result"));
        assert_eq!(ran.stderr, b"one:unset\n");
        // A program that is not there: the errno comes back, as from `execvp`.
        let missing = ExecArgs::new(&[OsString::from("caffeinate2-no-such-program")]).unwrap();
        assert_eq!(
            missing.exec(&ExecEnv::Only(vec![OsString::from("PATH=/usr/bin")])),
            libc::ENOENT
        );
    }

    #[test]
    fn a_full_list_is_not_trusted() {
        let mut list = FdList { buf: Vec::new() };
        assert!(list.read().is_none(), "empty buffer");
        list.buf = vec![
            libc::proc_fdinfo {
                proc_fd: -1,
                proc_fdtype: 0
            };
            1
        ];
        assert!(list.read().is_none(), "a full buffer may be truncated");
    }

    #[test]
    fn s08_perror_line_prefixes_the_name_unless_it_is_empty() {
        assert_eq!(
            perror_line(b"nope", libc::ENOENT),
            b"nope: No such file or directory\n"
        );
        assert_eq!(
            perror_line(b"", libc::ENOENT),
            b"No such file or directory\n"
        );
        assert_eq!(
            perror_line(b"/etc/hosts", libc::EACCES),
            b"/etc/hosts: Permission denied\n"
        );
    }

    #[test]
    fn exec_args_are_c_strings_ending_at_a_nul() {
        assert!(ExecArgs::new(&[]).is_none());
        let args = ExecArgs::new(&[OsString::from("a\0b"), OsString::from("")]).unwrap();
        assert_eq!(args.name(), b"a");
        assert_eq!(args.ptrs.len(), 3);
        assert!(args.ptrs[2].is_null());
    }

    #[test]
    fn the_fork_guard_refuses_a_process_that_ran_a_thread() {
        // A finished thread still counts: the flag is never cleared. (libtest's own threads
        // set it too; the single-threaded side is the drop-in itself, in every live mode-U row
        // of tests/differential.rs, including the sandbox row that denies proc_pidinfo.)
        std::thread::spawn(|| ()).join().unwrap();
        assert!(!single_threaded());
    }
}

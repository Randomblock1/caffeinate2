//! Raw output used before or instead of std's: `write(2)` to fds 1 and 2, with the errors of fd 2
//! ignored, and [`UnifiedLog`], one `os_log` line without an allocation. The panic hook uses
//! both.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::io;

/// The unified log subsystem of every caffeinate2 binary; each binary is a category under it.
pub const SUBSYSTEM: &str = "com.randomblock1.caffeinate2";

/// `OS_LOG_TYPE_FAULT` (`<os/log.h>`).
const FAULT: u8 = 0x11;

unsafe extern "C" {
    // The block's obligation: these match `<os/log.h>` (libsystem_trace, part of libSystem):
    // `os_log_t os_log_create(const char *subsystem, const char *category)` and
    // `void _os_log_impl(void *dso, os_log_t log, os_log_type_t type, const char *format,
    // uint8_t *buf, uint32_t size)`, the function the `os_log_with_type` macro expands to
    // (`os_log_type_t` is a `uint8_t` enum). `__dso_handle` is the linker-made symbol for the
    // mach header of the image that refers to it.
    fn os_log_create(subsystem: *const c_char, category: *const c_char) -> *mut c_void;
    fn _os_log_impl(
        dso: *const c_void,
        log: *mut c_void,
        kind: u8,
        format: *const c_char,
        buf: *mut u8,
        size: u32,
    );
    static __dso_handle: u8;
}

/// A category of [`SUBSYSTEM`] in the unified log, made once and never released, that writes a
/// line without allocating: for the panic hook, which may run when the heap cannot be trusted.
#[derive(Debug, Clone, Copy)]
pub struct UnifiedLog(*mut c_void);

// SAFETY:
// Operation: sharing an `os_log_t` across threads.
// Contract: `<os/log.h>`: log objects are thread-safe, and the ones `os_log_create` returns are
// never deallocated while the process runs.
// Evidence: `UnifiedLog` is only made by `UnifiedLog::new` from `os_log_create` and never
// released.
unsafe impl Send for UnifiedLog {}
// SAFETY: as for `Send`: the object is thread-safe and immortal.
unsafe impl Sync for UnifiedLog {}

impl UnifiedLog {
    /// The log of `category` under [`SUBSYSTEM`]. Allocates (once, inside `libsystem_trace`).
    #[must_use]
    pub fn new(category: &CStr) -> UnifiedLog {
        // SAFETY:
        // Operation: `os_log_create(subsystem, category)` (os_log_create(3)).
        // Contract: both arguments must be NUL-terminated strings, read during the call only; it
        // returns a log object, never NULL (`OS_LOG_DISABLED` at worst), that may be kept forever.
        // Evidence: LOCAL FACT: the subsystem is a `c"..."` literal and `category` a `&CStr`,
        // both NUL-terminated and alive for the call.
        UnifiedLog(unsafe {
            os_log_create(c"com.randomblock1.caffeinate2".as_ptr(), category.as_ptr())
        })
    }

    /// Writes `line` as one fault, `%{public}s`, without touching the Rust heap.
    pub fn fault(self, line: &CStr) {
        // The os_log argument buffer `__builtin_os_log_format` builds for "%{public}s": the
        // summary (0x02, a non-scalar item), one argument, then the item: descriptor 0x22 (a
        // string, public), its size (8, a pointer), and the pointer.
        let mut buf = [0u8; 12];
        buf[0] = 0x02;
        buf[1] = 1;
        buf[2] = 0x22;
        buf[3] = 8;
        buf[4..].copy_from_slice(&(line.as_ptr() as usize as u64).to_ne_bytes());
        // SAFETY:
        // Operation: `_os_log_impl(dso, log, type, format, buf, size)`, what
        // `os_log_with_type(log, OS_LOG_TYPE_FAULT, "%{public}s", line)` expands to.
        // Contract: `dso` must be the mach header of the image holding `format`, a NUL-terminated
        // string alive for the process (recorded as an offset from `dso`); `log` a log object;
        // `buf` writable for `size` bytes holding an os_log argument buffer that matches
        // `format`, whose string pointer is NUL-terminated and alive for the call.
        // Evidence: `&raw const __dso_handle` is this image's header (the linker's symbol); the
        // format is a `c"..."` literal in this binary with one `%{public}s`, which `buf` matches
        // (LOCAL FACT: one public string item holding `line`'s pointer, 12 bytes); `self.0` is
        // `os_log_create`'s result; `line` is a `&CStr` borrowed for the call.
        unsafe {
            _os_log_impl(
                (&raw const __dso_handle).cast(),
                self.0,
                FAULT,
                c"%{public}s".as_ptr(),
                buf.as_mut_ptr(),
                12,
            );
        }
    }
}

/// Writes all of `bytes` to fd 1 with `write(2)`, retrying on `EINTR`. `caff status` needs the
/// error: it exits 1 when stdout could not be written.
///
/// # Errors
///
/// The first `write(2)` error other than `EINTR`, or `WriteZero` if a write wrote nothing.
pub fn write_stdout(bytes: &[u8]) -> io::Result<()> {
    write_all(libc::STDOUT_FILENO, bytes)
}

/// Writes all of `bytes` to fd 2 with `write(2)`, ignoring every error: a closed or broken stderr
/// must not change the outcome.
pub fn write_stderr(bytes: &[u8]) {
    let _ = write_all(libc::STDERR_FILENO, bytes);
}

fn write_all(fd: c_int, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY:
        // Operation: `write(fd, buf, nbyte)` (write(2)).
        // Contract: `buf` must be readable for `nbyte` bytes for the duration of the call; `fd` is
        // only an integer to the kernel, which rejects a closed fd with EBADF (no memory effect).
        // Writing must not break the ownership of a Rust-owned descriptor.
        // Evidence: `buf` and `nbyte` come from the live slice `bytes` (TYPE FACT: a `&[u8]` is
        // valid for reads of `len()` bytes and outlives this call); the kernel only reads it.
        // `fd` is 1 or 2 (LOCAL FACT: both callers pass the libc constants). std never owns those
        // two: `Stdout` and `Stderr` only borrow them (STD FACT: their `AsFd` impls return a
        // `BorrowedFd` of fd 1 and 2), so a write here changes no owner's state, whichever binary
        // runs the panic hook and even if the fd was closed or reused.
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        match usize::try_from(n) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = bytes.get(written..).unwrap_or_default(),
            Err(_) => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    use super::write_stdout;

    const PROBE: &str = "CAFFEINATE2_STDOUT_PROBE";
    const TEST_NAME: &str = "log::tests::write_stdout_returns_the_error_of_a_broken_stdout";
    const EXIT_EPIPE: i32 = 42;
    const EXIT_OTHER_ERROR: i32 = 43;
    const EXIT_NO_ERROR: i32 = 44;

    /// `caff status` needs the error to exit 1. The child re-runs this test with stdout on a pipe
    /// whose read end the parent closes once the probe's first line arrives; the test binary
    /// ignores SIGPIPE, so later writes fail with EPIPE.
    #[test]
    #[expect(
        clippy::exit,
        reason = "the child must exit before libtest writes its result to the broken stdout"
    )]
    fn write_stdout_returns_the_error_of_a_broken_stdout() {
        if std::env::var_os(PROBE).is_some() {
            for _ in 0..100_000 {
                if let Err(error) = write_stdout(b"probe\n") {
                    std::process::exit(if error.raw_os_error() == Some(libc::EPIPE) {
                        EXIT_EPIPE
                    } else {
                        EXIT_OTHER_ERROR
                    });
                }
            }
            std::process::exit(EXIT_NO_ERROR);
        }

        let exe = std::env::current_exe().expect("current_exe");
        let mut child = Command::new(exe)
            .args(["--exact", TEST_NAME, "--test-threads=1"])
            .env(PROBE, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the probe child");
        // libtest prints its own lines first; closing the pipe before the probe writes would fail
        // libtest instead, so wait for the probe's output.
        let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut line = String::new();
        while !line.ends_with("probe\n") {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .expect("read the child's stdout");
            assert_ne!(read, 0, "the child closed stdout before the probe wrote");
        }
        drop(reader);

        let status = child.wait().expect("wait for the probe child");
        assert_eq!(status.code(), Some(EXIT_EPIPE), "child status {status:?}");
    }
}

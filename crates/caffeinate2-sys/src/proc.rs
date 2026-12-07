//! Process-table queries: a process's name, the pids of one uid (for this user's `caffeinate2-tray`
//! processes), a process's argv (`KERN_PROCARGS2`), and `kill(2)` for signals and existence
//! checks.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::io;
use std::sync::OnceLock;

/// `PROC_UID_ONLY` of `libproc.h` (`sys/proc_info.h`): list the processes of one effective uid.
const PROC_UID_ONLY: u32 = 4;

/// `proc_name(2)`: the process's name (up to 32 bytes), or `None` when it cannot be read.
#[must_use]
pub fn name(pid: i32) -> Option<String> {
    let mut buf = [0u8; 64];
    let len = u32::try_from(buf.len()).ok()?;
    // SAFETY:
    // Operation: `proc_name(pid, buffer, buffersize)` (`libproc.h`).
    // Contract: `buffer` must be valid for writes of `buffersize` bytes; it returns the length
    // of the name written there, or <= 0 on error.
    // Evidence: LOCAL FACT: `buf` is a live local array of exactly `len` bytes, valid for writes
    // and not referred to elsewhere during the call. `pid` is only an integer to the kernel.
    // Postcondition: on success the first `n` bytes of `buf` hold the name.
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast::<c_void>(), len) };
    let n = usize::try_from(n)
        .ok()
        .filter(|&n| n > 0 && n <= buf.len())?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// The bytes [`argv`] reads into first, kept per thread: most argument areas (argv and the
/// environment) fit, so a read is one `sysctl` and no allocation of the area's size.
const SCRATCH: usize = 8 * 1024;

thread_local! {
    static AREA: RefCell<Vec<u8>> = RefCell::new(vec![0; SCRATCH]);
}

/// The argument vector of `pid` from `sysctl` `KERN_PROCARGS2`, lossily decoded; `None` when it
/// cannot be read. `uid` is the process's owner as the caller read it (`ProcessInfo::uid`):
/// another user's argv can carry secrets, so it is not read (the kernel also refuses it unless
/// we are root). `attribution::live` calls it.
///
/// The record is read into a reused 8 KiB buffer. A buffer too short for the record is not an
/// error: the kernel fills it with the end of the area, so a full buffer is never parsed; the
/// size is then asked for (`oldp` NULL) and the read repeated with room for it.
#[must_use]
pub fn argv(pid: i32, uid: u32) -> Option<Vec<String>> {
    if pid <= 0 || uid != super::user::uid() {
        return None;
    }
    AREA.with_borrow_mut(|area| {
        area.resize(SCRATCH, 0);
        let len = procargs(pid, area)?;
        if len < area.len() {
            return parse_procargs(&area[..len]);
        }
        // One byte more than the record, so a full buffer still means it was cut; capped by
        // `kern.argmax`, the largest area there is.
        let need = procargs(pid, &mut [])?.min(argmax()?) + 1;
        let mut big = vec![0; need];
        let len = procargs(pid, &mut big)?;
        (len < big.len()).then(|| parse_procargs(&big[..len]))?
    })
}

/// `sysctl(KERN_PROCARGS2, pid)` into `buf`: the bytes written, or with an empty `buf` the size
/// the record needs. `None` when the kernel refuses (gone, another user's, a zombie).
fn procargs(pid: i32, buf: &mut [u8]) -> Option<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let namelen = u32::try_from(mib.len()).ok()?;
    let mut len = buf.len();
    let oldp = if buf.is_empty() {
        std::ptr::null_mut()
    } else {
        buf.as_mut_ptr().cast::<c_void>()
    };
    // SAFETY:
    // Operation: `sysctl(name, namelen, oldp, oldlenp, NULL, 0)` (sysctl(3)), a read.
    // Contract: `name` must point to `namelen` readable `int`s; `oldp` must be NULL (a size
    // query) or valid for writes of `*oldlenp` bytes; `oldlenp` must point to a readable and
    // writable `size_t`; with `newp` NULL and `newlen` 0 nothing is set. The kernel writes at
    // most `*oldlenp` bytes and stores the length written (or needed) in `*oldlenp`.
    // Evidence: LOCAL FACT: `mib` is a live local array of exactly `namelen` (3) `c_int`s;
    // `oldp` is NULL or the start of `buf`, an exclusively borrowed slice of `len` bytes;
    // `&raw mut len` points to the live local `len` (`usize`, which is `size_t` on this
    // target, TYPE FACT of libc's declaration).
    // Postcondition: on success the first `len` bytes of `buf` hold the KERN_PROCARGS2 record,
    // or `len` is the size it needs.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            namelen,
            oldp,
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(len)
}

/// `kern.argmax`, the size of the largest argument area, read once.
fn argmax() -> Option<usize> {
    static ARGMAX: OnceLock<Option<usize>> = OnceLock::new();
    *ARGMAX.get_or_init(read_argmax)
}

fn read_argmax() -> Option<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let namelen = u32::try_from(mib.len()).ok()?;
    let mut value: c_int = 0;
    let mut len = size_of::<c_int>();
    // SAFETY:
    // Operation: `sysctl(name, namelen, oldp, oldlenp, NULL, 0)` (sysctl(3)), a read.
    // Contract: as in `procargs`: `name` points to `namelen` readable `int`s, `oldp` is valid for
    // writes of `*oldlenp` bytes, `oldlenp` points to a readable and writable `size_t`.
    // Evidence: LOCAL FACT: `mib` is a live local array of `namelen` (2) `c_int`s;
    // `&raw mut value` points to the live local `c_int` `value`, exactly `len` bytes, aligned,
    // referred to by nothing else; `&raw mut len` points to the live local `usize` `len`.
    // Postcondition: on success `value` holds `kern.argmax` and `len` the bytes written.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            namelen,
            (&raw mut value).cast::<c_void>(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len != size_of::<c_int>() {
        return None;
    }
    usize::try_from(value).ok().filter(|&n| n > 0)
}

/// The arguments of a `KERN_PROCARGS2` record: `int argc`, the exec path, NUL padding, then
/// `argc` NUL-terminated strings (the environment follows and is not read). `None` when the
/// record is shorter than it says.
fn parse_procargs(record: &[u8]) -> Option<Vec<String>> {
    let (argc, rest) = record.split_first_chunk::<4>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
    if argc == 0 {
        return Some(Vec::new());
    }
    let path_end = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[path_end..];
    let mut rest = &rest[rest.iter().position(|&b| b != 0)?..];
    let mut out = Vec::with_capacity(argc.min(256));
    while out.len() < argc {
        if rest.is_empty() {
            return None;
        }
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        out.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        rest = rest.get(end + 1..).unwrap_or_default();
    }
    Some(out)
}

/// The pids of the processes whose effective uid is `uid` (`proc_listpids(PROC_UID_ONLY)`).
#[must_use]
pub fn pids_of_uid(uid: u32) -> Vec<i32> {
    let mut capacity = 1024;
    loop {
        let mut pids = vec![0i32; capacity];
        let Ok(bytes) = c_int::try_from(pids.len() * size_of::<i32>()) else {
            return Vec::new();
        };
        // SAFETY:
        // Operation: `proc_listpids(type, typeinfo, buffer, buffersize)` (`libproc.h`).
        // Contract: `buffer` must be valid for writes of `buffersize` bytes; the kernel writes
        // whole `pid_t`s and returns the number of bytes written, or <= 0 on error.
        // Evidence: LOCAL FACT: `pids` is a live `Vec<i32>` of `pids.len()` elements, so its
        // buffer is `bytes` bytes, aligned for `pid_t` (`i32`), and nothing else refers to it.
        // Postcondition: the first `n / 4` elements hold pids.
        let n = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                uid,
                pids.as_mut_ptr().cast::<c_void>(),
                bytes,
            )
        };
        let Ok(n) = usize::try_from(n) else {
            return Vec::new();
        };
        let count = n / size_of::<i32>();
        // A full buffer may mean the list was cut short; try again with room to spare.
        if count >= capacity && capacity < 1 << 20 {
            capacity *= 4;
            continue;
        }
        pids.truncate(count.min(capacity));
        pids.retain(|&p| p > 0);
        return pids;
    }
}

/// `kill(pid, sig)`. Only a single process can be named: `pid` must be positive, because 0 and
/// negative values address process groups or every process the caller may signal.
///
/// # Errors
/// `InvalidInput` for `pid <= 0`; otherwise kill(2)'s errno (`ESRCH`, `EPERM`, `EINVAL`).
pub fn signal(pid: i32, sig: c_int) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY:
    // Operation: `kill(pid, sig)` (kill(2)).
    // Contract: none on memory; it takes two integers. The process-wide effect (signalling) is
    // the caller's intent, and `pid > 0` (checked above) limits it to the one named process.
    let rc = unsafe { libc::kill(pid, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether a process with this pid exists (`kill(pid, 0)`; `EPERM` means it exists but belongs
/// to someone else).
#[must_use]
pub fn exists(pid: i32) -> bool {
    match signal(pid, 0) {
        Ok(()) => true,
        Err(e) => e.raw_os_error() == Some(libc::EPERM),
    }
}

#[cfg(test)]
mod tests {
    use super::{SCRATCH, argv, exists, name, parse_procargs, pids_of_uid, signal};

    fn record(argc: i32, tail: &[u8]) -> Vec<u8> {
        let mut r = argc.to_ne_bytes().to_vec();
        r.extend_from_slice(tail);
        r
    }

    // Argv from `KERN_PROCARGS2`: argc, exec path, padding, the arguments, env.
    #[test]
    fn sec3_3_procargs_record() {
        let r = record(
            3,
            b"/Users/x/.local/share/claude/versions/2.1\0\0\0\0claude\0--resume\0\xffx\0PATH=/bin\0",
        );
        assert_eq!(
            parse_procargs(&r),
            Some(vec![
                "claude".to_owned(),
                "--resume".to_owned(),
                "\u{fffd}x".to_owned()
            ])
        );
        // An empty argument is kept; the environment is never read.
        let r = record(2, b"/bin/sh\0sh\0\0HOME=/x\0");
        assert_eq!(
            parse_procargs(&r),
            Some(vec!["sh".to_owned(), String::new()])
        );
        assert_eq!(parse_procargs(&record(0, b"")), Some(vec![]));
        // Shorter than it says, or not a record at all.
        assert_eq!(parse_procargs(&record(3, b"/bin/sh\0sh\0")), None);
        assert_eq!(parse_procargs(&record(1, b"/bin/sh")), None);
        assert_eq!(parse_procargs(&record(-1, b"/bin/sh\0sh\0")), None);
        assert_eq!(parse_procargs(b"\x01\0"), None);
    }

    // Own uid only; launchd (pid 1) is root's.
    #[test]
    fn sec3_3_argv_of_this_process_and_not_of_root() {
        let me = i32::try_from(std::process::id()).unwrap();
        let expected: Vec<String> = std::env::args_os()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let uid = crate::user::uid();
        assert_eq!(argv(me, uid), Some(expected.clone()));
        assert_eq!(
            argv(me, uid),
            Some(expected),
            "the scratch buffer is reused"
        );
        assert_eq!(argv(me, uid + 1), None, "another owner is not read");
        assert_eq!(argv(1, 0), None);
        assert_eq!(argv(1, uid), None, "the kernel refuses root's");
        assert_eq!(argv(0, uid), None);
        assert_eq!(argv(-1, uid), None);
    }

    // A record longer than the scratch buffer: the kernel would fill a short buffer with the
    // area's end, so the read is repeated at the size the record needs.
    #[test]
    fn sec3_3_argv_longer_than_the_scratch_buffer() {
        let big = "y".repeat(3 * SCRATCH);
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .env("CAFF_TEST_BIG", &big)
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let want = Some(vec!["/bin/sleep".to_owned(), "30".to_owned()]);
        // posix_spawn returns after the exec, but allow for a fork-and-exec spawner.
        let mut got = None;
        for _ in 0..200 {
            got = argv(pid, crate::user::uid());
            if got == want {
                break;
            }
            std::thread::yield_now();
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn this_process() {
        let me = i32::try_from(std::process::id()).unwrap();
        assert!(exists(me));
        assert!(pids_of_uid(crate::user::euid()).contains(&me));
        let exe = std::env::current_exe().unwrap();
        let file = exe.file_name().unwrap().to_string_lossy().into_owned();
        let n = name(me).unwrap();
        assert!(file.starts_with(&n), "{n:?} is a prefix of {file:?}");
    }

    #[test]
    fn groups_cannot_be_signalled() {
        for pid in [0, -1, i32::MIN] {
            assert_eq!(
                signal(pid, 0).unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert!(!exists(pid));
        }
    }
}

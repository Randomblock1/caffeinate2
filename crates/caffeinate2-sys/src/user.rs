//! User identity: real and effective uid, the user database entry from `getpwuid_r` (the home
//! directory for the DEV paths, rather than `$HOME`; the name, home and shell for the drop-in's
//! `--drop-root`), a user's groups (`getgrouplist`), and switching this process's credentials
//! (`setgroups`, `setgid`, `setuid`) for `--drop-root`.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{CStr, CString, OsStr, OsString, c_char, c_int};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

/// The real uid (`getuid(2)`).
#[must_use]
pub fn uid() -> u32 {
    // SAFETY:
    // Operation: `getuid()`.
    // Contract: none; getuid(2) takes no arguments, touches no caller memory and "is always
    // successful".
    unsafe { libc::getuid() }
}

/// The real gid (`getgid(2)`).
#[must_use]
pub fn gid() -> u32 {
    // SAFETY:
    // Operation: `getgid()`.
    // Contract: none; getgid(2) takes no arguments, touches no caller memory and "is always
    // successful".
    unsafe { libc::getgid() }
}

/// The effective uid (`geteuid(2)`): 0 means root, which the PROD daemon and installer need and the
/// DEV binaries refuse.
#[must_use]
pub fn euid() -> u32 {
    // SAFETY:
    // Operation: `geteuid()`.
    // Contract: none; geteuid(2) takes no arguments, touches no caller memory and "is always
    // successful".
    unsafe { libc::geteuid() }
}

/// The real user's home directory from the user database (`getpwuid_r(getuid())`), never from
/// `$HOME`. `None` when the user has no entry or no home.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    let home = passwd(uid())?.home;
    (!home.is_empty()).then(|| PathBuf::from(home))
}

/// The fields of a user database entry that callers use. A field the entry leaves out is empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passwd {
    /// `pw_name`.
    pub name: OsString,
    /// `pw_gid`, the primary group.
    pub gid: u32,
    /// `pw_dir`.
    pub home: OsString,
    /// `pw_shell`.
    pub shell: OsString,
}

/// The user database entry of `uid` (`getpwuid_r`). `None` when there is none or it cannot be
/// read.
#[must_use]
pub fn passwd(uid: u32) -> Option<Passwd> {
    let mut size = 1024;
    loop {
        let mut buf = vec![0u8; size];
        let mut pwd = MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY:
        // Operation: `getpwuid_r(uid, pwd, buffer, bufsize, result)` (getpwent(3)).
        // Contract: `pwd` must point to a `struct passwd` valid for writes, `buffer` must be
        // valid for writes of `bufsize` bytes, and `result` must point to a writable
        // `struct passwd *`; on success the strings of `*pwd` point into `buffer`.
        // Evidence: LOCAL FACT: `pwd.as_mut_ptr()` points to the live local `pwd` (TYPE FACT:
        // `MaybeUninit<passwd>` has `passwd`'s size and alignment); `buf` is a live `Vec` of
        // exactly `buf.len()` bytes; `&raw mut result` points to the live local `result`.
        // Nothing else refers to any of them during the call.
        // Postcondition: returns 0 and sets `result` to `pwd` (entry found) or null (none), or
        // returns an errno such as ERANGE when `buf` is too small.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE && size < 1 << 20 {
            size *= 4;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        // SAFETY:
        // Operation: `MaybeUninit::assume_init_ref`.
        // Contract (std): `pwd` must be initialized and valid for `passwd`.
        // Evidence: LOCAL FACT: `zeroed` initialized every byte and the successful call above
        // (rc 0, non-null `result`) filled the struct. TYPE FACT: `passwd` holds integers and
        // raw pointers, valid for every bit pattern.
        let pwd = unsafe { pwd.assume_init_ref() };
        // SAFETY:
        // Operation: `entry_string(pw_name)`, whose `# Safety`: the pointer is null or points
        // to a NUL-terminated string, readable and not mutated until it returns.
        // Evidence: POSTCONDITION of the successful `getpwuid_r`: its string fields are null or
        // NUL-terminated strings stored in `buf`, which lives, unmodified, until the end of
        // this iteration, past this call and the two below.
        let name = unsafe { entry_string(pwd.pw_name) };
        // SAFETY: as for `pw_name` above, for `pw_dir`.
        let home = unsafe { entry_string(pwd.pw_dir) };
        // SAFETY: as for `pw_name` above, for `pw_shell`.
        let shell = unsafe { entry_string(pwd.pw_shell) };
        return Some(Passwd {
            name,
            gid: pwd.pw_gid,
            home,
            shell,
        });
    }
}

/// A string field of a user database entry, empty when the pointer is null.
///
/// # Safety
///
/// `field` must be null or point to a NUL-terminated string that is readable, and not mutated,
/// until this function returns.
unsafe fn entry_string(field: *const c_char) -> OsString {
    if field.is_null() {
        return OsString::new();
    }
    // SAFETY:
    // Operation: `CStr::from_ptr(field)`.
    // Contract (std): the pointer must be non-null, point to a NUL-terminated string that is
    // valid for reads up to and including the NUL, and not be mutated for the lifetime of the
    // returned `&CStr`.
    // Evidence: LOCAL FACT: `field` is non-null (checked above); PRECONDITION: the rest, until
    // this function returns, and the `&CStr` does not outlive it (its bytes are copied).
    let text = unsafe { CStr::from_ptr(field) };
    OsStr::from_bytes(text.to_bytes()).to_owned()
}

/// The groups of the user named `name` whose primary group is `gid` (`getgrouplist`), `gid`
/// included. `None` when the name holds a NUL byte or the list cannot be read.
///
/// `getgrouplist` asks the directory service, which may start threads in this process.
#[must_use]
pub fn group_list(name: &OsStr, gid: u32) -> Option<Vec<u32>> {
    let name = CString::new(name.as_bytes()).ok()?;
    // `getgrouplist` takes and fills `int`s; a gid above `i32::MAX` keeps its bits.
    let base = gid.cast_signed();
    let mut room: usize = 64;
    loop {
        let mut groups: Vec<c_int> = vec![0; room];
        let mut count = c_int::try_from(room).ok()?;
        // SAFETY:
        // Operation: `getgrouplist(name, basegid, groups, ngroups)` (getgrouplist(3)).
        // Contract: `name` must be a NUL-terminated string; `groups` must be writable for
        // `*ngroups` ints; `ngroups` must point to a writable int holding that room. It writes
        // at most `*ngroups` entries, stores the number found in `*ngroups`, returns -1 when
        // the room was too small, and keeps no pointer.
        // Evidence: LOCAL FACT: `name` is a live `CString`; `groups` is a live `Vec` of exactly
        // `room` ints and `count` equals `room`; `&raw mut count` points to the live local.
        let rc =
            unsafe { libc::getgrouplist(name.as_ptr(), base, groups.as_mut_ptr(), &raw mut count) };
        if rc == -1 {
            if room >= 1 << 16 {
                return None;
            }
            room *= 4;
            continue;
        }
        let found = usize::try_from(count).unwrap_or(0).min(room);
        return Some(groups[..found].iter().map(|g| g.cast_unsigned()).collect());
    }
}

/// The kernel's limit on supplementary groups (`sysconf(_SC_NGROUPS_MAX)`, 16 on macOS), which
/// `setgroups` enforces.
#[must_use]
pub fn ngroups_max() -> usize {
    // SAFETY:
    // Operation: `sysconf(name)` (sysconf(3)). Contract: none on memory; an unknown name gives
    // -1. Evidence: `_SC_NGROUPS_MAX` is a name `unistd.h` defines.
    usize::try_from(unsafe { libc::sysconf(libc::_SC_NGROUPS_MAX) }).unwrap_or(16)
}

/// Which credential call failed in [`become_user`].
#[derive(Debug)]
pub struct CredentialError {
    /// `setgroups`, `setgid` or `setuid`.
    pub call: &'static str,
    pub error: io::Error,
}

/// Makes this process run as `uid` with primary group `gid` and the supplementary `groups`:
/// `setgroups`, `setgid`, then `setuid`, the order in which each call is still allowed (the
/// first two need root). After an error the process may hold some of the new credentials and
/// should not go on to run anything.
///
/// # Errors
/// The first call that failed, with its errno (`EPERM` without root, `EINVAL` for more groups
/// than [`ngroups_max`]).
pub fn become_user(groups: &[u32], gid: u32, uid: u32) -> Result<(), CredentialError> {
    let fail = |call| CredentialError {
        call,
        error: io::Error::last_os_error(),
    };
    let count = c_int::try_from(groups.len()).unwrap_or(c_int::MAX);
    // SAFETY:
    // Operation: `setgroups(ngroups, gidset)` (setgroups(2)).
    // Contract: `gidset` must be readable for `ngroups` `gid_t`s; the kernel copies them.
    // Evidence: `groups` is a live slice of `u32`, which is `gid_t` (TYPE FACT), and `count` is
    // at most its length (saturating conversion of `groups.len()`).
    if unsafe { libc::setgroups(count, groups.as_ptr()) } != 0 {
        return Err(fail("setgroups"));
    }
    // SAFETY:
    // Operation: `setgid(gid)` (setgid(2)). Contract: none on memory; integer argument.
    if unsafe { libc::setgid(gid) } != 0 {
        return Err(fail("setgid"));
    }
    // SAFETY:
    // Operation: `setuid(uid)` (setuid(2)). Contract: none on memory; integer argument.
    if unsafe { libc::setuid(uid) } != 0 {
        return Err(fail("setuid"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{become_user, euid, group_list, home_dir, ngroups_max, passwd, uid};

    #[test]
    fn ids() {
        assert_eq!(uid(), euid(), "tests run unprivileged and without setuid");
        assert_ne!(euid(), 0, "tests must not run as root");
    }

    #[test]
    #[ignore = "live: reads the user database"]
    fn home_from_the_user_database() {
        let home = home_dir().expect("this user has a home directory");
        assert!(home.is_absolute());
    }

    #[test]
    fn root_s_entry_and_groups() {
        // root is in every user database, with its own name and primary group 0 (wheel).
        let root = passwd(0).expect("root has an entry");
        assert_eq!(root.name, "root");
        assert_eq!(root.gid, 0);
        let groups = group_list(&root.name, root.gid).expect("root's groups");
        assert!(groups.contains(&0), "{groups:?}");
        assert!(group_list("a\0b".as_ref(), 0).is_none());
        assert_eq!(ngroups_max(), 16);
    }

    #[test]
    fn switching_credentials_needs_root() {
        // Without root the first call already fails, so this test process changes nothing.
        let e = become_user(&[0], 0, 0).unwrap_err();
        assert_eq!(e.call, "setgroups");
        assert_eq!(e.error.raw_os_error(), Some(libc::EPERM));
    }
}

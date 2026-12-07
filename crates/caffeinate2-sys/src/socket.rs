//! Unix stream socket options for the helper and its client: `SO_NOSIGPIPE`, the peer's credentials
//! (`LOCAL_PEERCRED` into `xucred`) and pid (`LOCAL_PEERPID`), and `mbr_check_membership` for a
//! truncated group list. Sockets themselves are std's `UnixStream` and `UnixListener`, which are
//! close-on-exec.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{c_int, c_void};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};

/// What `LOCAL_PEERCRED` says about the peer (`struct xucred`, `sys/ucred.h`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCred {
    /// `cr_uid`, the peer's effective uid when it connected.
    pub uid: u32,
    /// `cr_groups[..cr_ngroups]`. The kernel keeps at most `NGROUPS` (16), so a full list may be
    /// cut short.
    pub groups: Vec<u32>,
}

/// `NGROUPS` of `sys/param.h`: the length of `xucred.cr_groups`.
pub const NGROUPS: usize = 16;

/// `XUCRED_VERSION` of `sys/ucred.h`.
const XUCRED_VERSION: u32 = 0;

#[link(name = "System")]
unsafe extern "C" {
    // `membership.h`: 0 on success, else an errno; `uu` is a `uuid_t`, 16 bytes.
    fn mbr_uid_to_uuid(uid: libc::uid_t, uu: *mut u8) -> c_int;
    fn mbr_gid_to_uuid(gid: libc::gid_t, uu: *mut u8) -> c_int;
    fn mbr_check_membership(user: *const u8, group: *const u8, ismember: *mut c_int) -> c_int;
}

/// `getsockopt(fd, SOL_LOCAL, option, &mut T)`, Ok only if the kernel filled exactly a `T`.
///
/// # Safety
///
/// The caller must ensure that `option` is a `SOL_LOCAL` option whose value is a `T`, and that
/// every bit pattern of `T`'s size (in particular all zeros) is a valid `T`.
unsafe fn local_option<T>(fd: BorrowedFd<'_>, option: c_int) -> io::Result<T> {
    let mut value = MaybeUninit::<T>::zeroed();
    let mut len = libc::socklen_t::try_from(size_of::<T>())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let expected = len;
    // SAFETY:
    // Operation: `getsockopt(socket, level, option_name, option_value, option_len)`.
    // Contract (getsockopt(2)): `option_value` must be valid for writes of `*option_len` bytes,
    // and `option_len` must point to a readable and writable `socklen_t`; the kernel writes at
    // most `*option_len` bytes and stores the size it wrote.
    // Evidence: LOCAL FACT: `value.as_mut_ptr()` points to the live local `value`, exactly
    // `size_of::<T>()` = `len` bytes, aligned for `T`; `&raw mut len` points to the live local
    // `len`. Nothing else refers to them during the call. TYPE FACT: `fd` is a `BorrowedFd`, open
    // for the borrow; the kernel rejects a non-socket with ENOTSOCK.
    // Postcondition: on success the first `len` bytes of `value` are the option's value.
    let rc = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_LOCAL,
            option,
            value.as_mut_ptr().cast::<c_void>(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY:
    // Operation: `MaybeUninit::assume_init`.
    // Contract (std): `value` must be initialized and valid for `T`.
    // Evidence: LOCAL FACT: `zeroed` initialized every byte and the kernel only overwrote bytes.
    // PRECONDITION: every bit pattern of `T` is a valid `T`.
    Ok(unsafe { value.assume_init() })
}

/// The peer's credentials (`LOCAL_PEERCRED`), as the kernel recorded them at `connect`.
///
/// # Errors
/// getsockopt(2)'s errno, or `InvalidData` for an `xucred` of another version or size.
pub fn peer_cred(fd: BorrowedFd<'_>) -> io::Result<PeerCred> {
    // SAFETY:
    // Operation: call `local_option::<xucred>(fd, LOCAL_PEERCRED)`.
    // Contract (`local_option` `# Safety`): the option's value is a `T`, and every bit pattern is
    // a valid `T`.
    // Evidence: DEPENDENCY LEMMA (`sys/un.h`, `sys/ucred.h`): `LOCAL_PEERCRED` returns a
    // `struct xucred`, which libc 0.2.191 mirrors. TYPE FACT: its fields are a `c_uint`, a
    // `uid_t`, a `c_short` and a `[gid_t; 16]`, integers for which every bit pattern is valid.
    let x: libc::xucred = unsafe { local_option(fd, libc::LOCAL_PEERCRED) }?;
    if x.cr_version != XUCRED_VERSION {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let n = usize::try_from(x.cr_ngroups).unwrap_or(0).min(NGROUPS);
    Ok(PeerCred {
        uid: x.cr_uid,
        groups: x.cr_groups[..n].to_vec(),
    })
}

/// The pid of the process that last wrote to the peer end (`LOCAL_PEERPID`); display only.
///
/// # Errors
/// getsockopt(2)'s errno.
pub fn peer_pid(fd: BorrowedFd<'_>) -> io::Result<i32> {
    // SAFETY:
    // Operation: call `local_option::<pid_t>(fd, LOCAL_PEERPID)`.
    // Contract (`local_option` `# Safety`): the option's value is a `T`, and every bit pattern is
    // a valid `T`.
    // Evidence: DEPENDENCY LEMMA (`sys/un.h`): `LOCAL_PEERPID` returns a `pid_t`. TYPE FACT:
    // `pid_t` is `i32`, valid for every bit pattern.
    unsafe { local_option::<libc::pid_t>(fd, libc::LOCAL_PEERPID) }
}

/// Sets `SO_NOSIGPIPE`, so a write to a closed peer fails with `EPIPE` instead of raising SIGPIPE
/// (`caff`, a client, does not ignore SIGPIPE).
///
/// # Errors
/// setsockopt(2)'s errno.
pub fn set_nosigpipe(fd: BorrowedFd<'_>) -> io::Result<()> {
    let on: c_int = 1;
    let len = libc::socklen_t::try_from(size_of::<c_int>())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY:
    // Operation: `setsockopt(socket, SOL_SOCKET, SO_NOSIGPIPE, option_value, option_len)`.
    // Contract (setsockopt(2)): `option_value` must be valid for reads of `option_len` bytes.
    // Evidence: LOCAL FACT: `&raw const on` points to the live local `c_int` `on`, and `len` is
    // its size. TYPE FACT: `fd` is a `BorrowedFd`, open for the borrow.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const on).cast::<c_void>(),
            len,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether user `uid` is a member of group `gid`, nested groups included (`mbr_check_membership`),
/// for a peer whose group list may be truncated.
///
/// # Errors
/// The errno that one of the `mbr_*` calls returned.
pub fn is_member(uid: u32, gid: u32) -> io::Result<bool> {
    let mut user = [0u8; 16];
    let mut group = [0u8; 16];
    // SAFETY:
    // Operation: `mbr_uid_to_uuid(uid, uu)` (`membership.h`).
    // Contract: `uu` must be valid for writes of a `uuid_t`, 16 bytes.
    // Evidence: LOCAL FACT: `user` is a live local `[u8; 16]`, not referred to elsewhere.
    let rc = unsafe { mbr_uid_to_uuid(uid, user.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    // SAFETY:
    // Operation: `mbr_gid_to_uuid(gid, uu)` (`membership.h`).
    // Contract: `uu` must be valid for writes of a `uuid_t`, 16 bytes.
    // Evidence: LOCAL FACT: `group` is a live local `[u8; 16]`, not referred to elsewhere.
    let rc = unsafe { mbr_gid_to_uuid(gid, group.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    let mut member: c_int = 0;
    // SAFETY:
    // Operation: `mbr_check_membership(user, group, ismember)` (`membership.h`).
    // Contract: `user` and `group` must be readable `uuid_t`s (16 bytes each), and `ismember`
    // must point to a writable `int`.
    // Evidence: LOCAL FACT: `user` and `group` are live local `[u8; 16]` arrays, filled by the
    // two successful calls above; `&raw mut member` points to the live local `member`.
    let rc = unsafe { mbr_check_membership(user.as_ptr(), group.as_ptr(), &raw mut member) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok(member == 1)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    use super::{is_member, peer_cred, peer_pid, set_nosigpipe};

    #[test]
    fn peer_of_a_socket_pair_is_this_process() {
        let (a, b) = UnixStream::pair().unwrap();
        let cred = peer_cred(a.as_fd()).unwrap();
        assert_eq!(cred.uid, crate::user::euid());
        assert!(!cred.groups.is_empty() && cred.groups.len() <= 16);
        assert_eq!(
            peer_pid(a.as_fd()).unwrap(),
            i32::try_from(std::process::id()).unwrap()
        );
        set_nosigpipe(b.as_fd()).unwrap();
        drop(a);
        let err = (&b).write_all(b"x").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EPIPE));
    }

    #[test]
    fn not_a_socket() {
        let f = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            peer_cred(f.as_fd()).unwrap_err().raw_os_error(),
            Some(libc::ENOTSOCK)
        );
    }

    #[test]
    #[ignore = "live: asks opendirectoryd about this user's groups"]
    fn membership_of_this_user() {
        let me = crate::user::euid();
        let primary = {
            let (a, _b) = UnixStream::pair().unwrap();
            peer_cred(a.as_fd()).unwrap().groups[0]
        };
        assert!(is_member(me, primary).unwrap());
        // `wheel` (0) holds only root on a stock Mac.
        assert!(!is_member(me, 0).unwrap());
    }
}

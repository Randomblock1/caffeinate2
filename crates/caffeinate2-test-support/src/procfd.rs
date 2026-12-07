//! Another process's open fds, through `proc_pidinfo(PROC_PIDLISTFDS)`.

#![allow(
    unsafe_code,
    reason = "proc_pidinfo; listed in crates/unsafe-allowlist.txt"
)]

/// Up to 256 of `pid`'s open fds, or `None` when `proc_pidinfo` fails (the process is gone).
///
/// # Panics
///
/// Never in practice: the buffer's byte size fits an `i32`.
#[must_use]
pub fn fds(pid: i32) -> Option<Vec<libc::proc_fdinfo>> {
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        256
    ];
    let size = i32::try_from(std::mem::size_of_val(fds.as_slice())).unwrap();
    // SAFETY:
    // Operation: `proc_pidinfo(pid, PROC_PIDLISTFDS, 0, buffer, buffersize)` (libproc.h).
    // Contract: `buffer` must be writable for `buffersize` bytes; the kernel copies out at most
    // that many bytes of `struct proc_fdinfo` entries and returns the byte count (0 or less on
    // failure). It keeps no pointer.
    // Evidence: `fds` is a live, initialized `Vec` of 256 entries, exclusively borrowed through
    // the pointer for the call, and `size` is exactly its byte length. DEPENDENCY LEMMA: `libc`'s
    // `proc_fdinfo` matches `<sys/proc_info.h>`.
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size) };
    let bytes = usize::try_from(written).ok().filter(|&n| n > 0)?;
    fds.truncate(bytes / std::mem::size_of::<libc::proc_fdinfo>());
    Some(fds)
}

//! Files: the one atomic replace every writer uses (a uniquely named temp file in the target's
//! directory, an explicit mode, an fsync policy, then rename), and the call std does not offer
//! safely, `flock(LOCK_EX | LOCK_NB)` on an `O_NOFOLLOW` lock file for the tray's single instance,
//! which records the holder's pid (`<pid>\n`, 0.9's format) for `caff status` to read back.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// How durable a write must be before it is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// No fsync: a crash may leave the old contents or the new, never a torn file (fakes, tests).
    Rename,
    /// fsync the file before the rename, so a crash leaves the old contents or all of the new
    /// (std's `sync_all`, `F_FULLFSYNC` on macOS).
    File,
    /// [`Durability::File`], then fsync the directory so the rename itself survives a crash.
    FileAndDir,
}

/// A temp-file name for `target` no other writer uses: `.<name>.<pid>.<n>.tmp` in the same
/// directory (so the rename stays on one volume). The pid separates processes and the counter
/// separates threads and calls, so concurrent writers never unlink each other's temp files.
#[must_use]
pub fn temp_path(target: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(".");
    name.push(target.file_name().unwrap_or("file".as_ref()));
    name.push(format!(".{}.{n}.tmp", std::process::id()));
    target.with_file_name(name)
}

/// Creates `path` (never following or replacing anything already there: `O_CREAT | O_EXCL |
/// O_NOFOLLOW`), writes `data`, lets `prepare` act on the open file (an `fchown`), sets `mode`
/// exactly (whatever the umask), and fsyncs unless `durability` is [`Durability::Rename`]. A
/// failed step unlinks the file.
///
/// # Errors
/// The first failing step's error; `AlreadyExists` when anything is at `path`.
pub fn write_new(
    path: &Path,
    data: &[u8],
    mode: u32,
    durability: Durability,
    prepare: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let written = file
        .write_all(data)
        .and_then(|()| prepare(&file))
        .and_then(|()| file.set_permissions(Permissions::from_mode(mode)))
        .and_then(|()| match durability {
            Durability::Rename => Ok(()),
            Durability::File | Durability::FileAndDir => file.sync_all(),
        });
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// Replaces `target` with `data` atomically: [`write_new`] to a [`temp_path`], then rename over
/// `target` (a symlink at `target` is replaced, not followed). Readers see the old file or the
/// new, never a partial one. The directory must exist.
///
/// # Errors
/// The failing step's error; the temp file is removed.
pub fn atomic_write(
    target: &Path,
    data: &[u8],
    mode: u32,
    durability: Durability,
) -> io::Result<()> {
    atomic_write_with(target, data, mode, durability, |temp, target| {
        fs::rename(temp, target)
    })
}

/// [`atomic_write`] with another way into place, such as a hard link that fails with `EEXIST`
/// instead of replacing a file written meanwhile. `into_place` owns the temp file once it is
/// called successfully (a link must remove it); on its error the temp file is removed.
///
/// # Errors
/// The failing step's error.
pub fn atomic_write_with(
    target: &Path,
    data: &[u8],
    mode: u32,
    durability: Durability,
    into_place: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let temp = temp_path(target);
    write_new(&temp, data, mode, durability, |_| Ok(()))?;
    if let Err(e) = into_place(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    if durability == Durability::FileAndDir {
        sync_dir(target)?;
    }
    Ok(())
}

/// fsyncs the directory holding `path` (`.` for a bare name), so a rename or unlink in it is
/// durable.
///
/// # Errors
/// The open's or the fsync's error.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(dir)?.sync_all()
}

/// Opens or creates `path` (`O_NOFOLLOW`, mode 0600 when created) and takes
/// `flock(LOCK_EX | LOCK_NB)` on it. `Ok(None)` when another open file description holds the
/// lock. The lock lasts while the returned file stays open, and ends with the process.
///
/// # Errors
/// The open's error (`ELOOP` when `path` is a symlink), or flock(2)'s other than `EWOULDBLOCK`.
pub fn lock_exclusive(path: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // SAFETY:
    // Operation: `flock(fd, LOCK_EX | LOCK_NB)` (flock(2)).
    // Contract: `fd` must be an open file descriptor for the duration of the call; the operation
    // must be one of the documented flag combinations. flock touches no Rust memory.
    // Evidence: TYPE FACT: `file` is an owned, open `File` that lives past this statement, so
    // `as_raw_fd()` names an open descriptor during the call. LOCAL FACT: the flags are the
    // documented `LOCK_EX | LOCK_NB`.
    // Postcondition: on 0 this open file description holds the exclusive lock until `file` is
    // closed.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(file));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(e)
    }
}

/// Records this process as the holder of the lock `lock_exclusive` returned: the file becomes
/// `<pid>\n`, 0.9's format, which [`lock_holder`] reads back.
///
/// # Errors
/// ftruncate(2)'s or pwrite(2)'s.
pub fn record_holder(lock: &File) -> io::Result<()> {
    lock.set_len(0)?;
    lock.write_all_at(format!("{}\n", std::process::id()).as_bytes(), 0)
}

/// The pid [`record_holder`] wrote in the lock file at `path`, while some process holds the
/// lock; `None` when the file is missing, unreadable, not a pid, or not locked (the holder is
/// gone and the pid may be reused). It asks with `fcntl(F_GETLK)`, which reports another open
/// file description's `flock` without taking the lock, so a tray starting at that moment never
/// finds the lock taken. The pid is the caller's to check, as it may name another process by the
/// time the caller looks.
#[must_use]
pub fn lock_holder(path: &Path) -> Option<i32> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !locked(&file)? {
        return None;
    }
    let mut buf = [0u8; 16];
    let n = file.read_at(&mut buf, 0).ok()?;
    let text = std::str::from_utf8(&buf[..n]).ok()?.strip_suffix('\n')?;
    text.parse::<i32>().ok().filter(|&pid| pid > 0)
}

/// Whether another open file description holds a lock on `file` (`F_GETLK` for a write lock on
/// the whole file); `None` when the query fails.
fn locked(file: &File) -> Option<bool> {
    // SAFETY:
    // Operation: `MaybeUninit::<libc::flock>::zeroed().assume_init()`.
    // Contract (std): the all-zero bit pattern must be a valid `libc::flock`.
    // Evidence: TYPE FACT: its fields are integers (`off_t`, `pid_t`, `c_short`), for which zero
    // is valid.
    let mut query: libc::flock = unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
    // `l_whence`, `l_start` and `l_len` stay 0: `SEEK_SET` from 0 to the end, the whole file as
    // flock covers it.
    query.l_type = libc::F_WRLCK;
    // SAFETY:
    // Operation: `fcntl(fd, F_GETLK, lock)` (fcntl(2)).
    // Contract: `fd` must be open; `lock` must point to a `struct flock` valid for reads and
    // writes; the kernel replaces it with a conflicting lock or sets `l_type` to `F_UNLCK`.
    // It takes no lock.
    // Evidence: TYPE FACT: `file` is an open `File`, borrowed for the call; LOCAL FACT:
    // `&raw mut query` points to the live, initialized local `query`, exclusively borrowed.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &raw mut query) };
    (rc != -1).then_some(query.l_type != libc::F_UNLCK)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::{
        Durability, atomic_write, atomic_write_with, lock_exclusive, lock_holder, record_holder,
        temp_path, write_new,
    };

    #[test]
    fn temp_names_are_unique_hidden_and_beside_the_target() {
        let a = temp_path(std::path::Path::new("/d/tray.toml"));
        let b = temp_path(std::path::Path::new("/d/tray.toml"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(std::path::Path::new("/d")));
        let name = a.file_name().unwrap().to_str().unwrap();
        let pid = std::process::id();
        assert!(name.starts_with(&format!(".tray.toml.{pid}.")), "{name}");
        assert_eq!(a.extension(), Some("tmp".as_ref()), "{name}");
    }

    #[test]
    fn atomic_write_replaces_with_the_exact_mode_and_leaves_no_temp() {
        let dir = temp("atomic");
        let target = dir.join("f");
        std::fs::write(&target, "old").unwrap();
        for durability in [Durability::Rename, Durability::File, Durability::FileAndDir] {
            atomic_write(&target, b"new", 0o640, durability).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o640);
        }
        // A symlink at the target is replaced, not written through.
        let elsewhere = dir.join("elsewhere");
        std::fs::write(&elsewhere, "keep").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        atomic_write(&link, b"x", 0o600, Durability::Rename).unwrap();
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "keep");
        assert!(
            !std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
    }

    #[test]
    fn a_failed_into_place_removes_the_temp_file() {
        let dir = temp("into-place");
        let target = dir.join("f");
        std::fs::write(&target, "there").unwrap();
        let err = atomic_write_with(&target, b"x", 0o644, Durability::Rename, |temp, target| {
            std::fs::hard_link(temp, target)?;
            std::fs::remove_file(temp)
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "there");
    }

    #[test]
    fn write_new_never_follows_or_replaces() {
        let dir = temp("write-new");
        let path = dir.join("staged");
        std::fs::write(dir.join("real"), "keep").unwrap();
        std::os::unix::fs::symlink(dir.join("real"), &path).unwrap();
        let err = write_new(&path, b"x", 0o755, Durability::File, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(dir.join("real")).unwrap(), "keep");
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("c2-fs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    // One holder at a time, released when the file closes; never through a link.
    #[test]
    fn t8_2_the_lock_is_exclusive_and_refuses_a_symlink() {
        let dir = temp("lock");
        let path = dir.join("tray.lock");
        let first = lock_exclusive(&path).expect("open").expect("first holder");
        assert!(
            lock_exclusive(&path).expect("open").is_none(),
            "second refused"
        );
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(first);
        // A child another test spawns at this moment holds a copy of the fd table, and so of
        // `first`'s open file description, until its exec closes the copy: the lock can stay
        // taken for that long after the close here.
        let give_up = crate::clock::monotonic() + std::time::Duration::from_secs(2);
        while lock_exclusive(&path).expect("open").is_none() {
            assert!(crate::clock::monotonic() < give_up, "free again");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let link = dir.join("link.lock");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        let err = lock_exclusive(&link).expect_err("O_NOFOLLOW");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    }

    // The holder's pid reads back while the lock is held, and not after.
    #[test]
    fn the_lock_records_its_holder() {
        let dir = temp("holder");
        let path = dir.join("tray.lock");
        assert_eq!(lock_holder(&path), None, "no file");
        std::fs::write(&path, "123\n").unwrap();
        assert_eq!(lock_holder(&path), None, "not locked: a stale pid");
        let lock = lock_exclusive(&path).expect("open").expect("holder");
        std::fs::write(&path, "garbage that is longer than a pid\n").unwrap();
        record_holder(&lock).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!(lock_holder(&path), Some(me));
        assert!(
            lock_exclusive(&path).expect("open").is_none(),
            "the probe took no lock and left the holder's in place"
        );
        let link = dir.join("link.lock");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        assert_eq!(lock_holder(&link), None, "never through a link");
        drop(lock);
        let give_up = crate::clock::monotonic() + std::time::Duration::from_secs(2);
        while lock_holder(&path).is_some() {
            assert!(crate::clock::monotonic() < give_up, "released");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

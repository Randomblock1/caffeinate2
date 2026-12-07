//! The durable ownership record (`/var/db/caffeinate2-helper.owned` in PROD, `$D/owned` in DEV):
//! its write, its removal, and what a startup finds in it. Durability is `fsync` of the file and
//! of its directory (std's `sync_all`, which on macOS is the stronger `F_FULLFSYNC`).
//!
//! The record is one line, `set <boot>` or `cleared <boot>`, where `<boot>` is the
//! `kern.bootsessionuuid` of the run that wrote it (`-` when unreadable):
//! - `set` is written before our `SetSleep(true)`: a 1 of ours may be on, or still land, so the
//!   next start must clear it, even after a reboot (`SleepDisabled` persists across one).
//! - `cleared` is stamped over it just before the removal, which only ever follows a confirmed 0.
//!   A record whose removal failed (the daemon then still exits when idle) says so, and a later
//!   start leaves alone a 1 the user typed since.
//!
//! What a startup trusts ([`Record`]) is decided by the stamp: `set` always, from any boot (a
//! crash, then a reboot, leaves a 1 of ours that `SleepDisabled` keeps); `cleared` never; and a
//! record it cannot read or parse (torn by a crash mid-write, or the empty file of an earlier
//! build) as `set`, because the failure that matters most is a Mac left awake in a bag. Such a
//! record is cleared but never arms the explicit sleep, which needs the record to say `set`. The
//! boot id is for the log: whether a `set` record outlived a reboot.
//!
//! A record whose stamp and removal both fail still says `set`: no file can carry more evidence
//! than the file system lets the daemon write.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// What a startup finds at the record's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Record {
    /// No record.
    Absent,
    /// `set`: a 1 of ours may be on. `this_boot` is false only for a record that names another
    /// boot session than this one (the log says so; the startup is the same).
    Set { this_boot: bool },
    /// `cleared`: our last clear was confirmed; only the removal was left.
    Cleared,
    /// Present but unreadable or malformed: trusted as `set` from this boot, without the
    /// explicit sleep.
    Unreadable,
}

impl Record {
    /// Its word in the startup log line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Record::Absent => "absent",
            Record::Set { this_boot: true } => "set",
            Record::Set { this_boot: false } => "set-earlier-boot",
            Record::Cleared => "cleared",
            Record::Unreadable => "unreadable",
        }
    }
}

/// The most of the file a read looks at; a record is under 64 bytes.
const MAX_RECORD: u64 = 256;

/// The record at `path`, as a startup in boot session `boot` reads it (`lstat`, then a read that
/// does not follow a symlink). An unknown `boot` on either side counts as this boot.
#[must_use]
pub(crate) fn found(path: &Path, boot: Option<&str>) -> Record {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Record::Absent,
        Err(_) => return Record::Unreadable,
        Ok(_) => {}
    }
    let mut text = Vec::new();
    let read = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|f| f.take(MAX_RECORD).read_to_end(&mut text));
    if read.is_err() {
        return Record::Unreadable;
    }
    parse(&text, boot)
}

/// The words of a record line.
fn parse(text: &[u8], boot: Option<&str>) -> Record {
    let Some(line) = text
        .strip_suffix(b"\n")
        .and_then(|l| std::str::from_utf8(l).ok())
    else {
        return Record::Unreadable;
    };
    let mut words = line.split(' ');
    let (Some(stamp), Some(written), None) = (words.next(), words.next(), words.next()) else {
        return Record::Unreadable;
    };
    if written.is_empty() {
        return Record::Unreadable;
    }
    match stamp {
        "set" => Record::Set {
            this_boot: written == "-" || boot.is_none_or(|b| b == written),
        },
        "cleared" => Record::Cleared,
        _ => Record::Unreadable,
    }
}

fn line(stamp: &str, boot: Option<&str>) -> String {
    format!("{stamp} {}\n", boot.unwrap_or("-"))
}

/// `WriteRecord`: `set <boot>` through `open(O_WRONLY|O_CREAT|O_TRUNC|O_NOFOLLOW|O_CLOEXEC,
/// 0644)`, `fsync`, `close`, then `fsync` the parent directory. Ok only if every step succeeds;
/// the error is the errno.
pub(super) fn write_record(path: &Path, boot: Option<&str>) -> Result<(), u32> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| code(&e))?;
    file.write_all(line("set", boot).as_bytes())
        .map_err(|e| code(&e))?;
    file.sync_all().map_err(|e| code(&e))?;
    drop(file);
    sync_parent(path)
}

/// `RemoveRecord`: stamp `cleared <boot>` over an existing record (without creating or following
/// one) and `fsync` it, then `unlink` (ENOENT counts as Ok) and `fsync` the parent directory. The
/// result is the removal's: a failed stamp matters only if the removal fails too.
pub(super) fn remove_record(path: &Path, boot: Option<&str>) -> Result<(), u32> {
    let _ = stamp_cleared(path, boot);
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(code(&e)),
    }
    sync_parent(path)
}

fn stamp_cleared(path: &Path, boot: Option<&str>) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    file.write_all(line("cleared", boot).as_bytes())?;
    file.sync_all()
}

fn sync_parent(path: &Path) -> Result<(), u32> {
    caffeinate2_sys::fs::sync_dir(path).map_err(|e| code(&e))
}

/// The errno of an I/O error, for the `error:` log line; 0 when it has none.
pub(super) fn code(e: &io::Error) -> u32 {
    e.raw_os_error()
        .and_then(|c| u32::try_from(c).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use super::{Record, found, parse, remove_record, stamp_cleared, write_record};
    use caffeinate2_sys::paths::record_present;

    const BOOT: Option<&str> = Some("E439776D-C38C-469D-B10C-420E713AA774");

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("c2-record-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    // `set <boot>`, mode 0644, present when lstat succeeds and read back as set in this boot;
    // removal of a missing record is Ok.
    #[test]
    fn sec3_7_write_and_remove() {
        let d = dir("basic");
        let rec = d.join("owned");
        assert!(!record_present(&rec));
        assert_eq!(found(&rec, BOOT), Record::Absent);
        write_record(&rec, BOOT).unwrap();
        assert!(record_present(&rec));
        assert_eq!(
            std::fs::read_to_string(&rec).unwrap(),
            "set E439776D-C38C-469D-B10C-420E713AA774\n"
        );
        let meta = std::fs::metadata(&rec).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o644 & !umask_bits());
        assert_eq!(found(&rec, BOOT), Record::Set { this_boot: true });
        write_record(&rec, BOOT).unwrap();
        remove_record(&rec, BOOT).unwrap();
        assert!(!record_present(&rec));
        remove_record(&rec, BOOT).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    // A removal that cannot unlink still leaves a `cleared` record, which a later start does not
    // trust; a later write makes it `set` again (it truncates).
    #[test]
    fn sec3_7_a_failed_removal_leaves_a_cleared_record() {
        let d = dir("stamp");
        let rec = d.join("owned");
        write_record(&rec, BOOT).unwrap();
        // A read-only directory: the stamp (a write to the file) works, the unlink does not.
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();
        let removed = remove_record(&rec, BOOT);
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        if caffeinate2_sys::user::euid() != 0 {
            assert_eq!(removed, Err(libc::EACCES.cast_unsigned()));
            assert_eq!(found(&rec, BOOT), Record::Cleared);
        }
        write_record(&rec, None).unwrap();
        assert_eq!(std::fs::read_to_string(&rec).unwrap(), "set -\n");
        assert_eq!(found(&rec, BOOT), Record::Set { this_boot: true });
        std::fs::remove_dir_all(&d).unwrap();
    }

    // The words: `set` from this boot, an earlier one, or an unknown one (either side); `cleared`
    // from any boot; anything else is unreadable, trusted as set.
    #[test]
    fn sec3_7_what_a_start_reads() {
        let set = |this_boot| Record::Set { this_boot };
        for (text, boot, want) in [
            (
                &b"set E439776D-C38C-469D-B10C-420E713AA774\n"[..],
                BOOT,
                set(true),
            ),
            (
                b"set 00000000-0000-0000-0000-000000000000\n",
                BOOT,
                set(false),
            ),
            (
                b"set 00000000-0000-0000-0000-000000000000\n",
                None,
                set(true),
            ),
            (b"set -\n", BOOT, set(true)),
            (
                b"cleared 00000000-0000-0000-0000-000000000000\n",
                BOOT,
                Record::Cleared,
            ),
            (b"cleared -\n", None, Record::Cleared),
            (b"", BOOT, Record::Unreadable),
            (b"set\n", BOOT, Record::Unreadable),
            (b"set \n", BOOT, Record::Unreadable),
            (b"set -", BOOT, Record::Unreadable),
            (b"cleared - x\n", BOOT, Record::Unreadable),
            (b"Set -\n", BOOT, Record::Unreadable),
            (b"cle\xffared -\n", BOOT, Record::Unreadable),
        ] {
            assert_eq!(
                parse(text, boot),
                want,
                "{:?}",
                String::from_utf8_lossy(text)
            );
        }
    }

    // O_NOFOLLOW: a symlink at the path is not followed by the write, the stamp or the read; it
    // still counts as present (lstat), unreadable (trusted as set), and removal unlinks the link,
    // not its target.
    #[test]
    fn sec3_7_symlink_is_not_followed() {
        let d = dir("link");
        let target = d.join("target");
        let rec = d.join("owned");
        symlink(&target, &rec).unwrap();
        assert!(record_present(&rec));
        assert_eq!(found(&rec, BOOT), Record::Unreadable);
        assert_eq!(write_record(&rec, BOOT), Err(libc::ELOOP.cast_unsigned()));
        assert!(stamp_cleared(&rec, BOOT).is_err());
        assert!(!target.exists());
        std::fs::write(&target, "cleared -\n").unwrap();
        assert_eq!(found(&rec, BOOT), Record::Unreadable);
        remove_record(&rec, BOOT).unwrap();
        assert!(!record_present(&rec));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "cleared -\n");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn errors_carry_the_errno() {
        let rec = PathBuf::from("/nonexistent-caffeinate2-dir/owned");
        assert_eq!(write_record(&rec, BOOT), Err(libc::ENOENT.cast_unsigned()));
    }

    /// The process umask, read from a file created with mode 0o777.
    fn umask_bits() -> u32 {
        let d = dir("umask");
        let f = d.join("f");
        std::fs::DirBuilder::new().create(&f).unwrap();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        std::fs::remove_dir_all(&d).unwrap();
        0o777 & !mode
    }
}

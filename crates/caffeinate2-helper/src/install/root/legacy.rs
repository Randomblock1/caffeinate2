//! What the 0.9 removal reads, recognised by content as well as path: 0.9.0's ledger
//! (`/var/db/caffeinate2.lock`), its launch daemon plist (the path and label 1.0 reuses, told apart
//! by the program it runs) and the members of its `caffeinate2` group as `dscl -plist` prints them.
//! The formats are 0.9.0's (`src/entirely/lockfile.rs` and `src/entirely/install.rs` on `master`).

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use plist::Value;

use caffeinate2_ipc::plist::Job;

/// 0.9.0's own read limit for its ledger (`MAX_LOCKFILE_BYTES`); it never wrote one larger.
pub(super) const MAX_LEDGER: u64 = 128 * 1024;
/// The most of a plist or of `dscl` output read.
const MAX_PLIST: u64 = 64 * 1024;

/// 0.9.0's ledger, line by line as 0.9.0 parsed it: each line trimmed, then `!disabled` (0.9 owns
/// the current sleep disable), `!generation:<u64>` (its ownership counter, which only 0.9 itself
/// needed), or a holder `<pid>:<sec>:<usec>` with a positive pid and microseconds under a million.
/// Anything else 0.9.0 ignored, and so does this.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Ledger {
    /// A `!disabled` line: 0.9 disabled sleep and had not re-enabled it.
    pub(super) owns: bool,
    /// Holder lines: 0.9 sessions holding the disable when the upgrade stopped 0.9.
    pub(super) holders: usize,
}

impl Ledger {
    pub(super) fn parse(bytes: &[u8]) -> Ledger {
        let mut ledger = Ledger::default();
        let text = String::from_utf8_lossy(bytes);
        for line in text.lines().map(str::trim) {
            if line == "!disabled" {
                ledger.owns = true;
            } else if line.starts_with("!generation:") {
                // 0.9's counter: nothing to act on once 0.9 is stopped.
            } else if holder(line) {
                ledger.holders += 1;
            }
        }
        ledger
    }
}

/// 0.9.0's `ProcessId::from_str`.
fn holder(line: &str) -> bool {
    let mut parts = line.split(':');
    let pid = parts.next().and_then(|p| p.parse::<i32>().ok());
    let sec = parts.next().and_then(|p| p.parse::<u64>().ok());
    let usec = parts.next().and_then(|p| p.parse::<u64>().ok());
    matches!((pid, sec, usec), (Some(pid), Some(_), Some(usec)) if pid > 0 && usec < 1_000_000)
        && parts.next().is_none()
}

/// The ledger at `path`: `Ok(None)` when there is no regular file there (missing, a symlink,
/// which is never followed, or anything else); otherwise read, at most [`MAX_LEDGER`] bytes.
///
/// # Errors
/// A read that failed, or a file over the limit, which 0.9.0 never wrote and whose `!disabled`
/// cannot be ruled out; the caller keeps it and stops.
pub(super) fn read_ledger(path: &Path) -> Result<Option<Ledger>, String> {
    let Some(bytes) = read_regular(path, MAX_LEDGER)? else {
        return Ok(None);
    };
    Ok(Some(Ledger::parse(&bytes)))
}

/// Whether `path` is a regular file, by `open(O_NOFOLLOW)` and `fstat`: never a symlink.
pub(super) fn is_regular(path: &Path) -> bool {
    open_no_follow(path)
        .ok()
        .flatten()
        .and_then(|f| f.metadata().ok())
        .is_some_and(|m| m.file_type().is_file())
}

/// Whether the plist at `plist` is 0.9's: a job that runs the 0.9 binary. 1.0's plist has the same
/// path and label, so only the program tells them apart.
pub(super) fn is_09_plist(plist: &Path, old_binary: &Path) -> bool {
    read_regular(plist, MAX_PLIST)
        .ok()
        .flatten()
        .and_then(|bytes| Job::parse(&bytes))
        .and_then(|job| job.program)
        .is_some_and(|program| program == old_binary)
}

/// What `dscl -plist . -read /Groups/caffeinate2` says about the group's members.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Members {
    /// `GroupMembership`, `GroupMembers` and `NestedGroups` are all missing or empty.
    None,
    /// At least one of them lists someone.
    Some,
    /// The output is not a plist dictionary: nothing can be ruled out.
    Unknown,
}

/// The three member attributes: user names, user GUIDs, and nested groups' GUIDs.
const MEMBER_KEYS: [&str; 3] = [
    "dsAttrTypeStandard:GroupMembership",
    "dsAttrTypeStandard:GroupMembers",
    "dsAttrTypeStandard:NestedGroups",
];

/// [`Members`] of `dscl -plist` output.
pub(super) fn members(dscl: &str) -> Members {
    if dscl.len() as u64 > MAX_PLIST {
        return Members::Unknown;
    }
    let Ok(value) = Value::from_reader_xml(dscl.as_bytes()) else {
        return Members::Unknown;
    };
    let Some(record) = value.as_dictionary() else {
        return Members::Unknown;
    };
    let listed = |v: &Value| match v {
        Value::Array(a) => a
            .iter()
            .any(|e| e.as_string().is_none_or(|s| !s.trim().is_empty())),
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    };
    if MEMBER_KEYS.iter().filter_map(|k| record.get(k)).any(listed) {
        Members::Some
    } else {
        Members::None
    }
}

fn open_no_follow(path: &Path) -> Result<Option<std::fs::File>, String> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        // ELOOP: a symlink, which is not 0.9's.
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// The bytes of the regular file at `path`, at most `max`; `Ok(None)` when it is not one.
fn read_regular(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = open_no_follow(path)? else {
        return Ok(None);
    };
    let fail = |e: io::Error| format!("cannot read {}: {e}", path.display());
    if !file.metadata().map_err(fail)?.file_type().is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).map_err(fail)?;
    if bytes.len() as u64 > max {
        return Err(format!(
            "cannot read {}: it is over {} KiB; check it and remove it by hand",
            path.display(),
            max / 1024
        ));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::{Ledger, Members, members};

    // 0.9.0's ledger as it wrote it: the marker first, then the generation, then holders.
    #[test]
    fn ledgers_as_0_9_0_wrote_them() {
        assert_eq!(
            Ledger::parse(b"!disabled\n!generation:7\n4242:1733400000:123456\n977:1733400100:0\n"),
            Ledger {
                owns: true,
                holders: 2,
            }
        );
        // Released: the marker cleared, the generation kept.
        assert_eq!(
            Ledger::parse(b"!generation:7\n"),
            Ledger {
                owns: false,
                holders: 0,
            }
        );
        assert_eq!(Ledger::parse(b""), Ledger::default());
        // 0.9.0 trimmed each line (`line.trim() == "!disabled"`), padding included.
        for owned in [
            &b"!disabled"[..],
            b"  !disabled  \n",
            b"\t!disabled\r\n",
            b"x\n!disabled",
        ] {
            assert!(Ledger::parse(owned).owns, "{owned:?}");
        }
        for not in [
            &b"disabled\n"[..],
            b"!disabled!\n",
            b"!DISABLED\n",
            b"# !disabled\n",
        ] {
            assert!(!Ledger::parse(not).owns, "{not:?}");
        }
        // Holders as 0.9.0's `ProcessId` parsed them.
        for (line, ok) in [
            ("1:0:0", true),
            ("0:1:1", false),
            ("-5:1:1", false),
            ("5:1:1000000", false),
            ("5:1", false),
            ("5:1:1:1", false),
            ("5:x:1", false),
        ] {
            assert_eq!(
                Ledger::parse(line.as_bytes()).holders,
                usize::from(ok),
                "{line}"
            );
        }
        // Padding written by 0.9.0's in-place overwrite, and bytes that are not UTF-8.
        assert!(Ledger::parse(b"!disabled\n            \n\xff\xfe\n").owns);
    }

    /// `dscl -plist . -read /Groups/caffeinate2` for the group 0.9.0 made with `dseditgroup -o
    /// create caffeinate2`, with `extra` keys added.
    fn group(extra: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>dsAttrTypeNative:record_daemon_version</key>\n\t<array>\n\t\t<string>10070000</string>\n\t</array>\n\t<key>dsAttrTypeStandard:AppleMetaNodeLocation</key>\n\t<array>\n\t\t<string>/Local/Default</string>\n\t</array>\n\t<key>dsAttrTypeStandard:GeneratedUID</key>\n\t<array>\n\t\t<string>3C1A9E77-12D4-4B39-9E1F-0D27A6C94F11</string>\n\t</array>{extra}\n\t<key>dsAttrTypeStandard:PrimaryGroupID</key>\n\t<array>\n\t\t<string>502</string>\n\t</array>\n\t<key>dsAttrTypeStandard:RealName</key>\n\t<array>\n\t\t<string>caffeinate2</string>\n\t</array>\n\t<key>dsAttrTypeStandard:RecordName</key>\n\t<array>\n\t\t<string>caffeinate2</string>\n\t</array>\n\t<key>dsAttrTypeStandard:RecordType</key>\n\t<array>\n\t\t<string>dsRecTypeStandard:Groups</string>\n\t</array>\n</dict>\n</plist>\n"
        )
    }

    fn key(name: &str, values: &[&str]) -> String {
        let strings: String = values
            .iter()
            .flat_map(|v| ["\n\t\t<string>", v, "</string>"])
            .collect();
        format!("\n\t<key>dsAttrTypeStandard:{name}</key>\n\t<array>{strings}\n\t</array>")
    }

    // Any of the three member attributes with a value keeps the group; all missing or empty is no
    // members; output that is not a plist rules nothing out.
    #[test]
    fn group_members_in_all_three_attributes() {
        assert_eq!(members(&group("")), Members::None);
        assert_eq!(members(&group(&key("GroupMembership", &[]))), Members::None);
        for name in ["GroupMembership", "GroupMembers", "NestedGroups"] {
            assert_eq!(
                members(&group(&key(
                    name,
                    &["ABCDEFAB-CDEF-ABCD-EFAB-CDEF00000050"]
                ))),
                Members::Some,
                "{name}"
            );
        }
        // A user's name in GroupMembership alone (dseditgroup -o edit -a someone).
        assert_eq!(
            members(&group(&key("GroupMembership", &["someone"]))),
            Members::Some
        );
        assert_eq!(members("GroupMembership: someone\n"), Members::Unknown);
        assert_eq!(members(""), Members::Unknown);
        assert_eq!(
            members("<plist version=\"1.0\"><array/></plist>"),
            Members::Unknown
        );
    }
}

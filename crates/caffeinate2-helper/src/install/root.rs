//! The root steps: `install` (I3-I9, with the removal of 0.9 as I6) and `uninstall` (U2-U5, with
//! the same removal after U2). Files are handled directly, on the paths of a [`Layout`]; tools, the
//! setting, the new daemon's greeting, time and output go through a [`Host`], which is [`Real`] for
//! the PROD instance run as root and a recording fake in tests.
//!
//! Install. Every step is idempotent, so a re-run after a crash at any point completes it.
//! - I1: refuse unless root; children get a cleared environment and a fixed `PATH`.
//! - I2: read the running executable: the helper copies itself, after [`read_source`] checked it
//!   is a regular file (not followed through a symlink), at most 64 MiB, and Mach-O.
//! - I3: the tools and daemons directories, and every directory above them, are real directories
//!   that only root owns and writes (the tools one is made 0755 if missing, whatever the umask, so
//!   a non-root `caff helper uninstall` can still see the installed binary).
//! - I4: stage the binary and the plist under fresh unique dot-names beside their targets, each
//!   written, given to root, given its mode and then synced; a staged file is removed on every
//!   path that does not commit it, and ones a crashed run left are swept first.
//! - I5: bootout the old job and wait up to 10 s for it to go.
//! - I6: remove 0.9 (a-d below).
//! - I7: rename the staged files into place and sync both directories.
//! - I8: `launchctl enable` the job (undoing an earlier `disable`), then `bootstrap` it.
//! - I9: the new helper greets as this instance with this build and answers a status, within
//!   [`VERIFY`], which outlasts one launchd restart throttle.
//! - A failure after I5 rolls back before it is said ([`roll_back`]): a new job I8 may have loaded
//!   is stopped, U3 clears a disable no helper is left to clear, and the job installed before is
//!   bootstrapped again while its files are still in place (a failure before I7).
//!
//! Uninstall:
//! - U1: refuse unless root.
//! - U2: bootout and wait, as I5. U2a then removes 0.9 (a-d), whose daemon does not restore sleep
//!   on SIGTERM.
//! - U3: a record still on disk means the daemon did not clear: clear the setting with read-back,
//!   then unlink the record. A failed clear keeps the record and exits 1. A record that says
//!   `cleared` (the daemon's clear was confirmed, its removal failed) is only unlinked: a 1 now is
//!   the user's.
//! - U4: unlink the plist, the binary and a leftover socket.
//! - U5: say `Removed caffeinate2-helper.`
//!
//! The 0.9 removal, each step acting only on what it finds, after the shared label's job was
//! stopped (0.9's daemon is `KeepAlive` and does not restore sleep on SIGTERM, so it must be gone
//! before the setting is touched). 1.0's binary, socket and record have names of their own, so
//! only the plist is shared, and it is told apart by the program it runs ([`legacy`]):
//! - a: the 0.9 ledger, a regular file read without following a link and at most 128 KiB: if a
//!   line is `!disabled` (trimmed, as 0.9.0 read it), clear the setting with read-back; then
//!   unlink it. A clear that fails keeps the ledger and stops; without the line the setting is
//!   never touched, so a user's own `pmset disablesleep 1` stays.
//! - b: the 0.9 binary, if it is a regular file.
//! - c: the 0.9 socket, if it is a socket.
//! - d: the `caffeinate2` group, when a-c found 0.9 in this run and `GroupMembership`,
//!   `GroupMembers` and `NestedGroups` are all empty.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, fchown, lchown,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon::{Record, short_build};
use caffeinate2_ipc::client::ClientError;
use caffeinate2_ipc::plist::THROTTLE_INTERVAL;
use caffeinate2_ipc::proto::{BUILD_ID, Greeting};
use caffeinate2_sys::fs::{self as sys_fs, Durability};
use caffeinate2_sys::paths::{Instance, InstanceKind};
use libcaff::IoReturn;

mod legacy;
#[cfg(test)]
mod tests;

/// I5: how often `launchctl print` asks whether the old job is gone, and for how long.
const STOP_POLL: Duration = Duration::from_millis(100);
const STOP_WAIT: Duration = Duration::from_secs(10);
/// `SetSleep(false)` with read-back, as the daemon does it: up to 10 reads 100 ms apart.
const READBACKS: u32 = 10;
const READBACK_GAP: Duration = Duration::from_millis(100);

/// I9: how long the new helper has to greet and answer: launchd's restart throttle plus 5 s, so
/// a helper that crashed on its first start is retried within the check.
pub(super) const VERIFY: Duration = Duration::from_secs(THROTTLE_INTERVAL.as_secs() + 5);
/// I2: the most the installer reads as its source. A release helper is under 2 MiB.
const MAX_SOURCE: u64 = 64 * 1024 * 1024;
/// I2: the first four bytes of a thin 64-bit Mach-O (`MH_MAGIC_64`, little-endian) or a universal
/// binary (`FAT_MAGIC`, `FAT_MAGIC_64`, big-endian).
const MACH_O: [[u8; 4]; 3] = [
    [0xcf, 0xfa, 0xed, 0xfe],
    [0xca, 0xfe, 0xba, 0xbe],
    [0xca, 0xfe, 0xba, 0xbf],
];

/// U3 and step a: a clear that did not take.
const CLEAR_FAILED: &str = "could not re-enable sleep; run: sudo pmset -a disablesleep 0";
/// I8, when `launchctl` fails.
const LOGIN_ITEMS_HINT: &str = "If caffeinate2-helper is switched off in System Settings → General → Login Items & Extensions, switch it on and run this again.";
/// The 0.9 group step d deletes.
const GROUP: &str = "caffeinate2";

/// Every path one install or uninstall touches, from the PROD instance. The 0.9 leftovers sit
/// beside 1.0's: a binary named after the label, `caffeinate2.sock` beside the socket and
/// `caffeinate2.lock` beside the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Layout {
    label: &'static str,
    plist: PathBuf,
    binary: PathBuf,
    socket: PathBuf,
    record: PathBuf,
    /// `/Library/PrivilegedHelperTools`, made if missing (I3).
    tools_dir: PathBuf,
    /// `/Library/LaunchDaemons`, which must exist (I3).
    daemons_dir: PathBuf,
    old_binary: PathBuf,
    old_socket: PathBuf,
    old_lock: PathBuf,
}

impl Layout {
    /// `None` for the DEV instance, or when a path is not absolute or has no file name.
    pub(super) fn of(inst: &Instance) -> Option<Layout> {
        let InstanceKind::Prod {
            label,
            plist,
            binary,
        } = &inst.kind
        else {
            return None;
        };
        let paths = [plist, binary, &inst.socket, &inst.record];
        if !paths
            .iter()
            .all(|p| p.is_absolute() && p.file_name().is_some())
        {
            return None;
        }
        let dir = |p: &Path| p.parent().map(Path::to_path_buf);
        let tools_dir = dir(binary)?;
        Some(Layout {
            label,
            plist: plist.clone(),
            binary: binary.clone(),
            socket: inst.socket.clone(),
            record: inst.record.clone(),
            daemons_dir: dir(plist)?,
            old_binary: tools_dir.join(label),
            old_socket: dir(&inst.socket)?.join("caffeinate2.sock"),
            old_lock: dir(&inst.record)?.join("caffeinate2.lock"),
            tools_dir,
        })
    }

    fn job(&self) -> String {
        format!("system/{}", self.label)
    }
}

/// Who owns what the installer makes and checks: root:wheel in PROD, the test's own ids in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Owner {
    uid: u32,
    gid: u32,
}

impl Owner {
    pub(super) const ROOT: Owner = Owner { uid: 0, gid: 0 };
}

/// The external tools, by absolute path (I1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Launchctl,
    Dscl,
    Dseditgroup,
}

impl Tool {
    const fn path(self) -> &'static str {
        match self {
            Tool::Launchctl => "/bin/launchctl",
            Tool::Dscl => "/usr/bin/dscl",
            Tool::Dseditgroup => "/usr/sbin/dseditgroup",
        }
    }
}

/// A tool's end: its status (-1 when it could not be started) and its text, which is stdout for
/// `dscl` and stderr for the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ran {
    status: i32,
    text: String,
}

/// What the steps reach besides the files of their [`Layout`].
pub(super) trait Host {
    fn tool(&mut self, tool: Tool, args: &[&OsStr]) -> Ran;
    fn read_setting(&mut self) -> Result<bool, IoReturn>;
    /// One write, without read-back.
    fn write_setting(&mut self, disabled: bool) -> Result<(), IoReturn>;
    /// The greeting of the helper just bootstrapped, checked to be `inst`'s, and its answer to a
    /// status request, within [`VERIFY`] (I9).
    fn greeting(&mut self, inst: &Instance) -> Result<Greeting, ClientError>;
    fn pause(&mut self, d: Duration);
    /// A monotonic clock.
    fn now(&mut self) -> Duration;
    /// A line for stdout.
    fn say(&mut self, line: &str);
    /// A line for stderr. Under the admin dialog the last one is what the tray shows.
    fn warn(&mut self, line: &str);
}

/// `S install` as root, after I1 and I2: 0 installed, 1 not.
pub(super) fn install(
    inst: &Instance,
    lay: &Layout,
    bytes: &[u8],
    owner: Owner,
    host: &mut impl Host,
) -> u8 {
    let Some(plist) = caffeinate2_ipc::plist::plist(inst) else {
        return 1;
    };
    // I3: both directories, and all above them, are root's alone.
    for (dir, make) in [(&lay.tools_dir, true), (&lay.daemons_dir, false)] {
        if let Err(why) = secure_dir(dir, make, owner) {
            host.warn(&format!("refusing to install: {why}"));
            return 1;
        }
    }
    // I4: stage both files; `staged` removes them on every return that does not commit them.
    for target in [&lay.binary, &lay.plist] {
        sweep_staged(target);
    }
    let mut staged = Staged::default();
    for (target, data, mode) in [
        (&lay.binary, bytes, 0o755),
        (&lay.plist, plist.as_bytes(), 0o644),
    ] {
        match stage(target, data, mode, owner) {
            Ok(path) => staged.files.push((path, target.clone())),
            Err((path, e)) => {
                host.warn(&format!("cannot write {}: {e}", path.display()));
                return 1;
            }
        }
    }
    // Read before I7 replaces it: the 0.9 plist has the same path and label.
    let label_09 = legacy::is_09_plist(&lay.plist, &lay.old_binary);
    // I5: stop the old job.
    if !stop(lay, host) {
        host.warn(&format!(
            "the old helper did not stop; run: sudo launchctl bootout {}",
            lay.job()
        ));
        return 1;
    }
    // From here no helper runs until I8: a failure puts back what it can before it is said.
    let Err(failed) = switch(inst, lay, label_09, staged, host) else {
        return 0;
    };
    let last = roll_back(lay, &failed, host);
    for line in &failed.lines {
        host.warn(line);
    }
    if let Some(line) = last {
        host.warn(&line);
    }
    1
}

/// How far a failed install got after I5, and what it says (last, after [`roll_back`]).
#[derive(Debug, Default)]
struct Failed {
    lines: Vec<String>,
    /// I7 put the new plist in place: the old job cannot be restarted.
    committed: bool,
    /// I8 got as far as `bootstrap`, so the new job may be loaded.
    loaded: bool,
}

impl Failed {
    fn said(lines: Vec<String>, committed: bool, loaded: bool) -> Failed {
        Failed {
            lines,
            committed,
            loaded,
        }
    }
}

/// I6-I9 with the old job stopped.
fn switch(
    inst: &Instance,
    lay: &Layout,
    label_09: bool,
    mut staged: Staged,
    host: &mut impl Host,
) -> Result<(), Failed> {
    // The binary being installed is this one, so the build it must greet with is ours.
    let build = BUILD_ID;
    // I6: remove 0.9. It says its own failure.
    remove_09(lay, label_09, host).map_err(|_| Failed::default())?;
    // I7: commit the staged files.
    if let Err((to, e)) = staged.commit() {
        let line = format!("cannot install {}: {e}", to.display());
        return Err(Failed::said(vec![line], false, false));
    }
    for dir in [&lay.tools_dir, &lay.daemons_dir] {
        if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
            let line = format!("cannot sync {}: {e}", dir.display());
            return Err(Failed::said(vec![line], true, false));
        }
    }
    // I8: enable and load the new job.
    let job = lay.job();
    let enable = [OsStr::new("enable"), OsStr::new(&job)];
    let bootstrap = [
        OsStr::new("bootstrap"),
        OsStr::new("system"),
        lay.plist.as_os_str(),
    ];
    for args in [&enable[..], &bootstrap[..]] {
        let ran = host.tool(Tool::Launchctl, args);
        if ran.status != 0 {
            let text = ran.text.trim_end();
            let lines = [text, LOGIN_ITEMS_HINT]
                .into_iter()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect();
            return Err(Failed::said(lines, true, args == &bootstrap[..]));
        }
    }
    // I9: the new helper answers with this build.
    let line = match host.greeting(inst) {
        Ok(g) if g.build == build => {
            host.say(&format!(
                "Installed caffeinate2-helper {} (build {}).",
                g.version,
                short_build(build)
            ));
            return Ok(());
        }
        Ok(g) => format!(
            "the new helper reports build {}, not {}",
            short_build(&g.build),
            short_build(build)
        ),
        Err(e) => format!("the new helper did not answer ({})", describe(&e)),
    };
    Err(Failed::said(vec![line], true, true))
}

/// After an install that failed with the old job stopped. Nothing may be left disabling sleep
/// with no helper to clear it: a disable the stopped helper could not clear (or a crashed one
/// left) is ours to clear here, as U3. So a new job I8 may have loaded is stopped first (it would
/// otherwise own the record), then U3 runs, then the job that was installed before is
/// bootstrapped again if its plist and binary are still in place (the failure came before I7),
/// so the Mac keeps its helper. Progress goes to stdout; the line to show last, if any, is
/// returned: the stderr line the admin dialog shows is the last one.
fn roll_back(lay: &Layout, failed: &Failed, host: &mut impl Host) -> Option<String> {
    if failed.loaded && !stop(lay, host) {
        return Some(format!(
            "the new helper did not stop; run: sudo launchctl bootout {}",
            lay.job()
        ));
    }
    if let Err(line) = release_record(lay, host) {
        return Some(line);
    }
    if failed.committed {
        host.say("No caffeinate2 helper is running now.");
        return None;
    }
    let binary = if legacy::is_09_plist(&lay.plist, &lay.old_binary) {
        &lay.old_binary
    } else {
        &lay.binary
    };
    if !(legacy::is_regular(&lay.plist) && legacy::is_regular(binary)) {
        return None;
    }
    let ran = host.tool(
        Tool::Launchctl,
        &[
            OsStr::new("bootstrap"),
            OsStr::new("system"),
            lay.plist.as_os_str(),
        ],
    );
    if ran.status == 0 {
        host.say("Restarted the helper that was installed before.");
    } else {
        host.say(&format!(
            "Could not restart the helper that was installed before: {}",
            ran.text.trim_end()
        ));
    }
    None
}

/// `uninstall` as root, after U1: 0 removed, 1 not. A 0.9 install under the shared label is removed
/// too, after U2 stopped its job: a 0.9 daemon does not restore sleep on SIGTERM, so without this a
/// disable it owned would outlive it with nothing to clear it.
pub(super) fn uninstall(lay: &Layout, host: &mut impl Host) -> u8 {
    // Read before U4 unlinks it.
    let label_09 = legacy::is_09_plist(&lay.plist, &lay.old_binary);
    // U2: stop the job, then U2a: remove 0.9.
    if !stop(lay, host) {
        host.warn(&format!(
            "the helper did not stop; run: sudo launchctl bootout {}",
            lay.job()
        ));
        return 1;
    }
    if let Err(code) = remove_09(lay, label_09, host) {
        return code;
    }
    if let Err(line) = release_record(lay, host) {
        host.warn(&line);
        return 1;
    }
    // U4: the job's files.
    for path in [&lay.plist, &lay.binary] {
        if let Err(code) = unlink(path, host) {
            return code;
        }
    }
    if is_socket(&lay.socket)
        && let Err(code) = unlink(&lay.socket, host)
    {
        return code;
    }
    // U5: report.
    host.say("Removed caffeinate2-helper.");
    0
}

/// U3: the daemon did not clear (it crashed, was switched off, or failed): clear the setting with
/// read-back, then unlink the record. The record is evidence and stays when the clear fails. One
/// that says `cleared` is only unlinked; one that cannot be read is trusted, as the daemon trusts
/// it (`daemon::record`).
///
/// # Errors
/// The line to say: the clear or the unlink failed.
fn release_record(lay: &Layout, host: &mut impl Host) -> Result<(), String> {
    match crate::daemon::found(&lay.record, None) {
        Record::Absent => return Ok(()),
        Record::Cleared => {}
        Record::Set { .. } | Record::Unreadable => {
            if host.read_setting() != Ok(false) && !clear(host) {
                return Err(CLEAR_FAILED.to_owned());
            }
        }
    }
    match fs::remove_file(&lay.record) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(format!("cannot remove {}: {e}", lay.record.display()))
        }
        _ => Ok(()),
    }
}

/// I3: `dir` must be a real directory (not a symlink) owned by `owner.uid` that only its owner
/// can write, and so must every directory above it, owned by root or `owner.uid` (both root in
/// PROD): whoever can write an ancestor can swap the directory for one of their own. With
/// `make`, a missing `dir` is made, given to `owner` and set to exactly 0755, so a `umask 077` run
/// cannot leave it unreadable to the non-root client that looks for the installed binary.
///
/// The error names the directory at fault.
fn secure_dir(dir: &Path, make: bool, owner: Owner) -> Result<(), String> {
    let named = |p: &Path, why: &str| format!("{} {why}", p.display());
    // Top-down, so each directory is judged only once its parent is known to be safe.
    let mut above: Vec<&Path> = dir.ancestors().skip(1).collect();
    above.reverse();
    for ancestor in above {
        let meta = fs::symlink_metadata(ancestor)
            .map_err(|e| named(ancestor, &format!("is unreadable: {e}")))?;
        if !meta.file_type().is_dir() {
            return Err(named(ancestor, "is not a directory"));
        }
        if meta.uid() != 0 && meta.uid() != owner.uid {
            return Err(named(ancestor, "is not owned by root"));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(named(ancestor, "can be written by others than root"));
        }
    }
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound && make => {
            // Made 0700 and opened up only after the chown: it is never writable or searchable by
            // anyone but root while it is not yet root's.
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|e| named(dir, &format!("cannot be made: {e}")))?;
            lchown(dir, Some(owner.uid), Some(owner.gid))
                .map_err(|e| named(dir, &format!("cannot be given to root: {e}")))?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
                .map_err(|e| named(dir, &format!("cannot be made 0755: {e}")))?;
            fs::symlink_metadata(dir).map_err(|e| named(dir, &format!("is unreadable: {e}")))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(named(dir, "is missing")),
        Err(e) => return Err(named(dir, &format!("is unreadable: {e}"))),
    };
    if !meta.file_type().is_dir() {
        Err(named(dir, "is not a directory"))
    } else if meta.uid() != owner.uid {
        Err(named(dir, "is not owned by root"))
    } else if meta.mode() & 0o022 != 0 {
        Err(named(dir, "can be written by others than root"))
    } else {
        Ok(())
    }
}

/// I2: the install source at `path`, read as root: opened without following a symlink and without
/// blocking on a FIFO, a regular file of at most [`MAX_SOURCE`] bytes (also when it grows while
/// read) that starts as a Mach-O. The helper reads its own executable, so this keeps the installer
/// from being turned into a root file copier by a swapped path, not from trusting the content.
///
/// # Errors
/// Why the file was refused.
pub(super) fn read_source(path: &Path) -> Result<Vec<u8>, String> {
    let refuse = |why: String| format!("refusing to install from {}: {why}", path.display());
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| refuse(format!("cannot open it without following links: {e}")))?;
    let meta = file.metadata().map_err(|e| refuse(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(refuse("not a regular file".to_owned()));
    }
    if meta.len() > MAX_SOURCE {
        return Err(refuse(format!("over {MAX_SOURCE} bytes")));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SOURCE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| refuse(e.to_string()))?;
    if bytes.len() as u64 > MAX_SOURCE {
        return Err(refuse(format!("grew past {MAX_SOURCE} bytes while read")));
    }
    if !MACH_O.iter().any(|magic| bytes.starts_with(magic)) {
        return Err(refuse("not a Mach-O executable".to_owned()));
    }
    Ok(bytes)
}

/// The staged files of one install, each with its target, removed when dropped unless committed:
/// every early return of [`install`] cleans up after itself.
#[derive(Debug, Default)]
struct Staged {
    files: Vec<(PathBuf, PathBuf)>,
}

impl Staged {
    /// I7: renames each staged file over its target. A failure leaves the rest staged, for `drop`
    /// to remove.
    fn commit(&mut self) -> Result<(), (PathBuf, io::Error)> {
        while let Some((from, to)) = self.files.first().cloned() {
            fs::rename(&from, &to).map_err(|e| (to.clone(), e))?;
            self.files.remove(0);
        }
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        for (path, _) in &self.files {
            let _ = fs::remove_file(path);
        }
    }
}

/// I4: a new file beside `target` under a unique name ([`sys_fs::temp_path`]; created `O_EXCL |
/// O_NOFOLLOW`, so nothing already there is followed or reused) holding `data`, then given to
/// `owner`, then set to exactly `mode` (never setuid or setgid), then synced, so the bytes, owner
/// and mode the rename publishes are all on disk. A failed step removes the file.
///
/// # Errors
/// The staged path and the failing step's error.
fn stage(
    target: &Path,
    data: &[u8],
    mode: u32,
    owner: Owner,
) -> Result<PathBuf, (PathBuf, io::Error)> {
    let path = sys_fs::temp_path(target);
    sys_fs::write_new(&path, data, mode & 0o777, Durability::File, |file| {
        fchown(file, Some(owner.uid), Some(owner.gid))
    })
    .map(|()| path.clone())
    .map_err(|e| (path, e))
}

/// I4: removes what earlier runs staged for `target` and did not commit (they crashed between
/// staging and I7): regular files and symlinks named `.<name>.<pid>.<n>.tmp`, or `.<name>.new` as
/// before. Only root writes in the directory (I3), so nothing else has these names. Errors are
/// ignored: a file that stays is only clutter.
fn sweep_staged(target: &Path) {
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return;
    };
    let mut prefix = OsString::from(".");
    prefix.push(name);
    prefix.push(".");
    let prefix = prefix.as_encoded_bytes().to_vec();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        let bytes = file.as_encoded_bytes();
        let ours = bytes.strip_prefix(prefix.as_slice()).is_some_and(|rest| {
            rest == b"new"
                || rest.strip_suffix(b".tmp").is_some_and(|mid| {
                    mid.split(|&b| b == b'.').count() == 2
                        && mid
                            .split(|&b| b == b'.')
                            .all(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
                })
        });
        let plain = entry
            .file_type()
            .is_ok_and(|t| t.is_file() || t.is_symlink());
        if ours && plain {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// I5 and U2: `bootout` ("not loaded" is fine), then `print` every 100 ms until it fails, for up
/// to 10 s. A `print` that could not be started does not count as gone.
fn stop(lay: &Layout, host: &mut impl Host) -> bool {
    let job = lay.job();
    host.tool(Tool::Launchctl, &[OsStr::new("bootout"), OsStr::new(&job)]);
    let start = host.now();
    loop {
        if host
            .tool(Tool::Launchctl, &[OsStr::new("print"), OsStr::new(&job)])
            .status
            > 0
        {
            return true;
        }
        if host.now().saturating_sub(start) >= STOP_WAIT {
            return false;
        }
        host.pause(STOP_POLL);
    }
}

/// `SetSleep(false)` with read-back: a refused write, or no read showing it, is a failure.
fn clear(host: &mut impl Host) -> bool {
    if host.write_setting(false).is_err() {
        return false;
    }
    for i in 0..READBACKS {
        if i > 0 {
            host.pause(READBACK_GAP);
        }
        if host.read_setting() == Ok(false) {
            return true;
        }
    }
    false
}

/// A piece of 0.9 the removal found, in the order of the line it prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
    Label,
    Binary,
    Socket,
    Ledger,
    Group,
}

impl Item {
    const fn name(self) -> &'static str {
        match self {
            Item::Label => "label",
            Item::Binary => "binary",
            Item::Socket => "socket",
            Item::Ledger => "ledger",
            Item::Group => "group caffeinate2",
        }
    }
}

/// `Removed caffeinate2 0.9 helper (label, binary, socket, ledger, group caffeinate2).` with only
/// what was found.
fn removed_line(found: &BTreeSet<Item>) -> Option<String> {
    let names: Vec<&str> = found.iter().map(|i| i.name()).collect();
    (!names.is_empty()).then(|| format!("Removed caffeinate2 0.9 helper ({}).", names.join(", ")))
}

/// I6, the one-time removal of 0.9. Each step acts only on what it finds, so a machine without 0.9,
/// or with half of it, is fine, and a second run does nothing.
fn remove_09(lay: &Layout, label: bool, host: &mut impl Host) -> Result<(), u8> {
    let mut found = BTreeSet::new();
    if label {
        found.insert(Item::Label);
    }
    // a: a 0.9 hold active during the upgrade ends here. The job is stopped (I5, U2), so nothing
    // sets the setting again after the clear.
    let ledger = match legacy::read_ledger(&lay.old_lock) {
        Ok(ledger) => ledger,
        Err(why) => {
            host.warn(&why);
            return Err(1);
        }
    };
    let mut ended = None;
    if let Some(ledger) = ledger {
        // An unreadable setting counts as on: the ledger says 0.9 disabled sleep. Without the
        // marker the setting is never touched: a 1 there is the user's own.
        if ledger.owns && host.read_setting() != Ok(false) && !clear(host) {
            host.warn(CLEAR_FAILED);
            return Err(1);
        }
        unlink(&lay.old_lock, host)?;
        found.insert(Item::Ledger);
        if ledger.owns && ledger.holders > 0 {
            ended = Some(format!(
                "Ended {} caffeinate2 0.9 hold(s); sleep is back on.",
                ledger.holders
            ));
        }
    }
    // b: the 0.9 binary, only a regular file.
    if legacy::is_regular(&lay.old_binary) {
        unlink(&lay.old_binary, host)?;
        found.insert(Item::Binary);
    }
    // c: the 0.9 socket, only a socket.
    if is_socket(&lay.old_socket) {
        unlink(&lay.old_socket, host)?;
        found.insert(Item::Socket);
    }
    // d: only with evidence of 0.9 from this run, so a group of that name the user made is not
    // deleted on an ordinary reinstall; and only with no member of any kind.
    let mut kept = None;
    let mut delete_failed = None;
    if found.iter().any(|&i| i != Item::Label) {
        let record = format!("/Groups/{GROUP}");
        let read = host.tool(
            Tool::Dscl,
            &[
                OsStr::new("-plist"),
                OsStr::new("."),
                OsStr::new("-read"),
                OsStr::new(&record),
            ],
        );
        if read.status == 0 {
            match legacy::members(&read.text) {
                legacy::Members::Some => {
                    kept = Some(format!("left group {GROUP} in place (it has members)"));
                }
                legacy::Members::Unknown => {
                    kept = Some(format!(
                        "left group {GROUP} in place (cannot read its members)"
                    ));
                }
                legacy::Members::None => {
                    let delete = host.tool(
                        Tool::Dseditgroup,
                        &[OsStr::new("-o"), OsStr::new("delete"), OsStr::new(GROUP)],
                    );
                    if delete.status == 0 {
                        found.insert(Item::Group);
                    } else {
                        delete_failed = Some(format!(
                            "left group {GROUP} in place (dseditgroup failed: {})",
                            delete.text.trim()
                        ));
                    }
                }
            }
        }
    }
    if let Some(line) = removed_line(&found) {
        host.say(&line);
    }
    if let Some(line) = ended {
        host.say(&line);
    }
    if let Some(line) = kept {
        host.say(&line);
    }
    if let Some(line) = delete_failed {
        host.warn(&line);
    }
    Ok(())
}

fn is_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

/// `unlink`; a missing file is fine, any other failure is said and ends the run with 1.
fn unlink(path: &Path, host: &mut impl Host) -> Result<(), u8> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            host.warn(&format!("cannot remove {}: {e}", path.display()));
            Err(1)
        }
    }
}

fn describe(e: &ClientError) -> String {
    match e {
        ClientError::NotInstalled | ClientError::NotRunning => {
            "nothing listens on its socket".to_owned()
        }
        ClientError::NotAdmin => "it refused root".to_owned(),
        ClientError::Incompatible { proto } => {
            format!("not this helper's greeting, protocol {proto}")
        }
        ClientError::Timeout => format!("no answer within {} s", VERIFY.as_secs()),
        ClientError::Refused { code, name } => format!("ERR {code} {name}"),
        ClientError::Io(text) => text.clone(),
    }
}

/// The real tools, setting, socket and clock, used only by [`super::run`] as root on the PROD
/// instance.
#[derive(Debug, Clone, Copy)]
pub(super) struct Real;

impl Host for Real {
    fn tool(&mut self, tool: Tool, args: &[&OsStr]) -> Ran {
        use caffeinate2_sys::install::{Env, Output, run};
        // I1: a cleared environment with this PATH.
        const ENV: &[&str] = &["PATH=/usr/bin:/bin:/usr/sbin:/sbin"];
        let mut command = vec![OsStr::new(tool.path())];
        command.extend_from_slice(args);
        let (stdout, stderr) = match tool {
            Tool::Dscl => (Output::Capture, Output::Null),
            Tool::Launchctl | Tool::Dseditgroup => (Output::Null, Output::Capture),
        };
        match run(&command, Env::Only(ENV), stdout, stderr) {
            Ok(done) => Ran {
                status: done.status,
                text: String::from_utf8_lossy(&done.output).into_owned(),
            },
            Err(e) => Ran {
                status: -1,
                text: format!("{}: {e}", tool.path()),
            },
        }
    }

    fn read_setting(&mut self) -> Result<bool, IoReturn> {
        libcaff::sleep_disabled().map_err(|e| e.code().unwrap_or(IoReturn::ERROR))
    }

    fn write_setting(&mut self, disabled: bool) -> Result<(), IoReturn> {
        caffeinate2_sys::spi::set_sleep_disabled(disabled)
    }

    fn greeting(&mut self, inst: &Instance) -> Result<Greeting, ClientError> {
        caffeinate2_ipc::client::check(inst, VERIFY)
    }

    fn pause(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn now(&mut self) -> Duration {
        caffeinate2_sys::clock::monotonic()
    }

    fn say(&mut self, line: &str) {
        let _ = caffeinate2_sys::log::write_stdout(format!("{line}\n").as_bytes());
    }

    fn warn(&mut self, line: &str) {
        caffeinate2_sys::log::write_stderr(format!("{line}\n").as_bytes());
    }
}

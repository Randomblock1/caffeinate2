//! `caffeinate2_core::login_item`: the menu bar app's LaunchAgent: the plist (label, path, keys,
//! written and read with the `plist` crate, atomic write), `launchctl bootstrap`/`bootout`, and the on/off/broken status. Shared
//! by `caff menu-bar`, the tray's "Start at Login" and its 0.9 migration, and `caff status`
//! (`menu_bar.login_item`).
//!
//! Inside `caffeinate2.app` the tray registers the app itself with `SMAppService` instead, which
//! no other process can query; the app records what it last saw in an [`AppRecord`] for `caff`.
//!
//! Where the plist lives and whether launchd is told is a [`LoginItem`] value: PROD bins take
//! [`LoginItem::prod`], DEV bins [`LoginItem::dev`], tests a temp directory and a fake launchctl. `launchctl` is spawned with `POSIX_SPAWN_CLOEXEC_DEFAULT` and only fds 0-2
//! passed.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};

use caffeinate2_ipc::plist::Job;
use caffeinate2_sys::fs::{self as sys_fs, Durability};
use caffeinate2_sys::install::{Env, Output, run};
use caffeinate2_sys::paths::Selection;

/// The launch agent's label.
pub const LABEL: &str = "com.randomblock1.caffeinate2.tray";

/// One login item: its plist path and how launchd is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginItem {
    /// `<dir>/com.randomblock1.caffeinate2.tray.plist`; PROD `~/Library/LaunchAgents/…`.
    pub plist: PathBuf,
    /// The `launchctl` that [`on`] and [`off`] run (PROD `/bin/launchctl`, a test's fake). `None`
    /// in DEV: the plist is written or removed and launchd is never told.
    pub launchctl: Option<PathBuf>,
    /// The uid of the `gui/<uid>` domain.
    pub uid: u32,
}

impl LoginItem {
    /// The login item of `selection`: PROD's under `home`, or DEV's under `$D`.
    #[must_use]
    pub fn of(selection: &Selection, home: &Path, uid: u32) -> LoginItem {
        match selection {
            Selection::Prod => LoginItem::prod(home, uid),
            Selection::Dev(dir) => LoginItem::dev(dir, uid),
        }
    }

    /// The menu bar app's launch agent in `~/Library/LaunchAgents`, registered with the real
    /// `launchctl` in the `gui/<uid>` domain.
    #[must_use]
    pub fn prod(home: &Path, uid: u32) -> LoginItem {
        LoginItem {
            plist: home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
            launchctl: Some(PathBuf::from("/bin/launchctl")),
            uid,
        }
    }

    /// DEV's login item: `$D/LaunchAgents/com.randomblock1.caffeinate2.tray.plist`,
    /// with no launchctl, so a DEV `caff menu-bar enable` never registers anything with launchd.
    #[must_use]
    pub fn dev(dir: &Path, uid: u32) -> LoginItem {
        LoginItem {
            plist: dir.join("LaunchAgents").join(format!("{LABEL}.plist")),
            launchctl: None,
            uid,
        }
    }
}

/// What `caff menu-bar status` prints and `caff status` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The plist exists and its program is an executable file.
    On,
    /// No plist.
    Off,
    /// The plist exists but its program is missing or not executable: `broken: {program} is
    /// missing`.
    Broken {
        /// The plist's `ProgramArguments[0]`, or the plist itself when that cannot be read.
        program: PathBuf,
    },
}

/// Why a login-item operation failed.
#[derive(Debug)]
pub enum LoginItemError {
    /// `caffeinate2-tray` is not next to the running executable, or not executable (`caff` then
    /// says "cannot find caffeinate2-tray next to caff").
    TrayMissing(PathBuf),
    /// Writing, renaming or removing the plist failed.
    Io(io::Error),
    /// `launchctl` failed (exit status, last stderr line), and for `on` the label is not loaded
    /// either.
    Launchctl {
        /// Its exit status, or -1 when it could not be spawned.
        status: i32,
        /// Its last line on stderr.
        message: String,
    },
}

/// The `{error}` of `caff: {error}`.
impl fmt::Display for LoginItemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoginItemError::TrayMissing(path) => {
                write!(f, "cannot find caffeinate2-tray at {}", path.display())
            }
            LoginItemError::Io(e) => write!(f, "{e}"),
            LoginItemError::Launchctl { status, message } if message.is_empty() => {
                write!(f, "launchctl exited with status {status}")
            }
            LoginItemError::Launchctl { message, .. } => write!(f, "launchctl: {message}"),
        }
    }
}

/// Where the login item points: `dirname(current_exe())` with symlinks **not** resolved, plus
/// `/caffeinate2-tray`.
///
/// # Errors
/// [`LoginItemError::TrayMissing`] with that path when it is missing or not executable.
pub fn tray_program() -> Result<PathBuf, LoginItemError> {
    let exe = std::env::current_exe().map_err(LoginItemError::Io)?;
    tray_next_to(&exe)
}

/// The tray beside `exe`. A relative `exe` (a program started as `./caff`) is made absolute
/// against the working directory, still without resolving symlinks, since launchd needs an
/// absolute path.
fn tray_next_to(exe: &Path) -> Result<PathBuf, LoginItemError> {
    let exe = std::path::absolute(exe).map_err(LoginItemError::Io)?;
    let tray = exe
        .parent()
        .unwrap_or(Path::new("/"))
        .join("caffeinate2-tray");
    if executable(&tray) {
        Ok(tray)
    } else {
        Err(LoginItemError::TrayMissing(tray))
    }
}

/// A file (following symlinks: Homebrew's `bin/` links into the Cellar) with an execute bit.
fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The plist's exact text for `program`, written by the `plist` crate, which escapes the path
/// (keys: `ProgramArguments = [program]`, `RunAtLoad`, `KeepAlive = { SuccessfulExit = false }`,
/// `LimitLoadToSessionType = Aqua`, `ProcessType = Interactive`). Golden bytes in
/// `tests/golden/plists/`.
#[must_use]
pub fn plist_text(program: &Path) -> String {
    let mut keep_alive = Dictionary::new();
    keep_alive.insert("SuccessfulExit".to_owned(), Value::Boolean(false));
    let mut job = Dictionary::new();
    job.insert("Label".to_owned(), Value::String(LABEL.to_owned()));
    job.insert(
        "ProgramArguments".to_owned(),
        Value::Array(vec![Value::String(program.to_string_lossy().into_owned())]),
    );
    job.insert("RunAtLoad".to_owned(), Value::Boolean(true));
    job.insert("KeepAlive".to_owned(), Value::Dictionary(keep_alive));
    job.insert(
        "LimitLoadToSessionType".to_owned(),
        Value::String("Aqua".to_owned()),
    );
    job.insert(
        "ProcessType".to_owned(),
        Value::String("Interactive".to_owned()),
    );
    caffeinate2_ipc::plist::xml(&Value::Dictionary(job))
}

/// The most of a login-item plist [`program_of`] reads: ours is under 1 KiB.
const MAX_PLIST: u64 = 64 * 1024;

/// The program of the plist at `plist` (`Program`, else `ProgramArguments[0]`): ours, or 0.9's
/// `com.randomblock1.caffeinate2-tray.plist` for the migration. `None` when the file is missing,
/// over 64 KiB, not a plist, or names no program.
#[must_use]
pub fn program_of(plist: &Path) -> Option<PathBuf> {
    let mut bytes = Vec::new();
    fs::File::open(plist)
        .ok()?
        .take(MAX_PLIST + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PLIST {
        return None;
    }
    Job::parse(&bytes)?.program
}

/// On, off or broken, as `caff menu-bar status` prints it. The tray's checkbox is "the plist
/// exists", that is `!= State::Off`.
#[must_use]
pub fn state(item: &LoginItem) -> State {
    if fs::symlink_metadata(&item.plist).is_err() {
        return State::Off;
    }
    match program_of(&item.plist) {
        Some(program) if executable(&program) => State::On,
        Some(program) => State::Broken { program },
        None => State::Broken {
            program: item.plist.clone(),
        },
    }
}

/// Writes the plist for `program` atomically (temp file in the same directory, then rename; the
/// directory is created if missing) and does not tell launchd. The tray's "Start at Login" on, and
/// the first step of [`on`].
///
/// # Errors
/// The I/O error of the write or rename.
pub fn write(item: &LoginItem, program: &Path) -> io::Result<()> {
    publish(item, program, |temp, plist| fs::rename(temp, plist))
}

/// [`write`], but only if there is no plist yet: the temp file is hard-linked into place, which
/// fails with `EEXIST` instead of replacing a plist written meanwhile (by `caff menu-bar enable` or
/// the tray's checkbox). Only the tray's 0.9 migration calls it.
///
/// # Errors
/// `AlreadyExists` when a plist (or anything else) is already at the path; otherwise the I/O
/// error of the write or link.
pub fn write_new(item: &LoginItem, program: &Path) -> io::Result<()> {
    publish(item, program, |temp, plist| {
        fs::hard_link(temp, plist)?;
        let _ = fs::remove_file(temp);
        Ok(())
    })
}

fn publish(
    item: &LoginItem,
    program: &Path,
    into_place: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let dir = item.plist.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    // An exact 0644: a permissive umask must not leave the agent writable by others.
    sys_fs::atomic_write_with(
        &item.plist,
        plist_text(program).as_bytes(),
        0o644,
        Durability::File,
        into_place,
    )
}

/// Removes the plist and does not tell launchd; a missing plist is success. The tray's "Start at
/// Login" off.
///
/// # Errors
/// Any I/O error but `NotFound`.
pub fn remove(item: &LoginItem) -> io::Result<()> {
    match fs::remove_file(&item.plist) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// `caff menu-bar enable`: [`write`], then `launchctl enable gui/<uid>/<label>` (undoing an earlier
/// `disable`, which would make the bootstrap fail), then `launchctl bootstrap gui/<uid> <plist>`;
/// if that fails but `launchctl print gui/<uid>/<label>` succeeds, it was already loaded. When the
/// plist named another program before and the job is loaded, the job is booted out first, so
/// launchd runs the new program rather than keeping the old definition until the next login (a
/// tray launchd started from the old path quits, and the bootstrap starts the new one). With no
/// `launchctl` (DEV) only the plist is written.
///
/// # Errors
/// `Io` from the write, or `Launchctl` when the old job would not go or the bootstrap failed and
/// the label is not loaded.
pub fn on(item: &LoginItem, program: &Path) -> Result<(), LoginItemError> {
    let before = program_of(&item.plist);
    write(item, program).map_err(|e| in_plist(item, &e))?;
    let Some(launchctl) = &item.launchctl else {
        return Ok(());
    };
    let domain = format!("gui/{}", item.uid);
    let service = format!("{domain}/{LABEL}");
    // A failure shows again as the bootstrap's.
    let _ = launch(launchctl, &[OsStr::new("enable"), OsStr::new(&service)]);
    if before.is_some_and(|b| b != program) && loaded(launchctl, item) {
        let bootout = launch(launchctl, &[OsStr::new("bootout"), OsStr::new(&service)]);
        if bootout.is_err() && loaded(launchctl, item) {
            return bootout;
        }
    }
    let bootstrap = launch(
        launchctl,
        &[
            OsStr::new("bootstrap"),
            OsStr::new(&domain),
            item.plist.as_os_str(),
        ],
    );
    if bootstrap.is_ok() || loaded(launchctl, item) {
        return Ok(());
    }
    bootstrap
}

/// Rewrites a [`State::Broken`] login item for `program` (the tray found next to the running
/// one), without telling launchd: the agent's old program is gone, so no running tray is that
/// job, and launchd reads the repaired plist at the next login. Whether it rewrote anything.
///
/// # Errors
/// The I/O error of the write.
pub fn repair(item: &LoginItem, program: &Path) -> io::Result<bool> {
    if !matches!(state(item), State::Broken { .. }) {
        return Ok(false);
    }
    write(item, program).map(|()| true)
}

/// `caff menu-bar disable`: `launchctl bootout gui/<uid>/<label>` ("not loaded" is ignored; this
/// quits a tray launchd started), then [`remove`]. With no `launchctl` (DEV) only the plist is
/// removed.
///
/// # Errors
/// `Launchctl` when bootout failed other than "not loaded", or `Io` from the removal.
pub fn off(item: &LoginItem) -> Result<(), LoginItemError> {
    if let Some(launchctl) = &item.launchctl {
        let service = format!("gui/{}/{LABEL}", item.uid);
        let bootout = launch(launchctl, &[OsStr::new("bootout"), OsStr::new(&service)]);
        // A failed bootout of a label that is not loaded is "not loaded": launchctl's codes for
        // it vary, so `print` decides.
        if bootout.is_err() && loaded(launchctl, item) {
            return bootout;
        }
    }
    remove(item).map_err(|e| in_plist(item, &e))
}

/// `caff menu-bar start` through launchd: `launchctl kickstart gui/<uid>/<label>` when the job is
/// loaded, or `launchctl bootstrap` of a plist that is [`State::On`] but not loaded (its
/// `RunAtLoad` starts it). Whether launchd was asked to start it: `false` with no `launchctl`
/// (DEV) or no working plist, where the caller starts the tray itself.
///
/// # Errors
/// `Launchctl` when the kickstart or the bootstrap failed.
pub fn kickstart(item: &LoginItem) -> Result<bool, LoginItemError> {
    let Some(launchctl) = &item.launchctl else {
        return Ok(false);
    };
    let domain = format!("gui/{}", item.uid);
    let service = format!("{domain}/{LABEL}");
    if loaded(launchctl, item) {
        launch(launchctl, &[OsStr::new("kickstart"), OsStr::new(&service)])?;
        return Ok(true);
    }
    if state(item) != State::On {
        return Ok(false);
    }
    let bootstrap = launch(
        launchctl,
        &[
            OsStr::new("bootstrap"),
            OsStr::new(&domain),
            item.plist.as_os_str(),
        ],
    );
    match bootstrap {
        Err(_) if loaded(launchctl, item) => Ok(true),
        other => other.map(|()| true),
    }
}

/// `launchctl print gui/<uid>/<label>` succeeds.
fn loaded(launchctl: &Path, item: &LoginItem) -> bool {
    let service = format!("gui/{}/{LABEL}", item.uid);
    launch(launchctl, &[OsStr::new("print"), OsStr::new(&service)]).is_ok()
}

fn launch(launchctl: &Path, args: &[&OsStr]) -> Result<(), LoginItemError> {
    let mut command = vec![launchctl.as_os_str()];
    command.extend_from_slice(args);
    match run(&command, Env::Inherit, Output::Null, Output::Capture) {
        Ok(done) if done.status == 0 => Ok(()),
        Ok(done) => Err(LoginItemError::Launchctl {
            status: done.status,
            message: String::from_utf8_lossy(&done.output)
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .to_owned(),
        }),
        Err(e) => Err(LoginItemError::Launchctl {
            status: -1,
            message: format!("{}: {e}", launchctl.display()),
        }),
    }
}

/// `e` with the plist's path in its text, for `caff: {error}`.
fn in_plist(item: &LoginItem, e: &io::Error) -> LoginItemError {
    LoginItemError::Io(io::Error::new(
        e.kind(),
        format!("{}: {e}", item.plist.display()),
    ))
}

/// The menu bar app's own login item, as `caffeinate2.app` last saw it: `login-item.json` in the
/// user's directory (`UserPaths::login_app`). `SMAppService` answers only the app it belongs to,
/// so `caff menu-bar status` and `caff status` read this record instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRecord {
    /// The app bundle that registered itself.
    pub app: PathBuf,
    /// Registered with `SMAppService.mainApp`, allowed or not.
    pub registered: bool,
    /// Registered, but switched off (or not yet allowed) in System Settings.
    pub needs_approval: bool,
}

impl AppRecord {
    /// It starts the menu bar app at login.
    #[must_use]
    pub const fn starts(&self) -> bool {
        self.registered && !self.needs_approval
    }

    /// The line `caff` prints for it: who registered the login item, and how.
    #[must_use]
    pub fn by(&self) -> String {
        let name = self
            .app
            .file_name()
            .map_or_else(|| "caffeinate2.app".into(), |n| n.to_string_lossy());
        format!("registered by {name} (SMAppService)")
    }
}

/// The record at `path`, when it is there, parses, and names an app bundle that still exists; a
/// record of an app since deleted says nothing.
#[must_use]
pub fn read_app_record(path: &Path) -> Option<AppRecord> {
    let text = fs::read(path).ok()?;
    let record: AppRecord = serde_json::from_slice(&text).ok()?;
    record.app.is_dir().then_some(record)
}

/// Writes the record atomically (the directory is created if missing).
///
/// # Errors
/// The I/O error of the write or rename.
pub fn write_app_record(path: &Path, record: &AppRecord) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut json = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    json.push(b'\n');
    sys_fs::atomic_write(path, &json, 0o644, Durability::Rename)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    use super::{
        LABEL, LoginItem, LoginItemError, State, kickstart, off, on, plist_text, program_of,
        remove, repair, state, tray_next_to, write, write_new,
    };

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("c2-login-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }

        fn exe(&self, rel: &str, mode: u32) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            p
        }

        /// A fake `launchctl` that logs its arguments and runs `body` (a `case "$1"`).
        fn launchctl(&self, body: &str) -> PathBuf {
            let p = self.0.join("launchctl");
            let log = self.0.join("log");
            fs::write(
                &p,
                format!(
                    "#!/bin/sh\necho \"$@\" >> '{}'\ncase \"$1\" in\n{body}\nesac\nexit 0\n",
                    log.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        fn log(&self) -> Vec<String> {
            fs::read_to_string(self.0.join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn item(&self, launchctl: Option<PathBuf>) -> LoginItem {
            LoginItem {
                plist: self.0.join("LaunchAgents").join(format!("{LABEL}.plist")),
                launchctl,
                uid: 501,
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn golden(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/plists")
            .join(name);
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    // The label, the program, and the keys, exact bytes; the path XML-escaped.
    #[test]
    fn sec2_8_plist_golden_bytes() {
        assert_eq!(
            plist_text(Path::new("/opt/homebrew/bin/caffeinate2-tray")),
            golden("tray.plist")
        );
        assert_eq!(
            plist_text(Path::new("/Users/a b/<&>\"'/caffeinate2-tray")),
            golden("tray-escaped.plist")
        );
    }

    // The tray is dirname(current_exe()) with symlinks not resolved, plus /caffeinate2-tray;
    // missing or not executable is `TrayMissing`.
    #[test]
    fn sec2_8_tray_next_to_the_unresolved_exe() {
        let d = Dir::new("tray");
        let cellar_caff = d.exe("Cellar/bin/caff", 0o755);
        let cellar_tray = d.exe("Cellar/bin/caffeinate2-tray", 0o755);
        fs::create_dir_all(d.0.join("bin")).unwrap();
        symlink(&cellar_caff, d.0.join("bin/caff")).unwrap();
        symlink(&cellar_tray, d.0.join("bin/caffeinate2-tray")).unwrap();
        assert_eq!(
            tray_next_to(&d.0.join("bin/caff")).unwrap(),
            d.0.join("bin/caffeinate2-tray")
        );

        let lone = d.exe("lone/caff", 0o755);
        let Err(LoginItemError::TrayMissing(p)) = tray_next_to(&lone) else {
            panic!("a missing tray was found");
        };
        assert_eq!(p, d.0.join("lone/caffeinate2-tray"));

        let plain = d.exe("plain/caff", 0o755);
        d.exe("plain/caffeinate2-tray", 0o644);
        assert!(matches!(
            tray_next_to(&plain),
            Err(LoginItemError::TrayMissing(_))
        ));
    }

    // `program_of` reads ours and a 0.9 plist (as 0.9.0 wrote it, through the plist crate's
    // serializer: `KeepAlive` a bool, no `ProcessType`), and says `None` for a missing file, one
    // that is not a plist, or one without a program.
    #[test]
    fn program_of_ours_and_0_9s() {
        let d = Dir::new("program");
        let ours = d.0.join("ours.plist");
        let odd = Path::new("/Users/a b/<&>\"'/caffeinate2-tray");
        fs::write(&ours, plist_text(odd)).unwrap();
        assert_eq!(program_of(&ours).as_deref(), Some(odd));

        let old = d.0.join("old.plist");
        fs::write(&old, OLD_TRAY_PLIST).unwrap();
        assert_eq!(
            program_of(&old),
            Some(PathBuf::from("/Users/x/.cargo/bin/caffeinate2-tray"))
        );

        for text in [
            "<plist version=\"1.0\"><dict><key>Label</key><string>x</string></dict></plist>",
            "<plist version=\"1.0\"><dict><key>ProgramArguments</key><array></array></dict></plist>",
            "not a plist",
        ] {
            fs::write(d.0.join("bad.plist"), text).unwrap();
            assert_eq!(program_of(&d.0.join("bad.plist")), None, "{text}");
        }
        fs::write(d.0.join("big.plist"), " ".repeat(65 * 1024)).unwrap();
        assert_eq!(program_of(&d.0.join("big.plist")), None);
        assert_eq!(program_of(&d.0.join("missing.plist")), None);
    }

    /// 0.9.0's `tray_launch_agent_plist` output for a cargo-installed tray (master's
    /// `src/entirely/install.rs`).
    const OLD_TRAY_PLIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>com.randomblock1.caffeinate2-tray</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>/Users/x/.cargo/bin/caffeinate2-tray</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>KeepAlive</key>\n\t<false/>\n</dict>\n</plist>";

    // `status`: off without a plist, on when its program is executable, broken with the program (or
    // the plist, when unreadable) otherwise.
    #[test]
    fn sec2_8_state() {
        let d = Dir::new("state");
        let item = d.item(None);
        assert_eq!(state(&item), State::Off);
        let tray = d.exe("bin/caffeinate2-tray", 0o755);
        write(&item, &tray).unwrap();
        assert_eq!(state(&item), State::On);
        fs::remove_file(&tray).unwrap();
        assert_eq!(state(&item), State::Broken { program: tray });
        fs::write(&item.plist, "not a plist").unwrap();
        assert_eq!(
            state(&item),
            State::Broken {
                program: item.plist.clone()
            }
        );
    }

    // Write makes the directory, leaves no temp file, gives 0644 whatever the umask, replaces an
    // existing plist; remove of a missing plist is fine.
    #[test]
    fn write_and_remove() {
        let d = Dir::new("write");
        let item = d.item(None);
        let tray = Path::new("/opt/homebrew/bin/caffeinate2-tray");
        write(&item, Path::new("/elsewhere/caffeinate2-tray")).unwrap();
        write(&item, tray).unwrap();
        assert_eq!(fs::read_to_string(&item.plist).unwrap(), plist_text(tray));
        assert_eq!(
            fs::metadata(&item.plist).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let entries: Vec<_> = fs::read_dir(item.plist.parent().unwrap())
            .unwrap()
            .collect();
        assert_eq!(entries.len(), 1);
        remove(&item).unwrap();
        assert!(!item.plist.exists());
        remove(&item).unwrap();
    }

    // The migration's write never replaces a plist, even one written between its check and its
    // write (`caff menu-bar enable`); otherwise it is `write`'s file, and no temp file is left either
    // way.
    #[test]
    fn write_new_only_where_there_is_no_plist() {
        let d = Dir::new("write-new");
        let item = d.item(None);
        let tray = Path::new("/opt/homebrew/bin/caffeinate2-tray");
        write_new(&item, tray).unwrap();
        assert_eq!(fs::read_to_string(&item.plist).unwrap(), plist_text(tray));
        assert_eq!(
            fs::metadata(&item.plist).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let elsewhere = Path::new("/elsewhere/caffeinate2-tray");
        let again = write_new(&item, elsewhere).unwrap_err();
        assert_eq!(again.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&item.plist).unwrap(), plist_text(tray));
        let entries: Vec<_> = fs::read_dir(item.plist.parent().unwrap())
            .unwrap()
            .collect();
        assert_eq!(entries.len(), 1);
        // A dangling symlink is a plist too (`state` is not Off).
        remove(&item).unwrap();
        symlink("/nonexistent", &item.plist).unwrap();
        let link = write_new(&item, tray).unwrap_err();
        assert_eq!(link.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(fs::symlink_metadata(&item.plist).unwrap().is_symlink());
    }

    // Debug builds: with no launchctl, on and off only write and remove the file.
    #[test]
    fn sec2_8_debug_login_item_touches_only_the_file() {
        let d = Dir::new("debug");
        let item = LoginItem::dev(&d.0, 501);
        assert_eq!(item.launchctl, None);
        assert_eq!(
            item.plist,
            d.0.join("LaunchAgents/com.randomblock1.caffeinate2.tray.plist")
        );
        let tray = d.exe("bin/caffeinate2-tray", 0o755);
        on(&item, &tray).unwrap();
        assert_eq!(state(&item), State::On);
        off(&item).unwrap();
        assert_eq!(state(&item), State::Off);
    }

    // `on`: enable, then bootstrap gui/<uid> <plist>; a failed bootstrap of a label that is
    // already loaded is success; otherwise launchctl's status and last stderr line.
    #[test]
    fn sec2_8_on_bootstraps() {
        let d = Dir::new("on");
        let tray = d.exe("bin/caffeinate2-tray", 0o755);
        let item = d.item(Some(d.launchctl("")));
        on(&item, &tray).unwrap();
        assert_eq!(
            d.log(),
            [
                format!("enable gui/501/{LABEL}"),
                format!("bootstrap gui/501 {}", item.plist.display())
            ]
        );
        assert_eq!(state(&item), State::On);

        let d = Dir::new("on-loaded");
        let item = d.item(Some(d.launchctl(
            "bootstrap) echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5;;",
        )));
        on(&item, &tray).unwrap();
        assert_eq!(
            d.log(),
            [
                format!("enable gui/501/{LABEL}"),
                format!("bootstrap gui/501 {}", item.plist.display()),
                format!("print gui/501/{LABEL}")
            ]
        );

        let d = Dir::new("on-fail");
        let item = d.item(Some(d.launchctl(
            "bootstrap) echo 'first' >&2; echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5;;\nprint) exit 113;;",
        )));
        let Err(e) = on(&item, &tray) else {
            panic!("on succeeded");
        };
        assert!(matches!(
            &e,
            LoginItemError::Launchctl { status: 5, message } if message == "Bootstrap failed: 5: Input/output error"
        ));
        assert_eq!(
            e.to_string(),
            "launchctl: Bootstrap failed: 5: Input/output error"
        );
    }

    // `on` over a loaded agent for another program boots it out and bootstraps the new plist, so
    // launchd runs the new path now; for the same program, or when not loaded, there is no
    // bootout. A bootout that fails while the job stays loaded is the error.
    #[test]
    fn sec2_8_on_reloads_a_changed_program() {
        let d = Dir::new("on-moved");
        let old = d.exe("old/caffeinate2-tray", 0o755);
        let new = d.exe("new/caffeinate2-tray", 0o755);
        let item = d.item(Some(d.launchctl("")));
        write(&item, &old).unwrap();
        on(&item, &new).unwrap();
        assert_eq!(
            d.log(),
            [
                format!("enable gui/501/{LABEL}"),
                format!("print gui/501/{LABEL}"),
                format!("bootout gui/501/{LABEL}"),
                format!("bootstrap gui/501 {}", item.plist.display()),
            ]
        );
        assert_eq!(program_of(&item.plist), Some(new.clone()));

        let d = Dir::new("on-same");
        let item = d.item(Some(d.launchctl(
            "bootstrap) echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5;;",
        )));
        write(&item, &new).unwrap();
        on(&item, &new).unwrap();
        assert!(
            !d.log().iter().any(|l| l.starts_with("bootout")),
            "{:?}",
            d.log()
        );

        let d = Dir::new("on-unloaded");
        let item = d.item(Some(d.launchctl("print) exit 113;;")));
        write(&item, &old).unwrap();
        on(&item, &new).unwrap();
        assert_eq!(
            d.log(),
            [
                format!("enable gui/501/{LABEL}"),
                format!("print gui/501/{LABEL}"),
                format!("bootstrap gui/501 {}", item.plist.display()),
            ]
        );

        let d = Dir::new("on-stuck");
        let item = d.item(Some(d.launchctl(
            "bootout) echo 'Boot-out failed: 1: Operation not permitted' >&2; exit 1;;",
        )));
        write(&item, &old).unwrap();
        assert!(matches!(
            on(&item, &new),
            Err(LoginItemError::Launchctl { status: 1, .. })
        ));
        assert!(!d.log().iter().any(|l| l.starts_with("bootstrap")));
    }

    // `repair` rewrites only a broken login item, for the given program, and never runs
    // launchctl.
    #[test]
    fn repair_only_a_broken_login_item() {
        let d = Dir::new("repair");
        let item = d.item(Some(d.launchctl("")));
        let tray = d.exe("bin/caffeinate2-tray", 0o755);
        assert!(!repair(&item, &tray).unwrap(), "off stays off");
        assert_eq!(state(&item), State::Off);
        let elsewhere = d.exe("elsewhere/caffeinate2-tray", 0o755);
        write(&item, &elsewhere).unwrap();
        assert!(!repair(&item, &tray).unwrap(), "on is kept, even elsewhere");
        assert_eq!(program_of(&item.plist), Some(elsewhere.clone()));
        fs::remove_file(&elsewhere).unwrap();
        assert!(repair(&item, &tray).unwrap());
        assert_eq!(state(&item), State::On);
        assert_eq!(program_of(&item.plist), Some(tray));
        assert_eq!(d.log(), Vec::<String>::new());
    }

    // `kickstart`: a loaded job is kickstarted; a working plist that is not loaded is
    // bootstrapped; no plist, or no launchctl (DEV), leaves the start to the caller.
    #[test]
    fn kickstart_starts_through_launchd_when_it_can() {
        let tray = Path::new("/bin/sh");
        let d = Dir::new("kick-loaded");
        let item = d.item(Some(d.launchctl("")));
        assert!(kickstart(&item).unwrap());
        assert_eq!(
            d.log(),
            [
                format!("print gui/501/{LABEL}"),
                format!("kickstart gui/501/{LABEL}")
            ]
        );

        let d = Dir::new("kick-unloaded");
        let item = d.item(Some(d.launchctl("print) exit 113;;")));
        write(&item, tray).unwrap();
        assert!(kickstart(&item).unwrap());
        assert_eq!(
            d.log(),
            [
                format!("print gui/501/{LABEL}"),
                format!("bootstrap gui/501 {}", item.plist.display())
            ]
        );

        let d = Dir::new("kick-none");
        let item = d.item(Some(d.launchctl("print) exit 113;;")));
        assert!(!kickstart(&item).unwrap());
        assert_eq!(d.log(), [format!("print gui/501/{LABEL}")]);

        let d = Dir::new("kick-dev");
        let item = d.item(None);
        write(&item, tray).unwrap();
        assert!(!kickstart(&item).unwrap());

        let d = Dir::new("kick-fail");
        let item = d.item(Some(
            d.launchctl("kickstart) echo 'Could not kickstart service' >&2; exit 5;;"),
        ));
        assert!(matches!(
            kickstart(&item),
            Err(LoginItemError::Launchctl { status: 5, .. })
        ));
    }

    // `off`: bootout gui/<uid>/<label>, "not loaded" ignored, then the plist goes; a bootout that
    // fails while the label stays loaded is an error and keeps the plist.
    #[test]
    fn sec2_8_off_boots_out() {
        let tray = Path::new("/bin/sh");
        let d = Dir::new("off");
        let item = d.item(Some(d.launchctl("")));
        write(&item, tray).unwrap();
        off(&item).unwrap();
        assert_eq!(d.log(), [format!("bootout gui/501/{LABEL}")]);
        assert_eq!(state(&item), State::Off);

        let d = Dir::new("off-notloaded");
        let item = d.item(Some(d.launchctl(
            "bootout) echo 'Boot-out failed: 3: No such process' >&2; exit 3;;\nprint) exit 113;;",
        )));
        write(&item, tray).unwrap();
        off(&item).unwrap();
        assert_eq!(state(&item), State::Off);

        let d = Dir::new("off-stuck");
        let item = d.item(Some(d.launchctl(
            "bootout) echo 'Boot-out failed: 1: Operation not permitted' >&2; exit 1;;",
        )));
        write(&item, tray).unwrap();
        assert!(matches!(
            off(&item),
            Err(LoginItemError::Launchctl { status: 1, .. })
        ));
        assert_eq!(state(&item), State::On);
    }

    #[test]
    fn errors_name_what_failed() {
        let d = Dir::new("errors");
        fs::write(d.0.join("LaunchAgents"), "a file where the directory goes").unwrap();
        let item = d.item(None);
        let e = on(&item, Path::new("/bin/sh")).unwrap_err();
        assert!(matches!(e, LoginItemError::Io(_)));
        assert!(
            e.to_string()
                .starts_with(&format!("{}: ", item.plist.display())),
            "{e}"
        );

        let d = Dir::new("errors-spawn");
        let missing = d.0.join("no-launchctl");
        let e = on(&d.item(Some(missing.clone())), Path::new("/bin/sh")).unwrap_err();
        assert!(
            matches!(e, LoginItemError::Launchctl { status: -1, .. }),
            "{e:?}"
        );
        assert!(
            e.to_string()
                .starts_with(&format!("launchctl: {}: ", missing.display())),
            "{e}"
        );
    }
}

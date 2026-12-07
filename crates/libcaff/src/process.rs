//! Process and app-bundle facts for attribution: `ProcessInfo::of` (`proc_pidinfo`, `proc_pidpath`)
//! and `AppBundle::containing` (outermost `.app`, `CFBundleIdentifier`).

use std::ffi::c_char;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use objc2_core_foundation::{CFBundle, CFURL};

use crate::sys;

/// Facts about a running process, for attributing assertions.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    /// The pid asked about.
    pub pid: i32,
    /// Parent pid (`PROC_PIDTBSDINFO`, or `PROC_PIDT_SHORTBSDINFO` for other users' processes).
    pub ppid: i32,
    /// Effective uid (same sources).
    pub uid: u32,
    /// Full process name when readable (`PROC_PIDTBSDINFO.pbi_name`, own-uid processes only),
    /// else the ≤16-byte `pbsi_comm`.
    pub name: String,
    /// Executable path (`proc_pidpath`; readable for root processes too). `None` if unreadable.
    pub path: Option<PathBuf>,
    /// Start time (`PROC_PIDTBSDINFO`). `None` for other users' processes (EPERM). Use
    /// `(pid, started)` to detect pid reuse.
    pub started: Option<SystemTime>,
}

impl ProcessInfo {
    /// A description with these facts and no path or start time; [`ProcessInfo::with_path`] and
    /// [`ProcessInfo::with_started`] add them. For callers and tests that describe processes
    /// themselves; [`ProcessInfo::of`] reads a running one.
    #[must_use]
    pub fn new(pid: i32, parent: i32, uid: u32, name: impl Into<String>) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid: parent,
            uid,
            name: name.into(),
            path: None,
            started: None,
        }
    }

    /// This description with [`ProcessInfo::path`] set.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> ProcessInfo {
        self.path = Some(path.into());
        self
    }

    /// This description with [`ProcessInfo::started`] set.
    #[must_use]
    pub fn with_started(mut self, started: SystemTime) -> ProcessInfo {
        self.started = Some(started);
        self
    }

    /// `None` if the process does not exist (or cannot be described at all).
    ///
    /// One `proc_pidinfo(PROC_PIDTBSDINFO)`, which has every fact, for this user's processes;
    /// `PROC_PIDT_SHORTBSDINFO` only when that is refused (other users' processes), then
    /// `proc_pidpath`.
    #[must_use]
    pub fn of(pid: i32) -> Option<ProcessInfo> {
        let info = if let Some(full) = sys::bsd_info(pid) {
            let name = Some(c_string(&full.pbi_name))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| c_string(&full.pbi_comm));
            ProcessInfo {
                pid,
                ppid: full.pbi_ppid.cast_signed(),
                uid: full.pbi_uid,
                name,
                path: None,
                started: start_time(full.pbi_start_tvsec, full.pbi_start_tvusec),
            }
        } else {
            let short = sys::short_bsd_info(pid)?;
            ProcessInfo::new(
                pid,
                short.pbsi_ppid.cast_signed(),
                short.pbsi_uid,
                c_string(&short.pbsi_comm),
            )
        };
        Some(ProcessInfo {
            path: sys::pid_path(pid),
            ..info
        })
    }

    /// The outermost `.app` bundle containing [`ProcessInfo::path`], if any.
    #[must_use]
    pub fn app_bundle(&self) -> Option<AppBundle> {
        AppBundle::containing(self.path.as_deref()?)
    }
}

/// An application bundle, identified from an executable path.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppBundle {
    /// Path of the outermost `*.app` directory (so Chrome's helper apps map to Chrome).
    pub path: PathBuf,
    /// That directory's file stem, e.g. "Google Chrome".
    pub name: String,
    /// `CFBundleIdentifier` via `CFBundleCreate` + `CFBundleGetIdentifier`; `None` if unreadable.
    pub bundle_id: Option<String>,
}

impl AppBundle {
    /// A bundle with these facts, for callers and tests that know them already;
    /// [`AppBundle::containing`] reads one from disk.
    #[must_use]
    pub fn new(
        path: impl Into<PathBuf>,
        name: impl Into<String>,
        bundle_id: Option<String>,
    ) -> AppBundle {
        AppBundle {
            path: path.into(),
            name: name.into(),
            bundle_id,
        }
    }

    /// The directory [`AppBundle::containing`] reads for `path`, without reading it: a key for
    /// callers that cache bundles, since every process of an app (its helpers too) shares it.
    #[must_use]
    pub fn outermost_path(path: &Path) -> Option<PathBuf> {
        outermost_app(path).map(|(dir, _)| dir)
    }

    /// The outermost `*.app` ancestor of `path` (a path component ending in ".app"), or `None`.
    #[must_use]
    pub fn containing(path: &Path) -> Option<AppBundle> {
        let (path, name) = outermost_app(path)?;
        let bundle_id = CFURL::from_directory_path(&path)
            .and_then(|url| CFBundle::new(None, Some(&url)))
            .and_then(|bundle| bundle.identifier())
            .map(|id| id.to_string());
        Some(AppBundle {
            path,
            name,
            bundle_id,
        })
    }
}

/// The path and stem of the first (outermost) component of `path` with the extension `app`, in
/// any case: the default APFS volume is case-insensitive, and Launch Services opens `X.APP` too.
fn outermost_app(path: &Path) -> Option<(PathBuf, String)> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        if prefix
            .extension()
            .is_some_and(|e| e.as_encoded_bytes().eq_ignore_ascii_case(b"app"))
        {
            let name = prefix.file_stem()?.to_string_lossy().into_owned();
            return Some((prefix, name));
        }
    }
    None
}

/// A fixed-size, NUL-padded C name field as text (up to the first NUL).
fn c_string(field: &[c_char]) -> String {
    let bytes: Vec<u8> = field
        .iter()
        .map(|&c| c.cast_unsigned())
        .take_while(|&b| b != 0)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn start_time(secs: u64, usecs: u64) -> Option<SystemTime> {
    let since_epoch = Duration::from_secs(secs).checked_add(Duration::from_micros(usecs))?;
    SystemTime::UNIX_EPOCH.checked_add(since_epoch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l8_outermost_app_bundle() {
        let chrome = Path::new(
            "/Applications/Google Chrome.app/Contents/Frameworks/X.framework/Helpers/\
             Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper",
        );
        assert_eq!(
            outermost_app(chrome),
            Some((
                PathBuf::from("/Applications/Google Chrome.app"),
                "Google Chrome".to_owned()
            ))
        );
        assert_eq!(outermost_app(Path::new("/usr/bin/caffeinate")), None);
        assert_eq!(outermost_app(Path::new("/opt/app/bin/x")), None);
        assert_eq!(outermost_app(Path::new("/opt/.app/x")), None);
        assert_eq!(outermost_app(Path::new("/opt/Foo.application/x")), None);
        assert_eq!(
            outermost_app(Path::new("/System/Applications/Calculator.app")),
            Some((
                PathBuf::from("/System/Applications/Calculator.app"),
                "Calculator".to_owned()
            ))
        );
        assert_eq!(outermost_app(Path::new("")), None);
        assert_eq!(
            outermost_app(Path::new("/Applications/Old.APP/Contents/MacOS/Old")),
            Some((PathBuf::from("/Applications/Old.APP"), "Old".to_owned()))
        );
        assert_eq!(
            outermost_app(Path::new("/Applications/Mixed.App/x")).map(|(_, n)| n),
            Some("Mixed".to_owned())
        );
    }

    #[test]
    fn constructors() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(5);
        let p = ProcessInfo::new(9, 1, 501, "make")
            .with_path("/usr/bin/make")
            .with_started(t);
        assert_eq!((p.pid, p.ppid, p.uid, p.name.as_str()), (9, 1, 501, "make"));
        assert_eq!(p.path.as_deref(), Some(Path::new("/usr/bin/make")));
        assert_eq!(p.started, Some(t));
        let b = AppBundle::new("/Applications/X.app", "X", Some("com.x".to_owned()));
        assert_eq!(b.path, Path::new("/Applications/X.app"));
        assert_eq!(
            (b.name.as_str(), b.bundle_id.as_deref()),
            ("X", Some("com.x"))
        );
    }

    #[test]
    fn c_string_stops_at_nul() {
        let mut field: [c_char; 16] = [0; 16];
        for (dst, src) in field.iter_mut().zip(b"launchd") {
            *dst = src.cast_signed();
        }
        assert_eq!(c_string(&field), "launchd");
        assert_eq!(c_string(&[0; 4]), "");
        let full: [c_char; 3] = [b'a'.cast_signed(), b'b'.cast_signed(), b'c'.cast_signed()];
        assert_eq!(c_string(&full), "abc");
    }

    #[test]
    fn start_time_from_timeval() {
        assert_eq!(
            start_time(1_700_000_000, 250_000),
            Some(SystemTime::UNIX_EPOCH + Duration::from_millis(1_700_000_000_250))
        );
        assert!(start_time(u64::MAX, 999_999).is_none());
    }
}

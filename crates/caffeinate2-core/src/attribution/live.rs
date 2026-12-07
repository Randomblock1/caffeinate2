//! The live side of attribution, for the callers that read the running system: [`LiveProcesses`],
//! the [`Processes`] the tray's watcher and `caff status` poll with, and [`holder`], the
//! attribution facts of the library's `AssertionInfo`. The chain itself stays pure in the parent
//! module.

use std::path::Path;

use libcaff::{AppBundle, AssertionInfo, ProcessInfo};

use super::{Holder, Processes};

/// [`Processes`] over the running system: `libcaff::ProcessInfo::of` for
/// `ppid`/`uid`/`name`/`path`/`started`, `caffeinate2_sys::proc::argv` (`KERN_PROCARGS2`, own uid
/// only) for argv, and `libcaff::AppBundle::containing` for the outermost `.app`.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveProcesses;

impl Processes for LiveProcesses {
    fn info(&self, pid: i32) -> Option<ProcessInfo> {
        ProcessInfo::of(pid)
    }

    fn argv(&self, pid: i32, uid: u32) -> Option<Vec<String>> {
        caffeinate2_sys::proc::argv(pid, uid)
    }

    fn app(&self, exe: &Path) -> Option<AppBundle> {
        AppBundle::containing(exe)
    }
}

/// The attribution facts of one assertion: its pid, `AssertionOnBehalfOfPID` and `Details`.
#[must_use]
pub fn holder(info: &AssertionInfo) -> Holder<'_> {
    Holder {
        pid: info.pid,
        on_behalf_of: info.on_behalf_of_pid,
        details: info.details.as_deref(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::LiveProcesses;
    use crate::attribution::Processes;

    // The live `Processes` over `ProcessInfo`, `KERN_PROCARGS2` and `AppBundle`.
    #[test]
    fn c6_3_live_processes_of_this_process() {
        let me = i32::try_from(std::process::id()).unwrap();
        let info = LiveProcesses.info(me).unwrap();
        assert_eq!(info.pid, me);
        assert_eq!(info.uid, caffeinate2_sys::user::uid());
        // proc_pidpath resolves symlinks and current_exe need not (`/tmp` is `/private/tmp`).
        let real = |p: &Path| p.canonicalize().unwrap();
        assert_eq!(
            info.path.as_deref().map(real),
            Some(real(&std::env::current_exe().unwrap()))
        );
        assert!(info.started.is_some());
        let argv = LiveProcesses.argv(me, info.uid).unwrap();
        assert_eq!(argv.len(), std::env::args_os().len());
        assert_eq!(LiveProcesses.argv(1, 0), None);
    }

    #[test]
    fn c6_3_live_processes_app_bundle() {
        let calc = Path::new("/System/Applications/Calculator.app/Contents/MacOS/Calculator");
        let app = LiveProcesses.app(calc).unwrap();
        assert_eq!(app.path, Path::new("/System/Applications/Calculator.app"));
        assert_eq!(app.name, "Calculator");
        assert_eq!(app.bundle_id.as_deref(), Some("com.apple.calculator"));
        assert_eq!(LiveProcesses.app(Path::new("/usr/bin/make")), None);
    }
}

//! The tray's wake sources on one kqueue, so an idle tray has nothing scheduled: the quit
//! signals, the power-source and thermal notifications, powerd's any-assertion-change
//! notification, the settings file and its folder, and one one-shot timer for the next thing the
//! reducer waits for. The AppKit layer waits on the kqueue's fd with a dispatch read source on
//! the main queue and calls [`Hub::drain`]; the lid has its own callback (`ClamshellWatch`).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use caffeinate2_sys::kqueue::{Events, Filter, Kqueue, vnode};
use caffeinate2_sys::notify::{AssertionChanges, Notice, Notifications};
use caffeinate2_sys::signal::ignore_signal;

/// What woke the tray, in the order [`Hub::drain`] reports them, each at most once per drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Wake {
    /// SIGTERM, SIGINT or SIGHUP: quit like the Quit row.
    Quit,
    /// The settings file or its folder changed; possibly the tray's own write.
    Settings,
    /// A power source changed.
    Power,
    /// The thermal pressure level changed.
    Thermal,
    /// Some process created, changed or released a power assertion.
    Assertions,
    /// The timer set by [`Hub::arm`] fired.
    Timer,
}

const NOTIFICATIONS: u64 = 1;
const ASSERTIONS: u64 = 2;
const FILE: u64 = 3;
const FOLDER: u64 = 4;
const TIMER: usize = 1;

/// The file changes that can mean new contents: written in place, replaced by a rename, deleted.
const FILE_CHANGES: u32 =
    vnode::WRITE | vnode::EXTEND | vnode::ATTRIB | vnode::DELETE | vnode::RENAME | vnode::REVOKE;
/// A folder's `WRITE`: an entry was created, removed or renamed (an atomic save).
const FOLDER_CHANGES: u32 = vnode::WRITE | vnode::DELETE | vnode::RENAME | vnode::REVOKE;

/// The kqueue and what it watches.
#[derive(Debug)]
pub struct Hub {
    kq: Kqueue,
    events: Events,
    notifications: Option<Notifications>,
    assertions: Option<AssertionChanges>,
    settings: PathBuf,
    /// The settings file and its folder, open for events only; `None` while missing. A watch
    /// follows the inode, so both are reopened after every change.
    file: Option<File>,
    folder: Option<File>,
}

impl Hub {
    /// Watches `signals` (their default action turned off), the system notifications and the
    /// settings file at `settings`. A notification that cannot be registered is left out and
    /// logged by the caller from `missing`; the signals and the kqueue itself must work.
    ///
    /// # Errors
    /// kqueue(2), kevent(2) or signal(3) failed.
    pub fn new(settings: PathBuf, signals: &[i32]) -> io::Result<Hub> {
        let kq = Kqueue::new()?;
        for &signal in signals {
            ignore_signal(signal)?;
            kq.watch_signal(signal)?;
        }
        let notifications = Notifications::register().ok();
        if let Some(n) = &notifications {
            kq.watch_read(n.fd(), NOTIFICATIONS)?;
        }
        let assertions = AssertionChanges::register().ok();
        if let Some(a) = &assertions {
            kq.watch_read(a.fd(), ASSERTIONS)?;
        }
        let mut hub = Hub {
            kq,
            events: Events::with_capacity(16),
            notifications,
            assertions,
            settings,
            file: None,
            folder: None,
        };
        hub.watch_settings();
        Ok(hub)
    }

    /// The notifications that could not be registered, for the log.
    #[must_use]
    pub fn missing(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.notifications.is_none() {
            missing.push("power and thermal notifications");
        }
        if self.assertions.is_none() {
            missing.push("assertion change notifications");
        }
        missing
    }

    /// Everything pending, without blocking, folded to one [`Wake`] each, in [`Wake`] order.
    pub fn drain(&mut self) -> Vec<Wake> {
        let mut wakes = Vec::new();
        while self
            .kq
            .wait(&mut self.events, Some(Duration::ZERO))
            .is_ok_and(|n| n > 0)
        {
            for e in self.events.iter() {
                match (e.filter, e.udata) {
                    (Filter::Signal, _) => wakes.push(Wake::Quit),
                    (Filter::Timer, _) => wakes.push(Wake::Timer),
                    (Filter::Vnode, _) => wakes.push(Wake::Settings),
                    (Filter::Read, NOTIFICATIONS) => {
                        if let Some(n) = &self.notifications {
                            wakes.extend(n.drain().into_iter().map(|n| match n {
                                Notice::Power => Wake::Power,
                                Notice::Thermal => Wake::Thermal,
                            }));
                        }
                    }
                    (Filter::Read, ASSERTIONS)
                        if self
                            .assertions
                            .as_ref()
                            .is_some_and(AssertionChanges::drain) =>
                    {
                        wakes.push(Wake::Assertions);
                    }
                    _ => {}
                }
            }
        }
        wakes.sort_unstable();
        wakes.dedup();
        if wakes.contains(&Wake::Settings) {
            self.file = None;
            self.folder = None;
        }
        self.watch_settings();
        wakes
    }

    /// Sets the one timer to fire `after` from now on the continuous clock, replacing the last;
    /// `None` clears it.
    ///
    /// # Errors
    /// kevent(2)'s errno.
    pub fn arm(&self, after: Option<Duration>) -> io::Result<()> {
        self.kq.set_timer(TIMER, after)
    }

    /// Watches the settings file and its folder where not watched yet: a missing one is tried
    /// again on the next drain and on every [`Hub::watch_settings`].
    pub fn watch_settings(&mut self) {
        if self.folder.is_none() {
            let folder = self
                .settings
                .parent()
                .and_then(|d| watch(&self.kq, d, FOLDER));
            self.folder = folder;
        }
        if self.file.is_none() {
            self.file = watch(&self.kq, &self.settings, FILE);
        }
    }
}

impl AsFd for Hub {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.kq.as_fd()
    }
}

/// Opens `path` for events only (`O_EVTONLY`: it does not keep its volume from unmounting) and
/// watches it; `None` when it is missing or cannot be watched.
fn watch(kq: &Kqueue, path: &Path, udata: u64) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY)
        .open(path)
        .ok()?;
    let changes = if udata == FOLDER {
        FOLDER_CHANGES
    } else {
        FILE_CHANGES
    };
    kq.watch_vnode(file.as_fd(), changes, udata).ok()?;
    Some(file)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::time::Duration;

    use super::{Hub, Wake};
    use caffeinate2_sys::clock::monotonic;
    use caffeinate2_sys::kqueue::{Events, Kqueue};

    /// The wakes a test can cause. Power, thermal and assertion changes come from the live
    /// system (any process may take or drop an assertion at any moment), so they are left out.
    fn caused(wakes: Vec<Wake>) -> Vec<Wake> {
        wakes
            .into_iter()
            .filter(|w| !matches!(w, Wake::Power | Wake::Thermal | Wake::Assertions))
            .collect()
    }

    /// Waits up to `limit` for the hub's fd to turn readable, as the dispatch source does, then
    /// drains it; `None` when it did not.
    fn wait(hub: &mut Hub, limit: Duration) -> Option<Vec<Wake>> {
        let outer = Kqueue::new().expect("kqueue");
        outer
            .watch_read(std::os::fd::AsFd::as_fd(hub), 0)
            .expect("watch");
        let mut events = Events::with_capacity(1);
        let n = outer.wait(&mut events, Some(limit)).expect("wait");
        (n > 0).then(|| hub.drain())
    }

    /// Waits up to 5 s for wakes the test caused, then returns them.
    fn next(hub: &mut Hub) -> Vec<Wake> {
        let start = monotonic();
        loop {
            let left = Duration::from_secs(5).saturating_sub(monotonic().saturating_sub(start));
            assert!(!left.is_zero(), "the hub's fd never turned readable");
            if let Some(wakes) = wait(hub, left).map(caused)
                && !wakes.is_empty()
            {
                return wakes;
            }
        }
    }

    /// Drains until 100 ms pass without a wake the test caused, for up to 2 s: whether what a
    /// change left behind settles, so that the hub never keeps waking on a file it re-watched.
    fn settles(hub: &mut Hub) -> bool {
        let start = monotonic();
        let mut quiet_since = start;
        while monotonic().saturating_sub(start) < Duration::from_secs(2) {
            let woke = wait(hub, Duration::from_millis(20)).map(caused);
            if woke.is_some_and(|w| !w.is_empty()) {
                quiet_since = monotonic();
            } else if monotonic().saturating_sub(quiet_since) >= Duration::from_millis(100) {
                return true;
            }
        }
        false
    }

    /// The inode the hub's file watch is on.
    fn watched_inode(hub: &Hub) -> Option<u64> {
        hub.file
            .as_ref()
            .map(|f| f.metadata().expect("fstat").ino())
    }

    fn inode(path: &Path) -> u64 {
        fs::metadata(path).expect("stat").ino()
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "caffeinate2-tray-hub-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        dir
    }

    #[test]
    fn a_signal_wakes_as_quit() {
        let dir = dir("signal");
        let mut hub = Hub::new(dir.join("config.toml"), &[libc::SIGUSR2]).expect("hub");
        // `/bin/kill`, so the test needs no unsafe code.
        let status = std::process::Command::new("/bin/kill")
            .args(["-USR2", &std::process::id().to_string()])
            .status()
            .expect("kill");
        assert!(status.success());
        assert_eq!(next(&mut hub), [Wake::Quit]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_timer_wakes_once() {
        let dir = dir("timer");
        let mut hub = Hub::new(dir.join("config.toml"), &[]).expect("hub");
        let start = monotonic();
        hub.arm(Some(Duration::from_millis(20))).expect("arm");
        assert_eq!(next(&mut hub), [Wake::Timer]);
        assert!(monotonic().saturating_sub(start) >= Duration::from_millis(20));
        assert_eq!(caused(hub.drain()), []);
        hub.arm(Some(Duration::from_millis(20))).expect("arm");
        hub.arm(None).expect("disarm");
        assert_eq!(caused(hub.drain()), []);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_changes_wake_and_follow_replacements() {
        let dir = dir("settings");
        let path = dir.join("config.toml");
        let mut hub = Hub::new(path.clone(), &[]).expect("hub");
        // Created in a watched folder.
        fs::write(&path, "a = 1\n").expect("write");
        assert!(next(&mut hub).contains(&Wake::Settings));
        assert!(settles(&mut hub), "the hub kept waking after the create");
        assert_eq!(watched_inode(&hub), Some(inode(&path)));
        // Written in place: the file itself is watched now.
        fs::write(&path, "a = 2\n").expect("write");
        assert_eq!(next(&mut hub), [Wake::Settings]);
        assert!(settles(&mut hub), "the hub kept waking after the write");
        // Replaced by a rename, as an atomic save does, and again, on the new inode. What the
        // rename leaves pending can arrive a little later (the file system's own work on the new
        // file), so the check is that the wakes settle on a watch of the new inode, not that one
        // drain was exactly enough.
        for n in 3..5 {
            let tmp = dir.join(".config.toml.tmp");
            fs::write(&tmp, format!("a = {n}\n")).expect("write");
            fs::rename(&tmp, &path).expect("rename");
            assert!(next(&mut hub).contains(&Wake::Settings));
            assert!(settles(&mut hub), "the hub kept waking after rename {n}");
            assert_eq!(
                watched_inode(&hub),
                Some(inode(&path)),
                "the watch did not follow rename {n}"
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_folder_is_watched_once_it_exists() {
        let dir = dir("missing");
        let path = dir.join("later").join("config.toml");
        let mut hub = Hub::new(path.clone(), &[]).expect("hub");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        hub.watch_settings();
        fs::write(&path, "a = 1\n").expect("write");
        assert!(next(&mut hub).contains(&Wake::Settings));
        let _ = fs::remove_dir_all(dir);
    }
}

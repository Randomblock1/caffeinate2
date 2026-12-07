//! Test helpers shared by the caffeinate2 crates' tests. Unpublished: a dev-dependency only.
//!
//! - [`FakePlatform`] and [`SetFault`]: the helper daemon's platform for in-process and socket
//!   tests, over the DEV `$D/fake/` files, with write faults.
//! - [`pty`]: a pty as a command's controlling terminal, for ^C and job control.
//! - [`procfd`]: another process's open fds.
//! - [`wait`]: polling with a deadline.
//! - [`locate`]: another test target's executable, such as the probe.

pub mod locate;
pub mod procfd;
pub mod pty;
pub mod wait;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use caffeinate2_sys::clock::{self, Mono};
use caffeinate2_sys::system::{Fakes, Fault, Level, Lid, Platform, Power, ThermalLevel};
use libcaff::IoReturn;

/// How [`FakePlatform`] mishandles the first `SetSleep(true)`, for the driver's read-back
/// (rule 3) and the socket tests. A write that lands late lands at its time or just before the
/// next write, whichever comes first: powerd applies writes in call order, as the exhaustive
/// check assumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetFault {
    /// Reports `Err` and lands this long after the call.
    ErrThenLands(Duration),
    /// Reports `Ok` and lands this long after the call, so only a read-back can tell.
    OkThenLands(Duration),
    /// Reports `Ok` and never lands.
    OkButLost,
}

/// A write in flight: it lands at `at`, or never when `at` is `None`.
#[derive(Debug, Clone, Copy)]
struct Late {
    value: bool,
    at: Option<Mono>,
}

/// The test platform for in-process and socket tests, over the same `$D/fake/` files as DEV, so
/// a test and a restarted daemon see one setting. It never reads the real system: a missing
/// `power` is AC with no battery, a missing `thermal` is `nominal` and a missing `lid` is open.
/// Every applied write, every sleep and every log line go to `$D/fake/log`, in order
/// (`fake-write 0`, `fake-write 1`, `fake-sleep`, then the daemon's lines).
#[derive(Debug, Clone)]
pub struct FakePlatform {
    fakes: Fakes,
    fault: Option<SetFault>,
    late: Option<Late>,
}

impl FakePlatform {
    /// Over `fakes`, the instance's `$D/fake`.
    #[must_use]
    pub fn new(fakes: &Path) -> FakePlatform {
        FakePlatform {
            fakes: Fakes::new(fakes),
            fault: None,
            late: None,
        }
    }

    /// The first `SetSleep(true)` goes wrong as `fault` says; later writes behave.
    #[must_use]
    pub fn fault(mut self, fault: SetFault) -> FakePlatform {
        self.fault = Some(fault);
        self
    }

    fn append(&self, line: &str) {
        let _ = fs::create_dir_all(self.fakes.dir());
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.fakes.dir().join("log"))
        {
            let _ = writeln!(f, "{line}");
        }
    }

    fn apply(&mut self, disabled: bool) -> Result<(), Fault> {
        self.fakes.set_setting(disabled)?;
        self.append(&format!("fake-write {}", u8::from(disabled)));
        Ok(())
    }

    /// Lands a late write whose time has come; before another write (`next_write`), a late
    /// write lands at once and a lost one is forgotten.
    fn settle(&mut self, next_write: bool) {
        let Some(late) = self.late else {
            return;
        };
        match late.at {
            Some(at) if next_write || Mono(clock::monotonic()) >= at => {
                self.late = None;
                let _ = self.apply(late.value);
            }
            None if next_write => self.late = None,
            Some(_) | None => {}
        }
    }
}

impl Platform for FakePlatform {
    fn read_setting(&mut self) -> Result<bool, Fault> {
        self.settle(false);
        self.fakes.setting()
    }

    fn writable(&mut self) -> bool {
        !self.fakes.unsupported()
    }

    fn write_setting(&mut self, disabled: bool) -> Result<(), Fault> {
        self.settle(true);
        let fault = if disabled { self.fault.take() } else { None };
        let Some(fault) = fault else {
            return self.apply(disabled);
        };
        let at = |delay| Some(Mono(clock::monotonic()) + delay);
        let (at, reported) = match fault {
            // kIOReturnNotResponding: the write is in flight.
            SetFault::ErrThenLands(delay) => (
                at(delay),
                Err(Fault::IoReturn(IoReturn::from_bits(0xE000_02ED))),
            ),
            SetFault::OkThenLands(delay) => (at(delay), Ok(())),
            SetFault::OkButLost => (None, Ok(())),
        };
        self.late = Some(Late { value: true, at });
        reported
    }

    fn read_power(&mut self) -> Result<Power, Fault> {
        self.settle(false);
        self.fakes.power().unwrap_or(Ok(Power {
            battery_percent: None,
            on_ac: true,
        }))
    }

    fn read_thermal(&mut self) -> Option<ThermalLevel> {
        self.settle(false);
        self.fakes.thermal().unwrap_or(Some(ThermalLevel::Nominal))
    }

    fn notifications(&self) -> bool {
        false
    }

    fn read_lid(&mut self) -> Lid {
        self.fakes.lid().unwrap_or(Lid::Open)
    }

    fn sleep(&mut self) -> Result<(), Fault> {
        self.append("fake-sleep");
        Ok(())
    }

    fn log(&mut self, _level: Level, line: &str) {
        self.append(line);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use caffeinate2_sys::system::{Level, Lid, Platform, Power, ThermalLevel};

    use super::{FakePlatform, SetFault};

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("c2-fake-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    const fn power(battery_percent: Option<u8>, on_ac: bool) -> Power {
        Power {
            battery_percent,
            on_ac,
        }
    }

    // The fake never reads the real system, and logs every applied write.
    #[test]
    fn sec9_4_fake_defaults_and_log() {
        let d = dir("fake");
        let mut p = FakePlatform::new(&d);
        assert_eq!(p.read_power(), Ok(power(None, true)));
        assert_eq!(p.read_thermal(), Some(ThermalLevel::Nominal));
        assert_eq!(p.read_lid(), Lid::Open, "no lid file is open");
        assert!(!p.notifications());
        p.write_setting(true).unwrap();
        p.log(Level::Info, "hello");
        p.write_setting(false).unwrap();
        p.sleep().unwrap();
        let log = std::fs::read_to_string(d.join("log")).unwrap();
        assert_eq!(log, "fake-write 1\nhello\nfake-write 0\nfake-sleep\n");
        std::fs::remove_dir_all(&d).unwrap();
    }

    // The late-landing fault of the socket tests: Err now, applied later, and always before the
    // next write.
    #[test]
    fn sec9_4_err_then_lands() {
        let d = dir("late");
        let mut p = FakePlatform::new(&d).fault(SetFault::ErrThenLands(Duration::from_millis(50)));
        assert!(p.write_setting(true).is_err());
        assert_eq!(p.read_setting(), Ok(false));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(p.read_setting(), Ok(true), "applied at its time");
        p.write_setting(false).unwrap();
        assert_eq!(p.read_setting(), Ok(false));

        let d2 = dir("late2");
        let mut p = FakePlatform::new(&d2).fault(SetFault::ErrThenLands(Duration::from_secs(60)));
        assert!(p.write_setting(true).is_err());
        p.write_setting(false).unwrap();
        assert_eq!(p.read_setting(), Ok(false), "the late write landed first");
        let log = std::fs::read_to_string(d2.join("log")).unwrap();
        assert_eq!(log, "fake-write 1\nfake-write 0\n");
        assert!(p.write_setting(true).is_ok(), "only the first set fails");
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }

    // The driver's read-back faults (rule 3): a write that reports Ok but shows later, or never.
    #[test]
    fn rule3_ok_then_lands_and_ok_but_lost() {
        let d = dir("oklate");
        let mut p = FakePlatform::new(&d).fault(SetFault::OkThenLands(Duration::from_millis(50)));
        assert_eq!(p.write_setting(true), Ok(()));
        assert_eq!(p.read_setting(), Ok(false), "not yet");
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(p.read_setting(), Ok(true));

        let d2 = dir("lost");
        let mut p = FakePlatform::new(&d2).fault(SetFault::OkButLost);
        assert_eq!(p.write_setting(true), Ok(()));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(p.read_setting(), Ok(false));
        p.write_setting(false).unwrap();
        p.write_setting(true).unwrap();
        assert_eq!(p.read_setting(), Ok(true), "only the first set is lost");
        let log = std::fs::read_to_string(d2.join("log")).unwrap();
        assert_eq!(log, "fake-write 0\nfake-write 1\n");
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }
}

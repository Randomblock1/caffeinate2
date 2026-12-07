//! The daemon's platforms: the real PROD one (`SleepDisabled` through `libcaff::sleep_disabled()`
//! and the private SPI, power, thermal and the lid through `caffeinate2_sys::system`, and the explicit
//! sleep), and the DEV one over the `$D/fake/` files. `FakePlatform`, with write faults for
//! in-process tests, is in the test-support crate. Only PROD can sleep the Mac.

use std::path::Path;

use super::logging;
use caffeinate2_sys::iokit;
use caffeinate2_sys::system::{self, Fakes, Fault, Level, Lid, Platform, Power, ThermalLevel};
use libcaff::IoReturn;

/// The DEV instance's platform: the fake setting, and real power and thermal reads unless their
/// fakes exist.
#[derive(Debug, Clone)]
pub struct DevPlatform {
    fakes: Fakes,
}

impl DevPlatform {
    /// Over `fakes`, the instance's `$D/fake`.
    #[must_use]
    pub fn new(fakes: &Path) -> DevPlatform {
        DevPlatform {
            fakes: Fakes::new(fakes),
        }
    }
}

impl Platform for DevPlatform {
    fn read_setting(&mut self) -> Result<bool, Fault> {
        self.fakes.setting()
    }

    fn writable(&mut self) -> bool {
        !self.fakes.unsupported()
    }

    fn write_setting(&mut self, disabled: bool) -> Result<(), Fault> {
        self.fakes.set_setting(disabled)
    }

    fn read_power(&mut self) -> Result<Power, Fault> {
        self.fakes
            .power()
            .unwrap_or_else(|| system::power().map_err(Fault::from))
    }

    fn read_thermal(&mut self) -> Option<ThermalLevel> {
        match self.fakes.thermal() {
            Some(level) => level,
            None => system::thermal(),
        }
    }

    fn notifications(&self) -> bool {
        true
    }

    fn read_lid(&mut self) -> Lid {
        self.fakes.lid().unwrap_or_else(system::real_lid)
    }

    /// Never sleeps: a DEV daemon runs as the console user, whom macOS lets sleep the Mac.
    fn sleep(&mut self) -> Result<(), Fault> {
        Ok(())
    }

    fn log(&mut self, level: Level, line: &str) {
        logging::emit(level, line);
    }
}

/// The real system, for the PROD instance only. The setter and the sleep also refuse unless the
/// process is root, so a test that reached them could not change the setting or sleep the Mac.
#[derive(Debug, Clone, Copy)]
pub(super) struct ProdPlatform;

/// The fault of a failed `libcaff::sleep_disabled()`: its `IOReturn`, or `kIOReturnError` when
/// the lookup failed without one.
fn read_fault(e: libcaff::Error) -> Fault {
    Fault::IoReturn(e.code().unwrap_or(IoReturn::ERROR))
}

impl Platform for ProdPlatform {
    fn read_setting(&mut self) -> Result<bool, Fault> {
        libcaff::sleep_disabled().map_err(read_fault)
    }

    fn writable(&mut self) -> bool {
        caffeinate2_sys::spi::available()
    }

    fn write_setting(&mut self, disabled: bool) -> Result<(), Fault> {
        caffeinate2_sys::spi::set_sleep_disabled(disabled).map_err(Fault::from)
    }

    fn read_power(&mut self) -> Result<Power, Fault> {
        system::power().map_err(Fault::from)
    }

    fn read_thermal(&mut self) -> Option<ThermalLevel> {
        system::thermal()
    }

    fn notifications(&self) -> bool {
        true
    }

    fn read_lid(&mut self) -> Lid {
        system::real_lid()
    }

    fn sleep(&mut self) -> Result<(), Fault> {
        iokit::sleep_system().map_err(Fault::from)
    }

    fn log(&mut self, level: Level, line: &str) {
        logging::emit(level, line);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::DevPlatform;
    use caffeinate2_sys::system::{Fault, Lid, Platform, Power, ThermalLevel};

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("c2-platform-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    const fn power(battery_percent: Option<u8>, on_ac: bool) -> Power {
        Power {
            battery_percent,
            on_ac,
        }
    }

    // The DEV setting file, `0\n` or `1\n`, absent means 0; `power` and `thermal` replace the
    // real reads when present.
    #[test]
    fn sec2_2_dev_fakes() {
        let d = dir("dev");
        let mut p = DevPlatform::new(&d);
        assert_eq!(p.read_setting(), Ok(false));
        p.write_setting(true).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.join("SleepDisabled")).unwrap(),
            "1\n"
        );
        assert_eq!(p.read_setting(), Ok(true));
        p.write_setting(false).unwrap();
        assert_eq!(p.read_setting(), Ok(false));
        std::fs::write(d.join("SleepDisabled"), "yes\n").unwrap();
        assert_eq!(p.read_setting(), Err(Fault::Errno(22)));
        std::fs::write(d.join("power"), "source=battery percent=14\n").unwrap();
        assert_eq!(p.read_power(), Ok(power(Some(14), false)));
        std::fs::write(d.join("thermal"), "sleeping\n").unwrap();
        assert_eq!(p.read_thermal(), Some(ThermalLevel::Sleeping));
        std::fs::write(d.join("thermal"), "hot\n").unwrap();
        assert_eq!(p.read_thermal(), None);
        for (word, want) in [
            ("closed\n", Lid::Closed { causes_sleep: true }),
            (
                "closed-display\n",
                Lid::Closed {
                    causes_sleep: false,
                },
            ),
            ("unknown\n", Lid::Unknown),
            ("open\n", Lid::Open),
        ] {
            std::fs::write(d.join("lid"), word).unwrap();
            assert_eq!(p.read_lid(), want, "{word:?}");
        }
        assert_eq!(p.sleep(), Ok(()), "DEV never sleeps the Mac");
        assert!(p.notifications());
        std::fs::remove_dir_all(&d).unwrap();
    }
}

//! The helper daemon's [`Platform`] trait, and the DEV fake files under `$D/fake/` ([`Fakes`])
//! that the DEV platform, the test platform and `caff -e` read. The platforms themselves live
//! with the daemon (PROD and DEV) and in the test-support crate (`FakePlatform`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::read;
use libcaff::IoReturn;

use super::types::{Fault, Level, Lid, Power, ThermalLevel};

/// The system the daemon drives. The driver runs every effect through it; read-back, retries and
/// timing are the driver's.
pub trait Platform {
    /// Reads `SleepDisabled`.
    ///
    /// # Errors
    /// The `IOReturn` of a failed read, or the errno of a fake file.
    fn read_setting(&mut self) -> Result<bool, Fault>;

    /// Whether this macOS has a call that writes `SleepDisabled`. When it has none, the daemon
    /// still runs (so it can report the problem and be uninstalled) but refuses every hold with
    /// `unsupported`. Asked once, at startup.
    fn writable(&mut self) -> bool;

    /// One write of `SleepDisabled`, without read-back (driver rule 3 reads back).
    ///
    /// # Errors
    /// The `IOReturn` of a refused write, or the errno of a fake file. The write may still apply
    /// later.
    fn write_setting(&mut self, disabled: bool) -> Result<(), Fault>;

    /// One power read.
    ///
    /// # Errors
    /// The code of a failed read; the daemon then treats the battery as unknown.
    fn read_power(&mut self) -> Result<Power, Fault>;

    /// The thermal pressure level; `None` keeps the last one.
    fn read_thermal(&mut self) -> Option<ThermalLevel>;

    /// Whether power and thermal changes arrive through notify(3) (real reads).
    fn notifications(&self) -> bool;

    /// The lid and whether closing it sleeps the Mac; `Lid::Unknown` when it cannot be read.
    fn read_lid(&mut self) -> Lid;

    /// Asks macOS to sleep now.
    ///
    /// # Errors
    /// The `IOReturn` of a refused request.
    fn sleep(&mut self) -> Result<(), Fault>;

    /// Writes one log line at `level`.
    fn log(&mut self, level: Level, line: &str);
}

/// The DEV files under `$D/fake/`: `SleepDisabled` (`0\n` or `1\n`, absent
/// is 0), and, when present, `power`, `thermal` and `lid`, which replace the real reads, and
/// `unsupported`, which plays a macOS without the setter.
#[derive(Debug, Clone)]
pub struct Fakes {
    dir: PathBuf,
}

/// `EINVAL`, the code of a fake file that does not parse.
const BAD_FAKE: Fault = Fault::Errno(libc::EINVAL);

impl Fakes {
    /// The fakes in `dir`, the instance's `$D/fake`.
    #[must_use]
    pub fn new(dir: &Path) -> Fakes {
        Fakes {
            dir: dir.to_owned(),
        }
    }

    /// The directory of the fake files.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The fake `SleepDisabled`; absent is 0.
    ///
    /// # Errors
    /// `EINVAL` for a file that does not parse, else the errno of a failed read.
    pub fn setting(&self) -> Result<bool, Fault> {
        match fs::read(self.dir.join("SleepDisabled")) {
            Ok(bytes) => match bytes.strip_suffix(b"\n").unwrap_or(&bytes) {
                b"0" => Ok(false),
                b"1" => Ok(true),
                _ => Err(BAD_FAKE),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Fault::of_io(&e)),
        }
    }

    /// An atomic replace: a temporary file renamed over the fake.
    ///
    /// # Errors
    /// The errno of the failed step.
    pub fn set_setting(&self, disabled: bool) -> Result<(), Fault> {
        let write = || -> io::Result<()> {
            fs::create_dir_all(&self.dir)?;
            let line: &[u8] = if disabled { b"1\n" } else { b"0\n" };
            let target = self.dir.join("SleepDisabled");
            crate::fs::atomic_write(&target, line, 0o644, crate::fs::Durability::Rename)
        };
        write().map_err(|e| Fault::of_io(&e))
    }

    /// Whether `unsupported` exists: the platform then has no setter, as on a macOS that dropped
    /// `IOPMSetSystemPowerSetting`.
    #[must_use]
    pub fn unsupported(&self) -> bool {
        self.dir.join("unsupported").exists()
    }

    /// `None` when the file is absent; otherwise its line, parsed.
    #[must_use]
    pub fn power(&self) -> Option<Result<Power, Fault>> {
        let text = read_fake(&self.dir.join("power"))?;
        Some(parse_power(&text).map_err(Fault::from))
    }

    /// `None` when the file is absent; otherwise its word, parsed (`Some(None)` for an unknown
    /// word, a failed read).
    #[must_use]
    pub fn thermal(&self) -> Option<Option<ThermalLevel>> {
        read_fake(&self.dir.join("thermal")).map(|text| parse_thermal(&text))
    }

    /// `None` when the file is absent; otherwise its word, parsed.
    #[must_use]
    pub fn lid(&self) -> Option<Lid> {
        read_fake(&self.dir.join("lid")).map(|text| parse_lid(&text))
    }
}

/// A fake file's text; `None` when it is absent. An unreadable file reads as empty, which no
/// fake accepts.
fn read_fake(path: &Path) -> Option<String> {
    match fs::read(path) {
        Ok(bytes) => Some(String::from_utf8(bytes).unwrap_or_default()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(String::new()),
    }
}

/// The `$D/fake/power` line: `source=battery percent=14`, `source=ac
/// percent=80`, `none` for no battery, or `error`. Anything else is a failed read.
fn parse_power(text: &str) -> Result<Power, IoReturn> {
    let line = text.strip_suffix('\n').unwrap_or(text);
    if line == "none" {
        return Ok(Power {
            battery_percent: None,
            on_ac: true,
        });
    }
    let mut f = line.split(' ');
    let on_ac = match f.next() {
        Some("source=battery") => false,
        Some("source=ac") => true,
        _ => return Err(IoReturn::ERROR),
    };
    let pct = f
        .next()
        .and_then(|p| p.strip_prefix("percent="))
        .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.len() <= 3)
        .and_then(|p| p.parse::<u8>().ok())
        .filter(|&p| p <= 100)
        .ok_or(IoReturn::ERROR)?;
    if f.next().is_some() {
        return Err(IoReturn::ERROR);
    }
    Ok(Power {
        battery_percent: Some(pct),
        on_ac,
    })
}

/// The `$D/fake/lid` word: `closed`, `closed-display` (closed, kept awake by an external
/// display), `unknown` (a failed read), or anything else for open.
fn parse_lid(text: &str) -> Lid {
    match text.strip_suffix('\n').unwrap_or(text) {
        "closed" => Lid::Closed { causes_sleep: true },
        "closed-display" => Lid::Closed {
            causes_sleep: false,
        },
        "unknown" => Lid::Unknown,
        _ => Lid::Open,
    }
}

/// The `$D/fake/thermal` word; anything else keeps the last level.
fn parse_thermal(text: &str) -> Option<ThermalLevel> {
    ThermalLevel::from_name(text.strip_suffix('\n').unwrap_or(text))
}

/// The real lid, through one root-domain read; `Unknown` when it cannot be read.
#[must_use]
pub fn real_lid() -> Lid {
    read::lid_of(read::RootDomain::read().ok().as_ref())
}

/// The DEV power read: the fake `power` file when present, else the real power sources.
///
/// # Errors
/// The code of a failed read.
pub fn dev_power(fakes: &Path) -> Result<Power, Fault> {
    Fakes::new(fakes)
        .power()
        .unwrap_or_else(|| read::power().map_err(Fault::from))
}

#[cfg(test)]
mod tests {
    use super::parse_power;
    use crate::system::Power;

    const fn power(battery_percent: Option<u8>, on_ac: bool) -> Power {
        Power {
            battery_percent,
            on_ac,
        }
    }

    // Tier 1, power state from fake reads: every `$D/fake/power` line.
    #[test]
    fn t1_power_from_fake_reads() {
        let e = Err(libcaff::IoReturn::ERROR);
        for (line, want) in [
            ("source=battery percent=14\n", Ok(power(Some(14), false))),
            ("source=battery percent=14", Ok(power(Some(14), false))),
            ("source=ac percent=80\n", Ok(power(Some(80), true))),
            ("source=ac percent=0\n", Ok(power(Some(0), true))),
            ("source=battery percent=100\n", Ok(power(Some(100), false))),
            ("none\n", Ok(power(None, true))),
            ("error\n", e),
            ("source=battery percent=101\n", e),
            ("source=battery percent=-1\n", e),
            ("source=battery percent=+5\n", e),
            ("source=battery\n", e),
            ("source=solar percent=50\n", e),
            ("percent=50 source=ac\n", e),
            ("source=ac percent=50 extra\n", e),
            ("", e),
        ] {
            assert_eq!(parse_power(line), want, "{line:?}");
        }
    }
}

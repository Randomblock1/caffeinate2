//! The reads of `caffeinate2_sys::system`: `power()`, `thermal()`, the lid from the library's
//! `RootDomain` (`lid_of`), the re-export of the library's `sleep_disabled()` and `RootDomain`, and
//! the lookups of this uid's `caffeinate2-tray` processes (every one, or the holder of one tray
//! lock). FFI goes through the crate's FFI modules.

use libcaff::IoReturn;
pub use libcaff::{RootDomain, sleep_disabled};

use super::types::{Lid, Power, ThermalLevel};
use crate::iokit::{self, PowerSources};
use crate::{fs, notify, proc, user};

/// One read of the power sources: the internal battery's charge, `round(100 × Current Capacity /
/// Max Capacity)`, and whether the providing source is `AC Power`. No internal battery gives
/// `battery_percent: None`.
///
/// # Errors
/// `kIOReturnError` when the power sources cannot be read, or the battery's capacities are
/// missing or nonsensical.
pub fn power() -> Result<Power, IoReturn> {
    power_from(&iokit::power_sources()?)
}

/// The decision of [`power`] over one snapshot.
fn power_from(ps: &PowerSources) -> Result<Power, IoReturn> {
    let battery_percent = match ps.internal_battery {
        None => None,
        Some((Some(current), Some(max))) => Some(percent(current, max).ok_or(IoReturn::ERROR)?),
        Some(_) => return Err(IoReturn::ERROR),
    };
    Ok(Power {
        battery_percent,
        on_ac: ps.providing.as_deref() == Some("AC Power"),
    })
}

/// `round(100 × current / max)`, half up; `None` unless `0 <= current <= max` and `max > 0`.
fn percent(current: i64, max: i64) -> Option<u8> {
    if max <= 0 || current < 0 || current > max {
        return None;
    }
    let pct = (i128::from(current) * 200 + i128::from(max)) / (i128::from(max) * 2);
    u8::try_from(pct).ok()
}

/// The thermal pressure level (`notify_get_state` of `com.apple.system.thermalpressurelevel`);
/// `None` when it cannot be read or is out of range.
#[must_use]
pub fn thermal() -> Option<ThermalLevel> {
    notify::thermal_state().and_then(ThermalLevel::from_state)
}

/// The lid of one root-domain read: `AppleClamshellState` (absent on Macs without a lid, which
/// count as open) and `AppleClamshellCausesSleep` (false on Macs without a lid, and while a
/// display is attached on power). A failed read (`None`) is `Unknown`, never open: an unread lid
/// must not let a heat pause resume in a bag.
#[must_use]
pub fn lid_of(domain: Option<&RootDomain>) -> Lid {
    let Some(domain) = domain else {
        return Lid::Unknown;
    };
    Lid::of(
        domain.clamshell_closed().unwrap_or(false),
        domain.clamshell_causes_sleep().unwrap_or(false),
    )
}

impl From<iokit::LidChange> for Lid {
    /// The lid a clamshell message carries.
    fn from(change: iokit::LidChange) -> Lid {
        Lid::of(change.closed, change.causes_sleep)
    }
}

/// The pids of this user's `caffeinate2-tray` processes, this process included if it is one.
#[must_use]
pub fn tray_processes() -> Vec<i32> {
    proc::pids_of_uid(user::uid())
        .into_iter()
        .filter(|&pid| is_tray(pid))
        .collect()
}

/// The pid of the tray holding the lock at `lock` (`UserPaths::tray_lock`): the pid the lock
/// file records, while the lock is held, when it is this uid's `caffeinate2-tray`. One file read
/// and two process lookups, where [`tray_processes`] looks at every process of the uid.
#[must_use]
pub fn tray_process(lock: &std::path::Path) -> Option<i32> {
    let pid = fs::lock_holder(lock)?;
    let ours = libcaff::ProcessInfo::of(pid).is_some_and(|p| p.uid == user::uid());
    (ours && is_tray(pid)).then_some(pid)
}

fn is_tray(pid: i32) -> bool {
    proc::name(pid).as_deref() == Some("caffeinate2-tray")
}

#[cfg(test)]
mod tests {
    use super::{PowerSources, RootDomain, lid_of, percent, power_from};
    use crate::iokit::LidChange;
    use crate::system::{Lid, Power};

    // A failed root-domain read is an unknown lid, never an open one; a Mac without a lid is
    // open; a clamshell message carries its own lid.
    #[test]
    fn lid_reads_and_messages() {
        assert_eq!(lid_of(None), Lid::Unknown);
        let read = |closed, causes| lid_of(Some(&RootDomain::new(false, closed, causes)));
        assert_eq!(read(None, None), Lid::Open, "no lid");
        assert_eq!(read(Some(false), Some(true)), Lid::Open);
        assert_eq!(
            read(Some(true), Some(true)),
            Lid::Closed { causes_sleep: true }
        );
        assert_eq!(
            read(Some(true), Some(false)),
            Lid::Closed {
                causes_sleep: false
            }
        );
        assert_eq!(
            read(Some(true), None),
            Lid::Closed {
                causes_sleep: false
            }
        );
        let change = |closed, causes_sleep| {
            Lid::from(LidChange {
                closed,
                causes_sleep,
            })
        };
        assert_eq!(change(true, true), Lid::Closed { causes_sleep: true });
        assert_eq!(change(false, true), Lid::Open);
    }

    // pct = round(100 × "Current Capacity" / "Max Capacity").
    #[test]
    fn sec6_2_battery_percent() {
        assert_eq!(percent(73, 100), Some(73));
        assert_eq!(percent(4000, 5000), Some(80));
        assert_eq!(percent(1, 200), Some(1)); // 0.5 rounds up
        assert_eq!(percent(1, 201), Some(0));
        assert_eq!(percent(0, 100), Some(0));
        assert_eq!(percent(100, 100), Some(100));
        assert_eq!(percent(101, 100), None);
        assert_eq!(percent(-1, 100), None);
        assert_eq!(percent(5, 0), None);
        assert_eq!(percent(i64::MAX, i64::MAX), Some(100));
    }

    // The InternalBattery source, `on_ac` from the providing source; no internal battery is
    // `Absent`.
    #[test]
    fn sec6_2_power_from_sources() {
        let ps = |providing: &str, internal_battery| PowerSources {
            providing: Some(providing.to_owned()),
            internal_battery,
        };
        assert_eq!(
            power_from(&ps("Battery Power", Some((Some(14), Some(100))))),
            Ok(Power {
                battery_percent: Some(14),
                on_ac: false
            })
        );
        assert_eq!(
            power_from(&ps("AC Power", Some((Some(80), Some(100))))),
            Ok(Power {
                battery_percent: Some(80),
                on_ac: true
            })
        );
        assert_eq!(
            power_from(&ps("AC Power", None)),
            Ok(Power {
                battery_percent: None,
                on_ac: true
            })
        );
        assert!(power_from(&ps("Battery Power", Some((None, Some(100))))).is_err());
        assert!(power_from(&ps("Battery Power", Some((Some(5), Some(0))))).is_err());
    }

    #[test]
    #[ignore = "live: reads the power sources, thermal pressure, clamshell and process table"]
    fn live_reads() {
        let p = super::power().unwrap();
        assert!(p.battery_percent.is_none_or(|b| b <= 100));
        assert!(super::thermal().is_some());
        let domain = super::RootDomain::read().unwrap();
        let _ = super::lid_of(Some(&domain));
        let _ = domain.sleep_disabled().unwrap();
        let _ = super::tray_processes();
    }
}

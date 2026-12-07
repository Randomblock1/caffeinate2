//! The pure value types of `caffeinate2_sys::system`: `Power { battery_percent, on_ac }`, `Lid`,
//! the log [`Level`], the thermal pressure level with its five names `nominal`, `moderate`,
//! `heavy`, `trapping`, `sleeping`, and [`Fault`], a platform call's `IOReturn` or errno. No I/O.

use libcaff::IoReturn;

/// One read of the power sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Power {
    /// `round(100 × "Current Capacity" / "Max Capacity")` of the `InternalBattery` source; `None`
    /// when there is no internal battery (a desktop, or a UPS only).
    pub battery_percent: Option<u8>,
    /// The providing power source is `AC Power`.
    pub on_ac: bool,
}

/// A log line's level. The daemon says it with every line, instead of the log layer guessing it
/// from the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Level {
    /// Routine events: holds, ownership, exits.
    Info,
    /// A failure the daemon works around or retries, or the cause of a fatal exit.
    Error,
}

/// The lid as the helper reads it. `Unknown` is a failed read: it is neither open nor closed, so
/// it is never evidence that someone is using the Mac (the limits) and never a reason to sleep it
/// (the explicit sleep).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lid {
    /// `AppleClamshellState` false, or a Mac without a lid.
    Open,
    /// `AppleClamshellState` true. `causes_sleep` is `AppleClamshellCausesSleep`: false while an
    /// external display keeps the closed Mac awake.
    Closed {
        /// Closing the lid sleeps the Mac.
        causes_sleep: bool,
    },
    /// The lid could not be read.
    Unknown,
}

impl Lid {
    /// The lid from the two clamshell facts.
    #[must_use]
    pub const fn of(closed: bool, causes_sleep: bool) -> Lid {
        if closed {
            Lid::Closed { causes_sleep }
        } else {
            Lid::Open
        }
    }
}

/// `OSThermalPressureLevel`, as `notify_get_state` reports it for
/// `com.apple.system.thermalpressurelevel` (`libkern/OSThermalNotification.h`). The names go
/// on the wire and into status unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ThermalLevel {
    /// 0, `nominal`.
    Nominal,
    /// 1, `moderate`.
    Moderate,
    /// 2, `heavy`.
    Heavy,
    /// 3, `trapping`.
    Trapping,
    /// 4, `sleeping`: the level at which a hold with the heat rule steps aside.
    Sleeping,
}

impl ThermalLevel {
    /// Every level, in `OSThermalPressureLevel` order.
    pub const ALL: [ThermalLevel; 5] = [
        ThermalLevel::Nominal,
        ThermalLevel::Moderate,
        ThermalLevel::Heavy,
        ThermalLevel::Trapping,
        ThermalLevel::Sleeping,
    ];

    /// The level's name on the wire, in status and in the DEV fake file.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ThermalLevel::Nominal => "nominal",
            ThermalLevel::Moderate => "moderate",
            ThermalLevel::Heavy => "heavy",
            ThermalLevel::Trapping => "trapping",
            ThermalLevel::Sleeping => "sleeping",
        }
    }

    /// The level with this exact name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<ThermalLevel> {
        ThermalLevel::ALL.into_iter().find(|l| l.name() == name)
    }

    /// The level for a `notify_get_state` value; `None` outside 0..=4.
    #[must_use]
    pub const fn from_state(state: u64) -> Option<ThermalLevel> {
        match state {
            0 => Some(ThermalLevel::Nominal),
            1 => Some(ThermalLevel::Moderate),
            2 => Some(ThermalLevel::Heavy),
            3 => Some(ThermalLevel::Trapping),
            4 => Some(ThermalLevel::Sleeping),
            _ => None,
        }
    }
}

/// Why a platform read or write failed: an IOKit `IOReturn`, or the errno of a file call (the DEV
/// fake files). The helper's log prints either as `0x%08x` ([`Fault::code`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fault {
    /// An IOKit result code.
    IoReturn(IoReturn),
    /// An errno.
    Errno(i32),
}

impl Fault {
    /// The code the helper logs and passes to its state machine: the `IOReturn` bits, or the
    /// errno.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Fault::IoReturn(c) => c.bits(),
            Fault::Errno(e) => e.cast_unsigned(),
        }
    }

    /// The errno of an I/O error (0 when it has none).
    #[must_use]
    pub fn of_io(e: &std::io::Error) -> Fault {
        Fault::Errno(e.raw_os_error().unwrap_or(0))
    }
}

impl From<IoReturn> for Fault {
    fn from(c: IoReturn) -> Fault {
        Fault::IoReturn(c)
    }
}

#[cfg(test)]
mod tests {
    use super::{Fault, IoReturn, ThermalLevel};

    #[test]
    fn sec6_2_thermal_levels_and_names() {
        let table = [
            (0, "nominal"),
            (1, "moderate"),
            (2, "heavy"),
            (3, "trapping"),
            (4, "sleeping"),
        ];
        for (state, name) in table {
            let level = ThermalLevel::from_state(state).unwrap();
            assert_eq!(level.name(), name);
            assert_eq!(ThermalLevel::from_name(name), Some(level));
        }
        assert_eq!(ThermalLevel::from_state(5), None);
        assert_eq!(ThermalLevel::from_name("Sleeping"), None);
        assert_eq!(ThermalLevel::from_name(""), None);
    }

    #[test]
    fn fault_codes_keep_their_bits() {
        assert_eq!(Fault::from(IoReturn::NOT_PRIVILEGED).code(), 0xe000_02c1);
        assert_eq!(Fault::Errno(libc::EINVAL).code(), 22);
        let e = std::io::Error::from_raw_os_error(libc::ENOSPC);
        assert_eq!(Fault::of_io(&e), Fault::Errno(libc::ENOSPC));
    }
}

//! `RootDomain`: one snapshot of the `IOPMrootDomain` registry entry's property table, from which
//! `SleepDisabled`, `AppleClamshellState` and `AppleClamshellCausesSleep` are decoded (`CFBoolean`,
//! absent, wrong type), and `sleep_disabled()`, the single-value shortcut.

use objc2_core_foundation::{CFBoolean, CFType};

use crate::error::{Error, ErrorKind};
use crate::sys;

const OPERATION: &str = "IORegistryEntryCreateCFProperties(IOPMrootDomain)";

/// The power-management facts of the `IOPMrootDomain` registry entry, read without root from one
/// snapshot of its property table: the real `SleepDisabled` setting and the lid (clamshell) state.
/// Each accessor answers from that one snapshot, so the values are consistent with each other;
/// call [`RootDomain::read`] again for fresh values.
///
/// # Private API
/// None of the three keys is in the public SDK headers. `AppleClamshellState` and
/// `AppleClamshellCausesSleep` are what `ioreg -n IOPMrootDomain` and `pmset` show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootDomain {
    sleep_disabled: Result<bool, Error>,
    clamshell_closed: Option<bool>,
    clamshell_causes_sleep: Option<bool>,
}

impl RootDomain {
    /// Reads the properties: one `IOServiceGetMatchingService` and one
    /// `IORegistryEntryCreateCFProperties` snapshot of the entry's whole property table.
    ///
    /// # Errors
    /// [`ErrorKind::NotFound`] (code `None`) if `IOPMrootDomain` cannot be found; the
    /// `kern_return_t` if the snapshot fails.
    pub fn read() -> Result<RootDomain, Error> {
        let [sleep, closed, causes] = sys::root_domain_properties(
            [
                "SleepDisabled",
                "AppleClamshellState",
                "AppleClamshellCausesSleep",
            ],
            OPERATION,
        )?;
        Ok(RootDomain {
            sleep_disabled: decode_setting(sleep.as_deref()),
            clamshell_closed: boolean(closed.as_deref()),
            clamshell_causes_sleep: boolean(causes.as_deref()),
        })
    }

    /// A value with these facts, for tests of code that takes a `RootDomain`.
    #[must_use]
    pub const fn new(
        sleep_disabled: bool,
        clamshell_closed: Option<bool>,
        clamshell_causes_sleep: Option<bool>,
    ) -> RootDomain {
        RootDomain {
            sleep_disabled: Ok(sleep_disabled),
            clamshell_closed,
            clamshell_causes_sleep,
        }
    }

    /// The real `SleepDisabled` setting (what `pmset disablesleep` writes). An absent key means
    /// "not written since boot": `false`.
    ///
    /// # Errors
    /// [`ErrorKind::UnexpectedType`] if the value is not a `CFBoolean`.
    pub const fn sleep_disabled(&self) -> Result<bool, Error> {
        self.sleep_disabled
    }

    /// Whether the lid is closed (`AppleClamshellState`); `None` on Macs without a lid, or a value
    /// that is not a `CFBoolean`.
    #[must_use]
    pub const fn clamshell_closed(&self) -> Option<bool> {
        self.clamshell_closed
    }

    /// Whether closing the lid sleeps the Mac (`AppleClamshellCausesSleep`; false while an
    /// external display keeps a closed Mac awake on power); `None` on Macs without a lid.
    #[must_use]
    pub const fn clamshell_causes_sleep(&self) -> Option<bool> {
        self.clamshell_causes_sleep
    }
}

/// The real `SleepDisabled` setting (what `pmset disablesleep` writes), read without root from
/// the `IOPMrootDomain` registry entry: [`RootDomain::read`] then
/// [`RootDomain::sleep_disabled`]. An absent key means "not written since boot": `false`.
///
/// # Errors
/// `ErrorKind::UnexpectedType` if the value is not a `CFBoolean`; `ErrorKind::NotFound` (code
/// `None`) if `IOPMrootDomain` cannot be found.
///
/// # Private API
/// The key is not in the public SDK headers.
pub fn sleep_disabled() -> Result<bool, Error> {
    RootDomain::read()?.sleep_disabled()
}

/// A `CFBoolean` is its value, an absent key is `false`, anything else is `UnexpectedType`.
fn decode_setting(value: Option<&CFType>) -> Result<bool, Error> {
    match value {
        None => Ok(false),
        Some(v) => {
            boolean(Some(v)).ok_or(Error::without_code(OPERATION, ErrorKind::UnexpectedType))
        }
    }
}

/// A `CFBoolean`'s value; `None` when absent or of another type.
fn boolean(value: Option<&CFType>) -> Option<bool> {
    value?.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool)
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CFNumber, CFRetained, CFString};

    use super::*;

    #[test]
    fn l9_sleep_disabled_decode() {
        assert_eq!(decode_setting(Some(CFBoolean::new(true))), Ok(true));
        assert_eq!(decode_setting(Some(CFBoolean::new(false))), Ok(false));
        assert_eq!(decode_setting(None), Ok(false));
        let wrong: [CFRetained<CFType>; 2] = [
            CFNumber::new_i32(1).into(),
            CFString::from_str("true").into(),
        ];
        for v in wrong {
            let err = decode_setting(Some(&v)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::UnexpectedType);
            assert_eq!(err.code(), None);
            assert_eq!(
                err.to_string(),
                "IORegistryEntryCreateCFProperties(IOPMrootDomain): unexpected value type"
            );
            assert_eq!(boolean(Some(&v)), None);
        }
    }

    #[test]
    fn clamshell_decode() {
        assert_eq!(boolean(Some(CFBoolean::new(true))), Some(true));
        assert_eq!(boolean(Some(CFBoolean::new(false))), Some(false));
        assert_eq!(boolean(None), None);
        let d = RootDomain::new(true, Some(false), None);
        assert_eq!(d.sleep_disabled(), Ok(true));
        assert_eq!(d.clamshell_closed(), Some(false));
        assert_eq!(d.clamshell_causes_sleep(), None);
    }
}

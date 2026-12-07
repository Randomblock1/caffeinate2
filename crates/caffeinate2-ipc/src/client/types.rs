//! The client's public data types: `HoldOptions` with its defaults, `HoldEvent`, `EndReason`,
//! `ClientError`, `HelperStatus`, `Verdict`, `Elevation`, `InstallOutcome` and `InstallError`.
//! Pure, so the tray reducer and `caff` can be written against them before the client runs.

use std::fmt;
use std::time::Duration;

pub use crate::proto::Limit;
use crate::proto::{DEFAULT_FLOOR, Greeting, PROTO, Status};

/// What a hold asks the helper for. The defaults equal the settings file's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldOptions {
    /// End the hold after this long, measured on `CLOCK_MONOTONIC_RAW` (counts sleep).
    pub deadline: Option<Duration>,
    /// Battery percent 0..=100 at or below which the hold steps aside on battery; 0 = no floor.
    pub battery_floor: u8,
    /// Step aside at `sleeping` thermal pressure.
    pub thermal: bool,
    /// A limit pauses the hold instead of ending it, and the helper resumes it.
    pub resume: bool,
    /// The program's pid when known before HOLD; display only.
    pub on_behalf_of: Option<i32>,
    /// The hold's name; the client cuts it to 64 bytes at a char boundary.
    pub name: Option<String>,
    /// The program key of an App Watcher hold; `None` for a session hold. One the grammar
    /// refuses (over 256 bytes, or with a control character) is left out.
    pub program: Option<String>,
}

impl Default for HoldOptions {
    fn default() -> HoldOptions {
        HoldOptions {
            deadline: None,
            battery_floor: DEFAULT_FLOOR,
            thermal: true,
            resume: true,
            on_behalf_of: None,
            name: None,
            program: None,
        }
    }
}

/// What a live hold reports to its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldEvent {
    /// `SleepDisabled` is set for this hold, by the helper or externally.
    Active,
    /// A limit paused the hold (`resume`); the Mac may sleep.
    Paused(Limit),
    /// The connection dropped and the client is reconnecting.
    Reconnecting,
    /// The hold is over; nothing follows.
    Ended(EndReason),
    /// The helper refused the hold when it was first asked for, or did not answer in time;
    /// nothing follows.
    Refused(ClientError),
}

/// Why a hold ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndReason {
    /// The deadline elapsed, possibly while reconnecting.
    Deadline,
    /// The battery floor, without `resume`.
    Battery,
    /// The heat rule, without `resume`.
    Thermal,
    /// `SleepDisabled` was cleared outside caffeinate2. No automatic re-hold may follow.
    Override,
    /// `Ended{reason: "error:<token>"}`: the OS refused.
    Error(String),
    /// The helper went away and reconnecting failed, or it came back incompatible.
    HelperGone,
}

/// Why a client call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// No socket: the helper is not installed or not loaded.
    NotInstalled,
    /// The socket refuses connections although the helper is installed.
    NotRunning,
    /// `EACCES` at connect, or refusal 7 `forbidden`.
    NotAdmin,
    /// The greeting is not ours, its `PROTO` is not this client's, or it comes from the other
    /// instance's helper (a DEV helper to a release client, or PROD to a debug one).
    Incompatible {
        /// The server's `PROTO`, or 0 for a greeting that is not ours.
        proto: u32,
    },
    /// No greeting, answer to `Acquire` or status in time.
    Timeout,
    /// A refusal `{code, message}`: 3 battery, 4 thermal, 8 unavailable, 11 unsupported, or a code
    /// this client does not know.
    Refused { code: u32, name: String },
    /// Another I/O failure, with its text for the error message.
    Io(String),
}

/// A clause for "caff: …" or a dialog: what went wrong, without advice. A protocol mismatch names
/// both protocols, since only a reinstall from the matching build fixes it.
impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NotInstalled => f.write_str("the caffeinate2 helper is not installed"),
            ClientError::NotRunning => {
                f.write_str("the caffeinate2 helper is installed but not running")
            }
            ClientError::NotAdmin => {
                f.write_str("the caffeinate2 helper is only available to administrators")
            }
            ClientError::Incompatible { proto: 0 } => {
                f.write_str("something other than the caffeinate2 helper answers on its socket")
            }
            ClientError::Incompatible { proto } if *proto == PROTO => f.write_str(
                "the helper on this socket belongs to the other build (release or development)",
            ),
            ClientError::Incompatible { proto } => write!(
                f,
                "the installed helper speaks protocol {proto}, but this build needs protocol \
                 {PROTO}"
            ),
            ClientError::Timeout => f.write_str("the caffeinate2 helper did not answer in time"),
            ClientError::Refused { code, name } => {
                write!(f, "the caffeinate2 helper refused ({name}, code {code})")
            }
            ClientError::Io(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for ClientError {}

/// A status with the greeting it came after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperStatus {
    pub greeting: Greeting,
    pub status: Status,
}

/// The client's verdict on the installed helper, without root and without prompting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// Connect gives `ENOENT` and there is no plist.
    NotInstalled,
    /// Connect fails although the plist is present, or the helper greeted but then timed out,
    /// refused with a code other than 7, or failed with an I/O error.
    NotRunning,
    /// `EACCES` or refusal 7.
    NotAdmin,
    /// The greeting is not ours, its `PROTO` is not this client's, or it comes from the other instance's
    /// helper.
    Incompatible,
    /// The helper works but its build id differs from this client's (`proto::BUILD_ID`), and an
    /// install source exists to replace it.
    Stale,
    /// The helper's build id is this client's.
    Current,
    /// The helper works, and the install source was not found.
    Unknown,
}

/// How `install` and `uninstall` get root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elevation {
    /// `sudo` in the terminal (`caff`).
    Terminal,
    /// The macOS administrator dialog through `osascript` (the tray).
    AdminDialog,
}

/// What `install` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The helper was installed or replaced.
    Installed,
    /// The installed helper was already this build; nothing was asked or changed.
    AlreadyCurrent,
}

/// Why `install` or `uninstall` failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// The administrator dialog was dismissed (`osascript` error -128).
    Cancelled,
    /// The installer ran and failed.
    Failed {
        /// Its exit status.
        status: i32,
        /// Its last line on stderr.
        message: String,
    },
    /// A client step before the installer ran failed.
    Client(ClientError),
}

#[cfg(test)]
mod tests {
    use super::{ClientError, HoldOptions};
    use crate::proto::PROTO;

    // The defaults: no deadline, battery floor 15, thermal on, resume.
    #[test]
    fn sec11_2_hold_options_default() {
        let d = HoldOptions::default();
        assert_eq!(d.deadline, None);
        assert_eq!(d.battery_floor, 15);
        assert!(d.thermal);
        assert!(d.resume);
        assert_eq!(d.on_behalf_of, None);
        assert_eq!(d.name, None);
    }

    // A protocol mismatch names both sides; the other cases read as clauses.
    #[test]
    fn client_errors_read_as_clauses() {
        let old = ClientError::Incompatible { proto: PROTO - 1 };
        assert_eq!(
            old.to_string(),
            format!(
                "the installed helper speaks protocol {}, but this build needs protocol {PROTO}",
                PROTO - 1
            )
        );
        assert!(
            ClientError::Incompatible { proto: PROTO }
                .to_string()
                .contains("other build")
        );
        assert!(
            ClientError::Incompatible { proto: 0 }
                .to_string()
                .starts_with("something other than")
        );
        assert_eq!(ClientError::Io("reset".into()).to_string(), "reset");
    }
}

//! `assertion_specs(plan, utility_pid) -> Vec<Spec>`: Apple's names, reason and Details string
//! (UTF-8, cut to Apple's 127 bytes at a char boundary), the per-flag kinds in `Kind::ALL` order
//! with `-u`'s 5 s default on the `UserIsActive` assertion alone, and the on-behalf-of rule. Pure.

use std::os::unix::ffi::OsStrExt;

use caffeinate2_sys::kind::{self, Kind};

use super::parse::DropInPlan;

/// `AssertName` of every drop-in assertion (Apple's `kAssertionNameString`).
pub const NAME: &str = "caffeinate command-line tool";
/// `HumanReadableReason` (Apple's `kHumanReadableReason`).
pub const REASON: &str = "THE CAFFEINATE TOOL IS PREVENTING SLEEP.";
/// `BundlePath` (Apple's `kLocalizationBundlePath`).
pub const BUNDLE: &str = "/System/Library/CoreServices/powerd.bundle";
/// The longest Details string, in bytes: Apple's `char assertionDetails[128]`.
pub const DETAILS_MAX: usize = 127;
/// `-u`'s timeout when `-t` gives none: a user-active assertion without one would keep the
/// display awake forever.
pub const USER_ACTIVE_DEFAULT: f64 = 5.0;

/// One assertion to create, as the arguments of libcaff's `Builder` call:
/// `Builder::new(name).details(details).human_readable_reason(reason, bundle).timeout(timeout)
/// .acquire(kind)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub kind: Kind,
    pub name: &'static str,
    pub details: String,
    pub reason: &'static str,
    pub bundle: &'static str,
    /// Seconds; `0.0` means no `TimeoutSeconds`.
    pub timeout: f64,
}

/// The assertions Apple's `createAssertions` makes for `plan`, in creation order.
///
/// `utility_pid` is the holder's `getppid()`, the utility; it is printed only when the plan has
/// a utility, and a missing one prints as 0.
#[must_use]
pub fn assertion_specs(plan: &DropInPlan, utility_pid: Option<i32>) -> Vec<Spec> {
    let details = details(plan, utility_pid);
    #[expect(
        clippy::cast_precision_loss,
        reason = "at most MAX_TIMEOUT, about 2^33 s: exact in f64"
    )]
    let timeout = plan.timeout as f64;
    // Apple's `assertionMap`: creation order, which is also `Kind::ALL`'s.
    Kind::ALL
        .iter()
        .filter(|&&kind| plan.flags & kind::info(kind).dropin_bit != 0)
        .map(|&kind| Spec {
            kind,
            name: NAME,
            details: details.clone(),
            reason: REASON,
            bundle: BUNDLE,
            timeout: if kind == Kind::UserActive && plan.timeout == 0 {
                USER_ACTIVE_DEFAULT
            } else {
                timeout
            },
        })
        .collect()
}

/// The pid to set as `AssertionOnBehalfOfPID` after each creation: the `-w` pid, only without a
/// utility (Apple's `!progname && waitforpid`).
#[must_use]
pub fn on_behalf_of(plan: &DropInPlan) -> Option<i32> {
    (plan.utility.is_none() && plan.waitforpid != 0).then_some(plan.waitforpid)
}

fn details(plan: &DropInPlan, utility_pid: Option<i32>) -> String {
    let wait = plan.waitforpid;
    let secs = plan.timeout;
    let mut text = match &plan.utility {
        Some(utility) => format!(
            "caffeinate asserting on behalf of '{}' (pid {})",
            String::from_utf8_lossy(utility[0].as_bytes()),
            utility_pid.unwrap_or(0)
        ),
        None if wait != 0 && secs != 0 => {
            format!("caffeinate asserting on behalf of Process ID {wait} for {secs} secs")
        }
        None if wait != 0 => format!("caffeinate asserting on behalf of Process ID {wait}"),
        None if secs != 0 => format!("caffeinate asserting for {secs} secs"),
        None => "caffeinate asserting forever".to_owned(),
    };
    let mut end = text.len().min(DETAILS_MAX);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use super::super::parse::{DropInParse, parse_dropin};
    use super::*;

    /// The plan of `caffeinate2 <args>`.
    fn plan(args: &[&str]) -> DropInPlan {
        let line: Vec<OsString> = std::iter::once("caffeinate2")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect();
        match parse_dropin(&line) {
            DropInParse::Run(plan) => plan,
            other @ DropInParse::Exit { .. } => panic!("{args:?}: {other:?}"),
        }
    }

    /// The expected list: one `(kind, timeout)` per assertion, all with `details`.
    fn specs(details: &str, kinds: &[(Kind, f64)]) -> Vec<Spec> {
        kinds
            .iter()
            .map(|&(kind, timeout)| Spec {
                kind,
                name: "caffeinate command-line tool",
                details: details.to_owned(),
                reason: "THE CAFFEINATE TOOL IS PREVENTING SLEEP.",
                bundle: "/System/Library/CoreServices/powerd.bundle",
                timeout,
            })
            .collect()
    }

    const FOREVER: &str = "caffeinate asserting forever";
    const NONE: f64 = 0.0;

    #[test]
    fn a01_idle() {
        let plan = plan(&["-i"]);
        assert_eq!(
            assertion_specs(&plan, None),
            specs(FOREVER, &[(Kind::IdleSystemSleep, NONE)])
        );
        assert_eq!(on_behalf_of(&plan), None);
    }

    #[test]
    fn a02_every_flag_only_user_active_gets_five_seconds() {
        // Apple's tool gives the disk assertion 5 s too (its `-u` default leaks into every
        // later kind); here only `UserIsActive` gets it.
        assert_eq!(
            assertion_specs(&plan(&["-dimsu"]), None),
            specs(
                FOREVER,
                &[
                    (Kind::IdleSystemSleep, NONE),
                    (Kind::IdleDisplaySleep, NONE),
                    (Kind::SystemSleep, NONE),
                    (Kind::UserActive, 5.0),
                    (Kind::DiskIdle, NONE),
                ]
            )
        );
        assert_eq!(
            assertion_specs(&plan(&["-mu"]), None),
            specs(FOREVER, &[(Kind::UserActive, 5.0), (Kind::DiskIdle, NONE)])
        );
    }

    #[test]
    fn a03_user_alone_gets_five_seconds() {
        assert_eq!(
            assertion_specs(&plan(&["-u"]), None),
            specs(FOREVER, &[(Kind::UserActive, 5.0)])
        );
        assert_eq!(
            assertion_specs(&plan(&["-u", "-t", "0"]), None),
            specs(FOREVER, &[(Kind::UserActive, 5.0)])
        );
    }

    #[test]
    fn a04_display_before_user_keeps_no_timeout() {
        assert_eq!(
            assertion_specs(&plan(&["-du"]), None),
            specs(
                FOREVER,
                &[(Kind::IdleDisplaySleep, NONE), (Kind::UserActive, 5.0)]
            )
        );
    }

    #[test]
    fn a05_explicit_timeout_wins_over_five() {
        assert_eq!(
            assertion_specs(&plan(&["-mu", "-t", "3"]), None),
            specs(
                "caffeinate asserting for 3 secs",
                &[(Kind::UserActive, 3.0), (Kind::DiskIdle, 3.0)]
            )
        );
    }

    #[test]
    fn unit_timeouts_are_seconds_in_details() {
        assert_eq!(
            assertion_specs(&plan(&["-t", "10m"]), None),
            specs(
                "caffeinate asserting for 600 secs",
                &[(Kind::IdleSystemSleep, 600.0)]
            )
        );
    }

    #[test]
    fn lid_closed_alone_has_no_assertion() {
        assert_eq!(assertion_specs(&plan(&["-e"]), None), Vec::new());
        assert_eq!(
            assertion_specs(&plan(&["-e", "-d"]), None),
            specs(FOREVER, &[(Kind::IdleDisplaySleep, NONE)])
        );
    }

    #[test]
    fn a08_wait_with_timeout() {
        let plan = plan(&["-w", "99", "-t", "4"]);
        assert_eq!(
            assertion_specs(&plan, None),
            specs(
                "caffeinate asserting on behalf of Process ID 99 for 4 secs",
                &[(Kind::IdleSystemSleep, 4.0)]
            )
        );
        assert_eq!(on_behalf_of(&plan), Some(99));
    }

    #[test]
    fn a09_wait_without_timeout() {
        let plan = plan(&["-u", "-w", "99"]);
        assert_eq!(
            assertion_specs(&plan, None),
            specs(
                "caffeinate asserting on behalf of Process ID 99",
                &[(Kind::UserActive, 5.0)]
            )
        );
        assert_eq!(on_behalf_of(&plan), Some(99));
    }

    #[test]
    fn a10_utility() {
        let plan = plan(&["-t", "3", "make", "-j8"]);
        assert_eq!(
            assertion_specs(&plan, Some(4242)),
            specs(
                "caffeinate asserting on behalf of 'make' (pid 4242)",
                &[(Kind::IdleSystemSleep, 3.0)]
            )
        );
        assert_eq!(on_behalf_of(&plan), None);
    }

    #[test]
    fn a10_wait_is_ignored_with_a_utility() {
        let plan = plan(&["-w", "99", "make"]);
        assert_eq!(
            assertion_specs(&plan, Some(4242)),
            specs(
                "caffeinate asserting on behalf of 'make' (pid 4242)",
                &[(Kind::IdleSystemSleep, NONE)]
            )
        );
        assert_eq!(on_behalf_of(&plan), None);
    }

    #[test]
    fn a11_details_truncated_to_127_bytes() {
        let name = "n".repeat(200);
        let details = &assertion_specs(&plan(&[&name]), Some(1))[0].details;
        let prefix = "caffeinate asserting on behalf of '";
        assert_eq!(details.len(), 127);
        assert_eq!(
            *details,
            format!("{prefix}{}", "n".repeat(127 - prefix.len()))
        );
    }

    #[test]
    fn a11_truncation_never_cuts_a_character() {
        // The 35-byte prefix leaves 92 bytes: `x` and 45 whole `é` (2 bytes each) fill 91; the
        // 46th `é` would end at byte 128, so it is left out whole.
        let name = format!("x{}", "é".repeat(60));
        let details = &assertion_specs(&plan(&[&name]), Some(1))[0].details;
        assert_eq!(
            *details,
            format!("caffeinate asserting on behalf of 'x{}", "é".repeat(45))
        );
        assert_eq!(details.len(), 126);
    }

    #[test]
    fn utf8_utility_names_read_as_utf8() {
        // Apple's tool decodes the bytes as Mac OS Roman, so "café" shows as "caf√©".
        assert_eq!(
            assertion_specs(&plan(&["café"]), Some(7))[0].details,
            "caffeinate asserting on behalf of 'café' (pid 7)"
        );
        let bytes = DropInPlan {
            utility: Some(vec![OsString::from_vec(b"m\xffke".to_vec())]),
            ..plan(&[])
        };
        assert_eq!(
            assertion_specs(&bytes, Some(7))[0].details,
            "caffeinate asserting on behalf of 'm\u{fffd}ke' (pid 7)"
        );
    }
}

//! Inspecting assertions: `AssertionInfo` and `snapshot()` over `IOPMCopyAssertionsByProcess`, with
//! the pure decode of the untyped dictionary and the `CFAbsoluteTime` conversion.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use objc2_core_foundation::{CFDate, CFNumber, CFRetained, CFString, Type};

use crate::assertion::{Kind, ON_BEHALF_OF_KEY};
use crate::cf::Plist;
use crate::error::Error;
use crate::sys;

/// Seconds from the Unix epoch to the CoreFoundation epoch (2001-01-01 00:00:00 UTC).
const CF_EPOCH_SECS: u64 = 978_307_200;

/// One assertion as `powerd` reports it. Fields are `None` when the key is absent.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct AssertionInfo {
    /// Process that created it (the by-process dictionary key; equals `AssertPID`).
    pub pid: i32,
    /// `AssertionId`: the creator's `IOPMAssertionID`.
    pub id: Option<u32>,
    /// `AssertionTrueType` (normalised by powerd), else `AssertType`. Raw string, never empty
    /// (entries without either key are skipped).
    ///
    /// # Private API
    /// The `AssertionTrueType` key is not in the public SDK headers. If powerd stops sending it,
    /// this falls back to `AssertType`.
    pub type_name: String,
    /// `type_name` parsed with [`Kind::from_iokit_type`].
    pub kind: Option<Kind>,
    /// `AssertLevel != 0` (powerd reports 255 for on). Off assertions are still listed.
    pub active: bool,
    /// `AssertName` ("" if absent).
    pub name: String,
    /// `Details`.
    pub details: Option<String>,
    /// `HumanReadableReason` (unlocalized).
    pub human_readable_reason: Option<String>,
    /// `Process Name` as powerd recorded it.
    pub process_name: Option<String>,
    /// `AssertionOnBehalfOfPID` when > 0. Unauthenticated (see
    /// [`Builder::on_behalf_of`](crate::Builder::on_behalf_of)).
    ///
    /// # Private API
    /// The key is not in the public SDK headers.
    pub on_behalf_of_pid: Option<i32>,
    /// `BundlePath`: the creator's *localization* bundle for `human_readable_reason`. Apple's
    /// `caffeinate` reports `/System/Library/CoreServices/powerd.bundle`. Never an attribution signal.
    pub bundle_path: Option<PathBuf>,
    /// `AssertStartWhen` (`CFDate`) converted to `SystemTime`.
    pub created: Option<SystemTime>,
    /// `TimeoutSeconds` as sent by the creator (raw; may be negative). `None` when absent or 0.
    pub timeout_seconds: Option<f64>,
    /// `TimeoutAction`, raw (e.g. `"TimeoutActionRelease"`).
    pub timeout_action: Option<String>,
}

impl AssertionInfo {
    /// An active assertion of `pid` with this type string (its `kind` parsed from it) and every
    /// other field empty: no id, name `""`, and `None` elsewhere. For callers and tests that build
    /// assertions themselves; set the public fields to fill in the rest. [`snapshot`] reads the
    /// real ones.
    #[must_use]
    pub fn new(pid: i32, type_name: impl Into<String>) -> AssertionInfo {
        let type_name = type_name.into();
        AssertionInfo {
            pid,
            id: None,
            kind: Kind::from_iokit_type(&type_name),
            type_name,
            active: true,
            name: String::new(),
            details: None,
            human_readable_reason: None,
            process_name: None,
            on_behalf_of_pid: None,
            bundle_path: None,
            created: None,
            timeout_seconds: None,
            timeout_action: None,
        }
    }
}

/// Every assertion on the system (`IOPMCopyAssertionsByProcess`), including this process's,
/// sorted by `(pid, id)`. Filtering is the caller's job.
///
/// An empty list can also mean `powerd` did not answer: IOKit reports success with no
/// dictionary when the request to `powerd` fails (`IOKitUser` `pwr_mgt.subproj/IOPMAssertions.c`,
/// `_copyPMServerObject`).
///
/// # Errors
/// The `IOReturn` of a failed `IOPMCopyAssertionsByProcess`, in practice only
/// `kIOReturnNotFound` when IOKit cannot connect to `powerd`.
pub fn snapshot() -> Result<Vec<AssertionInfo>, Error> {
    match sys::copy_assertions_by_process() {
        Ok(Some(by_pid)) => Ok(decode(&by_pid)),
        Ok(None) => Ok(Vec::new()),
        Err(code) => Err(Error::io_return("IOPMCopyAssertionsByProcess", code)),
    }
}

/// The dictionary keys [`decode`] looks up, made once per snapshot rather than once per lookup.
/// Each wraps its `'static` bytes without copying them.
struct Keys {
    true_type: CFRetained<CFString>,
    assert_type: CFRetained<CFString>,
    id: CFRetained<CFString>,
    level: CFRetained<CFString>,
    name: CFRetained<CFString>,
    details: CFRetained<CFString>,
    reason: CFRetained<CFString>,
    process: CFRetained<CFString>,
    on_behalf_of: CFRetained<CFString>,
    bundle: CFRetained<CFString>,
    started: CFRetained<CFString>,
    timeout: CFRetained<CFString>,
    timeout_action: CFRetained<CFString>,
}

impl Keys {
    fn new() -> Keys {
        let key = CFString::from_static_str;
        Keys {
            true_type: key("AssertionTrueType"),
            assert_type: key("AssertType"),
            id: key("AssertionId"),
            level: key("AssertLevel"),
            name: key("AssertName"),
            details: key("Details"),
            reason: key("HumanReadableReason"),
            process: key("Process Name"),
            on_behalf_of: key(ON_BEHALF_OF_KEY),
            bundle: key("BundlePath"),
            started: key("AssertStartWhen"),
            timeout: key("TimeoutSeconds"),
            timeout_action: key("TimeoutAction"),
        }
    }
}

/// Decode the by-process dictionary (pid `CFNumber` → `CFArray` of assertion `CFDictionary`). Anything
/// of an unexpected shape is skipped or becomes `None`; nothing panics.
pub(crate) fn decode(by_pid: &Plist) -> Vec<AssertionInfo> {
    let keys = Keys::new();
    let mut out = Vec::new();
    for (key, list) in by_pid.entries().unwrap_or_default() {
        let Some(pid) = key.as_type::<CFNumber>().and_then(CFNumber::as_i32) else {
            continue;
        };
        for entry in list.elements().unwrap_or_default() {
            if let Some(info) = decode_one(pid, &entry, &keys) {
                out.push(info);
            }
        }
    }
    out.sort_by_key(|a| (a.pid, a.id));
    out
}

fn decode_one(pid: i32, d: &Plist, keys: &Keys) -> Option<AssertionInfo> {
    let d = d.dictionary()?;
    let string = |key: &CFString| {
        d.get(key)
            .and_then(|v| v.as_type::<CFString>().map(ToString::to_string))
    };
    let number = |key: &CFString| {
        d.get(key)
            .and_then(|v| v.as_type::<CFNumber>().map(Type::retain))
    };
    let type_name = string(&keys.true_type)
        .filter(|s| !s.is_empty())
        .or_else(|| string(&keys.assert_type))
        .filter(|s| !s.is_empty())?;
    Some(AssertionInfo {
        pid,
        id: number(&keys.id)
            .and_then(|n| n.as_i64())
            .and_then(|n| u32::try_from(n).ok()),
        kind: Kind::from_iokit_type(&type_name),
        type_name,
        active: number(&keys.level)
            .and_then(|n| n.as_i64())
            .is_none_or(|level| level != 0),
        name: string(&keys.name).unwrap_or_default(),
        details: string(&keys.details),
        human_readable_reason: string(&keys.reason),
        process_name: string(&keys.process),
        on_behalf_of_pid: number(&keys.on_behalf_of)
            .and_then(|n| n.as_i32())
            .filter(|&p| p > 0),
        bundle_path: string(&keys.bundle).map(PathBuf::from),
        created: d
            .get(&keys.started)
            .and_then(|v| v.as_type::<CFDate>().map(CFDate::absolute_time))
            .and_then(from_cf_absolute_time),
        timeout_seconds: number(&keys.timeout)
            .and_then(|n| n.as_f64())
            .filter(|&t| t != 0.0),
        timeout_action: string(&keys.timeout_action),
    })
}

/// `CFAbsoluteTime` (seconds since 2001-01-01 UTC) as `SystemTime`; negative or NaN is `None`.
pub(crate) fn from_cf_absolute_time(t: f64) -> Option<SystemTime> {
    if t.is_nan() || t < 0.0 {
        return None;
    }
    let since_cf_epoch = Duration::try_from_secs_f64(t).ok()?;
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(CF_EPOCH_SECS))?
        .checked_add(since_cf_epoch)
}

/// Internal: lets the benches [`decode`] a dictionary built here, without powerd. Not part of the
/// API.
#[cfg(feature = "__bench")]
#[doc(hidden)]
pub mod bench {
    use super::AssertionInfo;
    use crate::cf::Plist;
    use crate::cf::build::{array, date, dict, double, int, object, string};

    /// A by-process dictionary shaped like the one powerd sends.
    #[derive(Debug)]
    pub struct ByPid(Plist);

    /// `processes` pids holding `per_process` assertions each, every one with the properties a
    /// `caffeinate` assertion has.
    #[must_use]
    pub fn by_pid(processes: i64, per_process: i64) -> ByPid {
        let entry = |pid: i64, id: i64| {
            object(vec![
                ("AssertLevel", int(255)),
                ("AssertName", string("caffeinate command-line tool")),
                ("AssertPID", int(pid)),
                ("AssertStartWhen", date(817_006_625.5)),
                ("AssertType", string("PreventUserIdleSystemSleep")),
                ("AssertionId", int(id)),
                ("AssertionTrueType", string("PreventUserIdleSystemSleep")),
                ("Details", string("caffeinate asserting forever")),
                (
                    "HumanReadableReason",
                    string("THE CAFFEINATE TOOL IS PREVENTING SLEEP."),
                ),
                ("Process Name", string("caffeinate")),
                ("TimeoutAction", string("TimeoutActionRelease")),
                ("TimeoutSeconds", double(2.9)),
            ])
        };
        let pairs: Vec<(Plist, Plist)> = (1..=processes)
            .map(|pid| {
                let list: Vec<Plist> = (0..per_process)
                    .map(|n| entry(pid, pid * 1000 + n))
                    .collect();
                (int(pid), array(&list))
            })
            .collect();
        ByPid(dict(&pairs))
    }

    /// [`super::snapshot`]'s decoding of `by_pid`.
    #[must_use]
    pub fn decode(by_pid: &ByPid) -> Vec<AssertionInfo> {
        super::decode(&by_pid.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cf::build::{array, boolean, date, dict, double, int, object, string};

    fn apple_entry(id: i64) -> Plist {
        object(vec![
            ("AssertLevel", int(255)),
            ("AssertName", string("caffeinate command-line tool")),
            ("AssertPID", int(4242)),
            ("AssertStartWhen", date(817_006_625.5)),
            ("AssertType", string("PreventUserIdleSystemSleep")),
            ("AssertionId", int(id)),
            ("AssertionTrueType", string("PreventUserIdleSystemSleep")),
            ("AssertionOnBehalfOfPID", int(99)),
            ("Details", string("caffeinate asserting forever")),
            (
                "HumanReadableReason",
                string("THE CAFFEINATE TOOL IS PREVENTING SLEEP."),
            ),
            (
                "BundlePath",
                string("/System/Library/CoreServices/powerd.bundle"),
            ),
            ("Process Name", string("caffeinate")),
            ("TimeoutAction", string("TimeoutActionRelease")),
            ("TimeoutSeconds", double(2.9)),
        ])
    }

    #[test]
    fn l3_decode_full_entry() {
        let by_pid = dict(&[(int(4242), array(&[apple_entry(36433)]))]);
        let got = decode(&by_pid);
        assert_eq!(
            got,
            vec![AssertionInfo {
                pid: 4242,
                id: Some(36433),
                type_name: "PreventUserIdleSystemSleep".to_owned(),
                kind: Some(Kind::IdleSystemSleep),
                active: true,
                name: "caffeinate command-line tool".to_owned(),
                details: Some("caffeinate asserting forever".to_owned()),
                human_readable_reason: Some("THE CAFFEINATE TOOL IS PREVENTING SLEEP.".to_owned()),
                process_name: Some("caffeinate".to_owned()),
                on_behalf_of_pid: Some(99),
                bundle_path: Some(PathBuf::from("/System/Library/CoreServices/powerd.bundle")),
                created: Some(
                    SystemTime::UNIX_EPOCH
                        + Duration::from_secs(1_795_313_825)
                        + Duration::from_millis(500)
                ),
                timeout_seconds: Some(2.9),
                timeout_action: Some("TimeoutActionRelease".to_owned()),
            }]
        );
    }

    #[test]
    fn l3_decode_minimal_entry_and_type_fallback() {
        let entry = object(vec![("AssertType", string("NoDisplaySleepAssertion"))]);
        let got = decode(&dict(&[(int(7), array(&[entry]))]));
        assert_eq!(got.len(), 1);
        let a = &got[0];
        assert_eq!(*a, AssertionInfo::new(7, "NoDisplaySleepAssertion"));
        assert_eq!(a.pid, 7);
        assert_eq!(a.id, None);
        assert_eq!(a.type_name, "NoDisplaySleepAssertion");
        assert_eq!(a.kind, Some(Kind::IdleDisplaySleep));
        assert!(a.active);
        assert_eq!(a.name, "");
        assert_eq!(a.details, None);
        assert_eq!(a.process_name, None);
        assert_eq!(a.on_behalf_of_pid, None);
        assert_eq!(a.bundle_path, None);
        assert_eq!(a.created, None);
        assert_eq!(a.timeout_seconds, None);
        assert_eq!(a.timeout_action, None);
    }

    #[test]
    fn l3_decode_prefers_true_type_and_keeps_unknown_types() {
        let entry = object(vec![
            ("AssertType", string("NoIdleSleepAssertion")),
            ("AssertionTrueType", string("SomethingNew")),
        ]);
        let got = decode(&dict(&[(int(7), array(&[entry]))]));
        assert_eq!(got[0].type_name, "SomethingNew");
        assert_eq!(got[0].kind, None);
    }

    #[test]
    fn l3_decode_skips_entries_without_a_type_and_non_number_pids() {
        let no_type = object(vec![("AssertName", string("x"))]);
        let empty_type = object(vec![("AssertType", string(""))]);
        let wrong_type = object(vec![("AssertType", int(3))]);
        let good = object(vec![("AssertType", string("PreventDiskIdle"))]);
        let by_pid = dict(&[
            (
                int(1),
                array(&[no_type, empty_type, wrong_type, string("not a dict")]),
            ),
            (
                string("2"),
                array(&[object(vec![("AssertType", string("PreventDiskIdle"))])]),
            ),
            (
                double(3.5),
                array(&[object(vec![("AssertType", string("PreventDiskIdle"))])]),
            ),
            (int(4), string("not an array")),
            (int(5), array(&[good])),
        ]);
        let got = decode(&by_pid);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pid, 5);
        assert_eq!(decode(&string("not a dict")), []);
        assert_eq!(decode(&dict(&[])), []);
    }

    #[test]
    fn l3_decode_wrong_typed_values_are_none() {
        let entry = object(vec![
            ("AssertType", string("PreventDiskIdle")),
            ("AssertionId", string("12")),
            ("AssertLevel", string("0")),
            ("AssertName", int(1)),
            ("Details", int(1)),
            ("HumanReadableReason", boolean(true)),
            ("Process Name", array(&[])),
            ("AssertionOnBehalfOfPID", string("99")),
            ("BundlePath", int(1)),
            ("AssertStartWhen", double(1.0)),
            ("TimeoutSeconds", string("5")),
            ("TimeoutAction", int(0)),
        ]);
        let a = &decode(&dict(&[(int(9), array(&[entry]))]))[0];
        assert_eq!(a.id, None);
        assert!(a.active);
        assert_eq!(a.name, "");
        assert_eq!(a.details, None);
        assert_eq!(a.human_readable_reason, None);
        assert_eq!(a.process_name, None);
        assert_eq!(a.on_behalf_of_pid, None);
        assert_eq!(a.bundle_path, None);
        assert_eq!(a.created, None);
        assert_eq!(a.timeout_seconds, None);
        assert_eq!(a.timeout_action, None);
    }

    #[test]
    fn l3_decode_level_timeout_and_on_behalf_edges() {
        let entry = |level: i64, timeout: f64, obo: i64, id: i64| {
            object(vec![
                ("AssertType", string("PreventDiskIdle")),
                ("AssertLevel", int(level)),
                ("TimeoutSeconds", double(timeout)),
                ("AssertionOnBehalfOfPID", int(obo)),
                ("AssertionId", int(id)),
            ])
        };
        let got = decode(&dict(&[(
            int(9),
            array(&[
                entry(0, 0.0, 0, -1),
                entry(255, -1.0, -5, 1 << 40),
                entry(1, 1e-9, 1, 4_294_967_295),
            ]),
        )]));
        // Sorted by (pid, id): the two ids that do not fit a u32 come first, in array order.
        assert!(!got[0].active);
        assert_eq!(got[0].timeout_seconds, None);
        assert_eq!(got[0].on_behalf_of_pid, None);
        assert_eq!(got[0].id, None);
        assert!(got[1].active);
        assert_eq!(got[1].timeout_seconds, Some(-1.0));
        assert_eq!(got[1].on_behalf_of_pid, None);
        assert_eq!(got[1].id, None);
        assert!(got[2].active);
        assert_eq!(got[2].timeout_seconds, Some(1e-9));
        assert_eq!(got[2].on_behalf_of_pid, Some(1));
        assert_eq!(got[2].id, Some(u32::MAX));
    }

    #[test]
    fn l3_decode_sorts_by_pid_then_id() {
        let e = |id: i64| {
            object(vec![
                ("AssertType", string("PreventDiskIdle")),
                ("AssertionId", int(id)),
            ])
        };
        let got = decode(&dict(&[
            (int(30), array(&[e(5), e(2)])),
            (int(10), array(&[e(9), e(1), e(4)])),
        ]));
        let keys: Vec<(i32, Option<u32>)> = got.iter().map(|a| (a.pid, a.id)).collect();
        assert_eq!(
            keys,
            [
                (10, Some(1)),
                (10, Some(4)),
                (10, Some(9)),
                (30, Some(2)),
                (30, Some(5))
            ]
        );
    }

    #[test]
    fn l4_cf_absolute_time() {
        let cf_epoch_secs: u64 = 978_307_200;
        let epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(cf_epoch_secs);
        assert_eq!(from_cf_absolute_time(0.0), Some(epoch));
        assert_eq!(
            from_cf_absolute_time(1.5),
            Some(epoch + Duration::from_millis(1500))
        );
        assert_eq!(
            from_cf_absolute_time(817_006_625.0),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_313_825))
        );
        assert_eq!(from_cf_absolute_time(-1.0), None);
        assert_eq!(from_cf_absolute_time(-1e-9), None);
        assert_eq!(from_cf_absolute_time(f64::NAN), None);
        assert_eq!(from_cf_absolute_time(f64::INFINITY), None);
    }
}

//! Live tests against the real `powerd`: each kind creates, reads back through `snapshot()` and
//! releases; timeouts expire; on-behalf-of reads back; `sleep_disabled()` matches `pmset -g`; and
//! `ProcessInfo` describes this process and launchd. Every test is
//! `#[ignore = "live: creates real power assertions"]`, uses timeouts of at most 10 s and names its
//! assertions `caffeinate-selftest`; they run in the CI `live` job, or locally with `-- --ignored`
//! while no menu bar app runs.

use std::path::Path;
use std::time::Duration;

use libcaff::{
    AppBundle, AssertionInfo, Builder, Kind, ProcessInfo, RootDomain, sleep_disabled, snapshot,
};

const NAME: &str = "caffeinate-selftest";

fn own_pid() -> i32 {
    i32::try_from(std::process::id()).unwrap()
}

/// This process's assertion with `id`, if `powerd` lists it.
fn find(id: u32) -> Option<AssertionInfo> {
    snapshot()
        .unwrap()
        .into_iter()
        .find(|a| a.pid == own_pid() && a.id == Some(id))
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l11_live_create_each_kind() {
    for &kind in Kind::ALL {
        let a = Builder::new(NAME).timeout(10.0).acquire(kind).unwrap();
        assert_eq!(a.kind(), kind);
        let info = find(a.id()).unwrap_or_else(|| panic!("{kind:?} not in snapshot"));
        assert_eq!(info.name, NAME);
        assert_eq!(info.type_name, kind.iokit_type());
        assert_eq!(info.kind, Some(kind));
        assert!(info.active);
        assert_eq!(info.timeout_seconds, Some(10.0));
        assert_eq!(info.timeout_action.as_deref(), Some("TimeoutActionRelease"));
        assert!(info.created.is_some());
        let id = a.id();
        a.release().unwrap();
        assert_eq!(find(id), None, "{kind:?} still listed after release");
    }
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l11_live_all_properties_read_back() {
    let a = Builder::new(NAME)
        .details("caffeinate asserting for 10 secs")
        .human_readable_reason(
            "THE CAFFEINATE TOOL IS PREVENTING SLEEP.",
            "/System/Library/CoreServices/powerd.bundle",
        )
        .timeout(10.0)
        .acquire(Kind::DiskIdle)
        .unwrap();
    let info = find(a.id()).unwrap();
    assert_eq!(
        info.details.as_deref(),
        Some("caffeinate asserting for 10 secs")
    );
    assert_eq!(
        info.human_readable_reason.as_deref(),
        Some("THE CAFFEINATE TOOL IS PREVENTING SLEEP.")
    );
    assert_eq!(
        info.bundle_path.as_deref(),
        Some(Path::new("/System/Library/CoreServices/powerd.bundle"))
    );
    a.release().unwrap();
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l12_live_forever_shape() {
    let a = Builder::new(NAME).acquire(Kind::DiskIdle).unwrap();
    let info = find(a.id()).unwrap();
    assert_eq!(info.timeout_action.as_deref(), Some("TimeoutActionRelease"));
    assert_eq!(info.timeout_seconds, None);
    a.release().unwrap();
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l13_live_release_after_timeout() {
    let a = Builder::new(NAME)
        .timeout(2.0)
        .acquire(Kind::DiskIdle)
        .unwrap();
    assert!(find(a.id()).is_some());
    let mut gone = false;
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(200));
        if find(a.id()).is_none() {
            gone = true;
            break;
        }
    }
    assert!(gone, "a 2 s assertion was still listed after 4 s");
    a.release().unwrap();
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l14_live_on_behalf_of() {
    let ppid = i32::try_from(std::os::unix::process::parent_id()).unwrap();

    let a = Builder::new(NAME)
        .timeout(10.0)
        .on_behalf_of(ppid)
        .acquire(Kind::IdleSystemSleep)
        .unwrap();
    assert_eq!(find(a.id()).unwrap().on_behalf_of_pid, Some(ppid));
    a.release().unwrap();

    let b = Builder::new(NAME)
        .timeout(10.0)
        .acquire(Kind::IdleSystemSleep)
        .unwrap();
    assert_eq!(find(b.id()).unwrap().on_behalf_of_pid, None);
    b.set_on_behalf_of(ppid).unwrap();
    assert_eq!(find(b.id()).unwrap().on_behalf_of_pid, Some(ppid));
    b.release().unwrap();
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l6_live_acquire_all_and_holds() {
    let kinds = [Kind::IdleSystemSleep, Kind::DiskIdle];
    let holds = Builder::new(NAME)
        .timeout(10.0)
        .acquire_all(&kinds)
        .unwrap();
    assert_eq!(holds.len(), 2);
    let ids: Vec<u32> = holds.iter().map(libcaff::Assertion::id).collect();
    let got: Vec<Kind> = holds.iter().map(libcaff::Assertion::kind).collect();
    assert_eq!(got, kinds);
    for &id in &ids {
        assert!(find(id).is_some());
    }
    holds.release().unwrap();
    for &id in &ids {
        assert_eq!(find(id), None);
    }
    assert!(Builder::new(NAME).acquire_all(&[]).unwrap().is_empty());
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l15_live_sleep_disabled() {
    let out = std::process::Command::new("/usr/bin/pmset")
        .arg("-g")
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let pmset = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("SleepDisabled"))
        .map(str::trim)
        .next()
        .is_some_and(|v| v == "1");
    assert_eq!(sleep_disabled().unwrap(), pmset);
    let domain = RootDomain::read().unwrap();
    assert_eq!(domain.sleep_disabled(), Ok(pmset));
    // Every Mac this runs on has a lid or not; either way the two lid keys agree on it.
    assert_eq!(
        domain.clamshell_closed().is_some(),
        domain.clamshell_causes_sleep().is_some()
    );
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l16_live_process_info() {
    let me = ProcessInfo::of(own_pid()).unwrap();
    assert_eq!(me.pid, own_pid());
    assert!(me.started.is_some());
    assert_eq!(
        me.ppid,
        i32::try_from(std::os::unix::process::parent_id()).unwrap()
    );
    let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
    assert_eq!(me.path.map(|p| p.canonicalize().unwrap()), Some(exe));

    let launchd = ProcessInfo::of(1).unwrap();
    assert_eq!(launchd.uid, 0);
    assert_eq!(launchd.ppid, 0);
    assert_eq!(launchd.name, "launchd");
    assert_eq!(launchd.path.as_deref(), Some(Path::new("/sbin/launchd")));
    assert_eq!(launchd.started, None);
}

#[test]
#[ignore = "live: creates real power assertions"]
fn l8_live_app_bundle_identifier() {
    let calc = AppBundle::containing(Path::new(
        "/System/Applications/Calculator.app/Contents/MacOS/Calculator",
    ))
    .unwrap();
    assert_eq!(calc.path, Path::new("/System/Applications/Calculator.app"));
    assert_eq!(calc.name, "Calculator");
    assert_eq!(calc.bundle_id.as_deref(), Some("com.apple.calculator"));
}

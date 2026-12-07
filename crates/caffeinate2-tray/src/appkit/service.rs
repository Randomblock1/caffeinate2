//! `SMAppService.mainApp` as the shell's [`MainApp`], used only when this tray runs from the
//! `caffeinate2.app` bundle ([`main_app`]); a bare binary has no bundle for the service to
//! register, and keeps the launch agent.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_foundation::{NSBundle, NSError};
use objc2_service_management::{SMAppService, SMAppServiceStatus};

use crate::shell::{AppStatus, MainApp};

/// The bundle identifier `scripts/make-app.sh` writes into `Info.plist`.
pub const BUNDLE_ID: &str = "com.randomblock1.caffeinate2";

/// The running process is `caffeinate2.app`: its main bundle is a `.app` with [`BUNDLE_ID`]. A
/// bare binary's main bundle is its directory.
#[must_use]
pub fn in_app_bundle() -> bool {
    let bundle = NSBundle::mainBundle();
    let Some(id) = bundle.bundleIdentifier() else {
        return false;
    };
    let path = bundle.bundlePath();
    id.to_string() == BUNDLE_ID && path.to_string().to_ascii_lowercase().ends_with(".app")
}

/// The app's own login item inside `caffeinate2.app` ([`in_app_bundle`]); `None` for a bare
/// binary.
#[must_use]
pub fn main_app(_mtm: MainThreadMarker) -> Option<Box<dyn MainApp>> {
    if !in_app_bundle() {
        return None;
    }
    // SAFETY:
    // Operation: `[SMAppService mainAppService]` (macOS 13), a class property.
    // Contract: none beyond the binding's types: it takes no arguments and returns the shared,
    // non-null service object for the main application, retained by the binding.
    // Evidence: LOCAL FACT: the call has no arguments; the tray requires macOS 15 (`main`), so the
    // method exists.
    let service = unsafe { SMAppService::mainAppService() };
    Some(Box::new(AppService { service }))
}

/// `SMAppService.mainApp`.
#[derive(Debug)]
struct AppService {
    service: Retained<SMAppService>,
}

impl MainApp for AppService {
    fn status(&self) -> AppStatus {
        // SAFETY:
        // Operation: `-[SMAppService status]` (macOS 13), a read-only property.
        // Contract: receiver an SMAppService; no arguments; returns an `SMAppServiceStatus`.
        // Evidence: TYPE FACT: `self.service` is a retained `SMAppService`, alive for the call.
        let status = unsafe { self.service.status() };
        match status {
            SMAppServiceStatus::Enabled => AppStatus::Enabled,
            SMAppServiceStatus::RequiresApproval => AppStatus::RequiresApproval,
            SMAppServiceStatus::NotFound => AppStatus::NotFound,
            _ => AppStatus::NotRegistered,
        }
    }

    fn register(&self) -> Result<(), String> {
        // SAFETY:
        // Operation: `-[SMAppService registerAndReturnError:]` (macOS 13).
        // Contract: receiver an SMAppService; the binding passes the error out-pointer and returns
        // the `NSError` it receives on failure.
        // Evidence: TYPE FACT: `self.service` is a retained `SMAppService`, alive for the call.
        let done = unsafe { self.service.registerAndReturnError() };
        done.map_err(|e| describe(&e))
    }

    fn unregister(&self) -> Result<(), String> {
        // SAFETY:
        // Operation: `-[SMAppService unregisterAndReturnError:]` (macOS 13); for the main app it
        // keeps running and only stops being launched at login.
        // Contract: receiver an SMAppService; the binding passes the error out-pointer and returns
        // the `NSError` it receives on failure.
        // Evidence: TYPE FACT: `self.service` is a retained `SMAppService`, alive for the call.
        let done = unsafe { self.service.unregisterAndReturnError() };
        done.map_err(|e| describe(&e))
    }
}

fn describe(e: &NSError) -> String {
    e.localizedDescription().to_string()
}

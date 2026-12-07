//! IOKit outside the library: the read of the power-source list (objc2-io-kit `ps`) behind
//! `crate::system`, the helper's explicit sleep (`IOPMSleepSystem`, root only), and
//! `ClamshellWatch`, the root domain's lid-change messages delivered to a callback on a private
//! dispatch queue (so a kqueue loop can take them as an `EVFILT_USER` trigger).

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{c_char, c_void};
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_io_kit::{
    IONotificationPort, IONotificationPortRef, IOObjectRelease, IOPSCopyPowerSourcesInfo,
    IOPSCopyPowerSourcesList, IOPSGetPowerSourceDescription, IOPSGetProvidingPowerSourceType,
    IOServiceAddInterestNotification, IOServiceGetMatchingService, IOServiceMatching, io_object_t,
    io_service_t, kClamshellSleepBit, kClamshellStateBit, kIOGeneralInterest,
    kIOPMMessageClamshellStateChange,
};

use libcaff::IoReturn;

/// `kIOMainPortDefault`, which `IOKitLib.h` documents as a synonym for NULL.
const MAIN_PORT_DEFAULT: libc::mach_port_t = 0;

/// Asks macOS to sleep now: `IOPMSleepSystem` on the root domain's connection. Like the
/// `SleepDisabled` setter it refuses unless the process runs as root, before calling anything, so
/// a test or DEV process that reached it as the console user (whom macOS would let sleep the Mac)
/// could not.
///
/// # Errors
/// `kIOReturnNotPrivileged` when not root, `kIOReturnError` when the root domain cannot be
/// opened, else the `IOReturn` of the refused request.
pub fn sleep_system() -> Result<(), IoReturn> {
    if crate::user::euid() != 0 {
        return Err(IoReturn::NOT_PRIVILEGED);
    }
    let root = objc2_io_kit::IOPMFindPowerManagement(MAIN_PORT_DEFAULT);
    if root == 0 {
        return Err(IoReturn::ERROR);
    }
    let rc = IoReturn::new(objc2_io_kit::IOPMSleepSystem(root));
    objc2_io_kit::IOServiceClose(root);
    if rc.is_success() { Ok(()) } else { Err(rc) }
}

/// The facts of one power-source snapshot that `crate::system::power` needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerSources {
    /// `IOPSGetProvidingPowerSourceType`: `AC Power`, `Battery Power` or `UPS Power`.
    pub providing: Option<String>,
    /// The first source whose `Type` is `InternalBattery`: its `Current Capacity` and `Max
    /// Capacity`, each `None` when missing or not a number.
    pub internal_battery: Option<(Option<i64>, Option<i64>)>,
}

/// One snapshot of the power sources (`IOPSCopyPowerSourcesInfo`).
///
/// # Errors
/// `kIOReturnError` when the snapshot or its list cannot be read.
pub fn power_sources() -> Result<PowerSources, IoReturn> {
    let blob = IOPSCopyPowerSourcesInfo().ok_or(IoReturn::ERROR)?;
    // SAFETY:
    // Operation: call `IOPSCopyPowerSourcesList(blob)`.
    // Contract (objc2-io-kit 0.3.2 `# Safety`): `blob` should be of the correct type and might
    // not allow `None`.
    // Evidence: LOCAL FACT: `blob` is `Some` of the value `IOPSCopyPowerSourcesInfo` returned,
    // which is the type this function takes (`IOPowerSources.h`: "Takes the CFTypeRef returned
    // by IOPSCopyPowerSourcesInfo()"), alive past the call.
    // Postcondition: a non-null result is a +1 `CFArray` of power-source handles.
    let list = unsafe { IOPSCopyPowerSourcesList(Some(&blob)) }.ok_or(IoReturn::ERROR)?;
    // SAFETY:
    // Operation: `CFRetained::cast_unchecked::<CFArray<CFType>>`.
    // Contract (objc2-core-foundation 0.3.2): the object must be reinterpretable as the target
    // type, and that type's invariants must hold; `CFArray<T>` is the same CF object as the
    // untyped `CFArray`, with the invariant that every element is a `T`.
    // Evidence: TYPE FACT: `list` is a `CFArray`. DEPENDENCY LEMMA (`IOPowerSources.h`): its
    // elements are "CFTypeRefs", and every CF object is a `CFType`.
    let list = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(list) };
    // SAFETY:
    // Operation: call `IOPSGetProvidingPowerSourceType(snapshot)`.
    // Contract (objc2-io-kit 0.3.2 `# Safety`): `snapshot` should be of the correct type and
    // might not allow `None`.
    // Evidence: LOCAL FACT: `snapshot` is `Some` of `blob`, the `IOPSCopyPowerSourcesInfo`
    // result the function documents as its argument, alive past the call.
    let providing = unsafe { IOPSGetProvidingPowerSourceType(Some(&blob)) }.map(|s| s.to_string());
    let type_key = CFString::from_static_str("Type");
    let internal = CFString::from_static_str("InternalBattery");
    let current_key = CFString::from_static_str("Current Capacity");
    let max_key = CFString::from_static_str("Max Capacity");
    let mut internal_battery = None;
    for ps in list.iter() {
        // SAFETY:
        // Operation: call `IOPSGetPowerSourceDescription(blob, ps)`.
        // Contract (objc2-io-kit 0.3.2 `# Safety`): `blob` and `ps` should be of the correct
        // type and might not allow `None`.
        // Evidence: LOCAL FACT: `blob` is the `IOPSCopyPowerSourcesInfo` result and `ps` an
        // element of the `IOPSCopyPowerSourcesList` array made from it, exactly the arguments
        // `IOPowerSources.h` documents; both are `Some` and alive past the call.
        // Postcondition: a non-null result is retained by the binding (+1), so it stays valid
        // after `blob` is released.
        let Some(desc) = (unsafe { IOPSGetPowerSourceDescription(Some(&blob), Some(&ps)) }) else {
            continue;
        };
        // SAFETY:
        // Operation: `CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>`.
        // Contract (objc2-core-foundation 0.3.2): the object must be reinterpretable as the
        // target type, and its invariants must hold: every key a `CFString`, every value a
        // `CFType`.
        // Evidence: TYPE FACT: `desc` is a `CFDictionary`. DEPENDENCY LEMMA (`IOPSKeys.h`): the
        // description is keyed by the CFString keys defined there, and every value is a CF
        // object. A key of another type would only fail to compare equal in `get`.
        let desc = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(desc) };
        let is_internal = desc
            .get(&type_key)
            .and_then(|t| t.downcast_ref::<CFString>().map(|s| *s == *internal))
            .unwrap_or(false);
        if is_internal {
            let int = |key: &CFString| {
                desc.get(key)
                    .and_then(|v| v.downcast_ref::<CFNumber>().and_then(CFNumber::as_i64))
            };
            internal_battery = Some((int(&current_key), int(&max_key)));
            break;
        }
    }
    Ok(PowerSources {
        providing,
        internal_battery,
    })
}

/// One lid change, as `IOPMrootDomain` announces it (`kIOPMMessageClamshellStateChange`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LidChange {
    /// The lid is closed (`kClamshellStateBit`).
    pub closed: bool,
    /// Closing it sleeps the Mac (`kClamshellSleepBit`): false while an external display keeps
    /// a closed Mac awake on power, or while sleep is disabled.
    pub causes_sleep: bool,
}

impl LidChange {
    /// The change a message carries, or `None` for any other root-domain message.
    #[must_use]
    pub fn from_message(message_type: u32, argument: usize) -> Option<LidChange> {
        let bit = |b: u32| usize::try_from(b).is_ok_and(|b| argument & b != 0);
        (message_type == kIOPMMessageClamshellStateChange).then_some(LidChange {
            closed: bit(kClamshellStateBit),
            causes_sleep: bit(kClamshellSleepBit),
        })
    }
}

type Sink = Box<dyn Fn(LidChange) + Send + Sync>;

/// An opaque `dispatch_queue_t`.
#[repr(C)]
struct DispatchQueue {
    _private: [u8; 0],
}

#[link(name = "System")]
unsafe extern "C" {
    // SAFETY (declarations): `dispatch/queue.h` and `dispatch/object.h` (macOS SDK).
    // `dispatch_queue_t dispatch_queue_create(const char *label, dispatch_queue_attr_t attr)`
    // returns a new queue (+1) or NULL; a NULL attr is `DISPATCH_QUEUE_SERIAL`.
    // `void dispatch_sync_f(dispatch_queue_t, void *context, dispatch_function_t work)` runs
    // `work(context)` on the queue and returns after it, after everything submitted before it
    // (the queue is serial). `void dispatch_release(dispatch_object_t)` drops one reference.
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut DispatchQueue;
    fn dispatch_sync_f(
        queue: *mut DispatchQueue,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
    fn dispatch_release(object: *mut DispatchQueue);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    // SAFETY (declaration): `IOKit/IOKitLib.h`:
    // `void IONotificationPortSetDispatchQueue(IONotificationPortRef notify, dispatch_queue_t
    // queue)` delivers the port's notifications on `queue` (which it retains). The binding in
    // objc2-io-kit needs the `dispatch2` crate; the queue is opaque here.
    fn IONotificationPortSetDispatchQueue(notify: IONotificationPortRef, queue: *mut DispatchQueue);
}

/// A subscription to the lid changes of `IOPMrootDomain`: `sink` runs on a private serial
/// dispatch queue for every change, in order, until the watch is dropped. A kqueue loop
/// forwards it with `Kqueue::trigger_user` (and keeps the latest value where the loop reads it).
/// No run loop is needed, and nothing here needs root.
pub struct ClamshellWatch {
    // Safety invariant: `port` is a live notification port set to deliver on `queue`;
    // `notification` is the interest registration made on it with `sink` as its refcon; `queue`
    // is a live serial queue this value holds one reference to; `sink` is the box the callback
    // reads, alive until `drop` has drained the queue. Only `drop` releases any of them.
    port: NonNull<IONotificationPort>,
    notification: io_object_t,
    queue: NonNull<DispatchQueue>,
    sink: NonNull<Sink>,
}

// SAFETY:
// Operation: declaring `ClamshellWatch` `Send` and `Sync`.
// Contract (Reference, `Send`/`Sync`): moving or sharing the value across threads must not cause
// a data race.
// Evidence: the handles (`port`, `notification`, `queue`) are used only by `drop`, which has
// `&mut self`; IOKit ports and dispatch queues may be released from any thread. `sink` is a
// `Box<dyn Fn + Send + Sync>`, read only by the callback on the queue and freed only by `drop`
// after the queue is drained.
unsafe impl Send for ClamshellWatch {}
// SAFETY: as for `Send` above: `&ClamshellWatch` gives access to nothing.
unsafe impl Sync for ClamshellWatch {}

impl std::fmt::Debug for ClamshellWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClamshellWatch")
            .field("notification", &self.notification)
            .finish_non_exhaustive()
    }
}

/// The interest callback: decodes lid messages and calls the sink. A panic in the sink aborts:
/// it must not unwind into libdispatch.
unsafe extern "C-unwind" fn on_message(
    refcon: *mut c_void,
    _service: io_service_t,
    message_type: u32,
    argument: *mut c_void,
) {
    let Some(change) = LidChange::from_message(message_type, argument.addr()) else {
        return;
    };
    // SAFETY:
    // Operation: dereference `refcon` as `&Sink`.
    // Contract (Reference): the pointer must be non-null, aligned and point to a live `Sink`
    // that nothing mutates during the borrow.
    // Evidence: INVARIANT of `ClamshellWatch`: `refcon` is the `sink` box pointer given at
    // registration, freed only by `drop` after `dispatch_sync_f` drained this queue, and this
    // callback runs only on that queue; the box is never mutated.
    let sink = unsafe { &*refcon.cast::<Sink>() };
    if panic::catch_unwind(AssertUnwindSafe(|| sink(change))).is_err() {
        std::process::abort();
    }
}

/// `dispatch_sync_f`'s work: nothing; returning means every earlier callback finished.
unsafe extern "C" fn drained(_: *mut c_void) {}

impl ClamshellWatch {
    /// Subscribes to `IOPMrootDomain`'s general interest messages and passes the lid changes to
    /// `sink`.
    ///
    /// # Errors
    /// `NotFound` when the root domain cannot be found, `Other` when the port or queue cannot be
    /// made, or the `IOReturn` of the registration as an `Other` error.
    pub fn start(sink: impl Fn(LidChange) + Send + Sync + 'static) -> io::Result<ClamshellWatch> {
        let service = root_domain().ok_or(io::ErrorKind::NotFound)?;
        let port = NonNull::new(IONotificationPort::create(MAIN_PORT_DEFAULT));
        let Some(port) = port else {
            IOObjectRelease(service);
            return Err(io::Error::other("IONotificationPortCreate failed"));
        };
        // SAFETY:
        // Operation: `dispatch_queue_create(label, NULL)` (declared above).
        // Contract: `label` is NULL or a NUL-terminated string (copied); NULL attr is serial.
        // Evidence: TYPE FACT: the `c"..."` literal is a `&'static CStr`.
        let queue =
            unsafe { dispatch_queue_create(c"caffeinate2.clamshell".as_ptr(), ptr::null()) };
        let Some(queue) = NonNull::new(queue) else {
            // SAFETY:
            // Operation: `IONotificationPort::destroy(port)`.
            // Contract (objc2-io-kit 0.3.2): `notify` must be a valid pointer.
            // Evidence: LOCAL FACT: `port` was just created (non-null) and is not used again.
            unsafe { IONotificationPort::destroy(port.as_ptr()) };
            IOObjectRelease(service);
            return Err(io::Error::other("dispatch_queue_create failed"));
        };
        // SAFETY:
        // Operation: `IONotificationPortSetDispatchQueue(port, queue)` (declared above).
        // Contract: `port` is a live notification port and `queue` a live dispatch queue.
        // Evidence: LOCAL FACT: both were just created and are non-null.
        unsafe { IONotificationPortSetDispatchQueue(port.as_ptr(), queue.as_ptr()) };
        let sink: NonNull<Sink> = NonNull::from(Box::leak(Box::new(Box::new(sink) as Sink)));
        let mut notification: io_object_t = 0;
        // SAFETY:
        // Operation: `IOServiceAddInterestNotification(port, service, interest, callback, refcon,
        // notification)`.
        // Contract (objc2-io-kit 0.3.2 `# Safety` and `IOKitLib.h`): `notify_port` must be a
        // valid port; `interest_type` a valid NUL-terminated name, which IOKit only reads;
        // `ref_con` is passed back to the callback unchanged; `notification` must point to a
        // writable `io_object_t`.
        // Evidence: LOCAL FACT: `port` is live; `service` is the live root domain handle;
        // TYPE FACT: `kIOGeneralInterest` is a `&'static CStr`, cast to the binding's
        // `io_name_t` pointer type, read only; `sink` is the leaked box the callback reads
        // (alive until `drop`); `&raw mut notification` points to the live local.
        // Postcondition: on success `notification` is an object to release to unsubscribe.
        let rc = unsafe {
            IOServiceAddInterestNotification(
                port.as_ptr(),
                service,
                kIOGeneralInterest.as_ptr().cast_mut().cast(),
                Some(on_message),
                sink.as_ptr().cast(),
                &raw mut notification,
            )
        };
        IOObjectRelease(service);
        let watch = ClamshellWatch {
            port,
            notification,
            queue,
            sink,
        };
        if rc != 0 {
            drop(watch);
            return Err(io::Error::other(format!(
                "IOServiceAddInterestNotification: {}",
                IoReturn::new(rc)
            )));
        }
        Ok(watch)
    }
}

impl Drop for ClamshellWatch {
    fn drop(&mut self) {
        if self.notification != 0 {
            // No new callback is queued once the registration is released.
            IOObjectRelease(self.notification);
        }
        // SAFETY:
        // Operation: `dispatch_sync_f(queue, NULL, drained)` (declared above).
        // Contract: `queue` is a live queue; `work` is a function safe to call with `context`;
        // the caller must not be running on `queue` (that would deadlock).
        // Evidence: INVARIANT of `ClamshellWatch`: `queue` is live until the release below;
        // `drained` ignores its argument. The queue is private to this value and runs only
        // `on_message`, which never drops a `ClamshellWatch` (the sink cannot own this value:
        // it is created before it), so `drop` never runs on the queue.
        unsafe { dispatch_sync_f(self.queue.as_ptr(), ptr::null_mut(), drained) };
        // SAFETY:
        // Operation: `IONotificationPort::destroy(port)`.
        // Contract (objc2-io-kit 0.3.2): `notify` must be a valid pointer.
        // Evidence: INVARIANT of `ClamshellWatch`: `port` is live and destroyed only here.
        unsafe { IONotificationPort::destroy(self.port.as_ptr()) };
        // SAFETY:
        // Operation: `dispatch_release(queue)` (declared above).
        // Contract: drops one reference this code owns.
        // Evidence: INVARIANT of `ClamshellWatch`: the `dispatch_queue_create` reference,
        // released only here.
        unsafe { dispatch_release(self.queue.as_ptr()) };
        // SAFETY:
        // Operation: `Box::from_raw(sink)`.
        // Contract (std): the pointer must come from `Box::into_raw`/`leak` of the same type and
        // be freed once.
        // Evidence: INVARIANT of `ClamshellWatch`: `sink` is the leaked `Box<Sink>` of `start`;
        // the registration is released and the queue drained, so no callback can read it.
        drop(unsafe { Box::from_raw(self.sink.as_ptr()) });
    }
}

/// The `IOPMrootDomain` service, to release with `IOObjectRelease`.
fn root_domain() -> Option<io_service_t> {
    // SAFETY:
    // Operation: call `IOServiceMatching(name)`.
    // Contract (objc2-io-kit 0.3.2 `# Safety`): `name` must be a valid pointer, and the returned
    // generics must be of the correct type.
    // Evidence: TYPE FACT: `c"IOPMrootDomain"` is a `'static` NUL-terminated literal; the result
    // type is the untyped `CFMutableDictionary`, which matches any dictionary.
    let mutable = unsafe { IOServiceMatching(c"IOPMrootDomain".as_ptr()) }?;
    // The binding takes a `CFDictionary`; this extra reference is the one the call consumes.
    let matching: &CFDictionary = &mutable;
    // SAFETY:
    // Operation: call `IOServiceGetMatchingService(main_port, matching)`.
    // Contract (objc2-io-kit 0.3.2 docs): `main_port` is a main port or `kIOMainPortDefault`,
    // and the call consumes one reference of `matching`.
    // Evidence: `MAIN_PORT_DEFAULT` is 0, the default (`IOKitLib.h`); the retained reference is
    // handed to IOKit while `mutable` keeps and later drops its own.
    let service =
        unsafe { IOServiceGetMatchingService(MAIN_PORT_DEFAULT, Some(matching.retain())) };
    (service != 0).then_some(service)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{ClamshellWatch, LidChange, power_sources};

    #[test]
    fn lid_messages_decode() {
        let change = objc2_io_kit::kIOPMMessageClamshellStateChange;
        assert_eq!(
            LidChange::from_message(change, 0b11),
            Some(LidChange {
                closed: true,
                causes_sleep: true
            })
        );
        assert_eq!(
            LidChange::from_message(change, 0b10),
            Some(LidChange {
                closed: false,
                causes_sleep: true
            })
        );
        assert_eq!(LidChange::from_message(change ^ 1, 0b11), None);
    }

    // Subscribing reads nothing and changes nothing; no lid moves during a test, so the sink is
    // not called, and dropping the watch tears everything down without waiting forever.
    #[test]
    fn a_watch_starts_and_stops() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let watch = ClamshellWatch::start(move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        drop(watch);
        assert!(calls.load(Ordering::Relaxed) <= 1);
    }

    #[test]
    #[ignore = "live: reads the power sources"]
    fn live_reads() {
        let ps = power_sources().unwrap();
        assert!(ps.providing.is_some());
    }
}

//! The real `Backend`: the IOKit calls (`IOPMAssertionCreateWithProperties`,
//! `IOPMAssertionSetProperty`, `IOPMAssertionRelease`, `IOPMCopyAssertionsByProcess`, the
//! `IOPMrootDomain` lookup) and the libc process calls, each in its own SAFETY-commented block. One
//! of the two files of the library allowed to contain unsafe code.
//!
//! Nothing here is cached: every call looks up what it needs and releases it before returning,
//! so the functions work in a freshly forked child (see the crate's `# Fork` docs).
//!
//! The release rule's clocks and `IOPMAssertionCopyProperties` lookup are here too.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{c_int, c_void};
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::time::{Duration, SystemTime};

use objc2_core_foundation::{
    CFDate, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString, CFType, Type,
};
use objc2_io_kit::{
    IOObjectRelease, IOPMAssertionCopyProperties, IOPMAssertionCreateWithProperties,
    IOPMAssertionRelease, IOPMAssertionSetProperty, IOPMCopyAssertionsByProcess,
    IORegistryEntryCreateCFProperties, IOServiceGetMatchingService, IOServiceMatching,
};

use crate::assertion::{ON_BEHALF_OF_KEY, Prop};
use crate::backend::{Backend, Owner};
use crate::cf::{self, Plist};
use crate::error::{Error, ErrorKind, IoReturn};

/// `kIOMainPortDefault`, which `IOKitLib.h` documents as a synonym for NULL ("the NULL argument
/// indicates 'use the default'"); naming the value avoids reading the extern static.
const MAIN_PORT_DEFAULT: libc::mach_port_t = 0;

/// The [`Backend`] that makes the real IOKit calls.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IoKit;

impl Backend for IoKit {
    fn create(&self, properties: &[(&'static str, Prop<'_>)]) -> Result<u32, IoReturn> {
        let dict = cf::properties_dictionary(properties);
        let dict: &CFDictionary<CFString, CFType> = &dict;
        let mut id: u32 = 0;
        // SAFETY:
        // Operation: call `IOPMAssertionCreateWithProperties(assertion_properties, assertion_id)`.
        // Contract (objc2-io-kit 0.3.2 `# Safety`): the dictionary's generics must be of the
        // correct type, it might not allow `None`, and `assertion_id` must be a valid pointer.
        // Evidence:
        // - TYPE FACT: `dict.as_ref()` is the untyped `&CFDictionary` view of a
        //   `CFDictionary<CFString, CFType>` (a `CFMutableDictionary` is one), and the untyped
        //   (`Opaque`) generics match any dictionary; it is `Some` and borrowed from the
        //   dictionary, which lives past the call.
        // - LOCAL FACT: `&raw mut id` points to the live, aligned, initialized local `u32`
        //   (`IOPMAssertionID`), valid for writes for the whole call; nothing else aliases it.
        // Postcondition: on success IOKit wrote the new assertion's id into `id`.
        let rc = unsafe { IOPMAssertionCreateWithProperties(Some(dict.as_ref()), &raw mut id) };
        if rc == 0 {
            Ok(id)
        } else {
            Err(IoReturn::new(rc))
        }
    }

    fn set_on_behalf_of(&self, id: u32, pid: i32) -> IoReturn {
        let key = CFString::from_static_str(ON_BEHALF_OF_KEY);
        let value = cf::cf_value(&Prop::I32(pid));
        // SAFETY:
        // Operation: call `IOPMAssertionSetProperty(the_assertion, the_property, the_value)`.
        // Contract (objc2-io-kit 0.3.2 `# Safety`): `the_property` and `the_value` might not
        // allow `None`, and `the_value` should be of the correct type for the key.
        // Evidence:
        // - LOCAL FACT: both are `Some` of CF objects owned by locals that live past the call.
        // - LOCAL FACT: the key is `AssertionOnBehalfOfPID` and the value a CFNumber holding an
        //   i32 (`Prop::I32`), the type Apple's caffeinate passes for that key
        //   (`kCFNumberIntType`; PowerManagement `caffeinate/caffeinate.c`, `createAssertions`).
        // Postcondition: none; the result is IOKit's `IOReturn`.
        IoReturn::new(unsafe { IOPMAssertionSetProperty(id, Some(&key), Some(&value)) })
    }

    fn release(&self, id: u32) -> IoReturn {
        IoReturn::new(IOPMAssertionRelease(id))
    }

    fn owner(&self, id: u32) -> Option<Owner> {
        let dict = IOPMAssertionCopyProperties(id)?;
        let value: CFRetained<CFType> = dict.into();
        // SAFETY:
        // Operation: `Plist::new(value)`.
        // Contract (`Plist::new` `# Safety`): `value` satisfies the `Plist` field invariant (a
        // property-list object, not mutated) while the result or any `Plist` taken from it lives.
        // Evidence:
        // - DEPENDENCY LEMMA (IOKitUser `pwr_mgt.subproj/IOPMAssertions.c`,
        //   `IOPMAssertionCopyProperties`): the dictionary is decoded from the bytes powerd sends
        //   with `CFPropertyListCreateWithData(..., kCFPropertyListImmutable, ...)`, so every
        //   object in it is an immutable property-list object.
        // - LOCAL FACT: the binding handed us the only reference (+1, "the caller's
        //   responsibility to release"), so nothing else mutates it.
        // Postcondition: the `Plist` satisfies its invariant.
        let plist = unsafe { Plist::new(value) };
        let d = plist.dictionary()?;
        let pid = d
            .get(&CFString::from_static_str("AssertPID"))
            .and_then(|v| v.as_type::<CFNumber>().and_then(CFNumber::as_i32));
        let started = d
            .get(&CFString::from_static_str("AssertStartWhen"))
            .and_then(|v| v.as_type::<CFDate>().map(CFDate::absolute_time))
            .and_then(crate::snapshot::from_cf_absolute_time);
        Some(Owner { pid, started })
    }

    fn now(&self) -> Duration {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY:
        // Operation: `clock_gettime(CLOCK_MONOTONIC_RAW, tp)` (clock_gettime(3)).
        // Contract: `tp` must point to a `struct timespec` valid for writes for the call.
        // Evidence: LOCAL FACT: `&raw mut ts` points to the live, initialized, aligned local
        // `libc::timespec` (the SDK's layout in libc 0.2), and nothing else refers to it during
        // the call; the clock id is one `clock_gettime(3)` documents.
        // Postcondition: on success `ts` holds the reading; on failure it keeps the zeros.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &raw mut ts) };
        if rc != 0 {
            // Zero is "long ago": every deadline looks far off, never past. Only reached if
            // the kernel refuses a documented clock; then the id is released directly, as
            // before this check existed.
            return Duration::ZERO;
        }
        let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
        let nanos = u32::try_from(ts.tv_nsec).unwrap_or(0);
        Duration::new(secs, nanos)
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }

    fn pid(&self) -> i32 {
        i32::try_from(std::process::id()).unwrap_or(-1)
    }
}

/// `IOPMCopyAssertionsByProcess`: `Ok(None)` when no process holds any assertion.
pub(crate) fn copy_assertions_by_process() -> Result<Option<Plist>, IoReturn> {
    let mut raw: *const CFDictionary = ptr::null();
    // SAFETY:
    // Operation: call `IOPMCopyAssertionsByProcess(assertions_by_pid)`.
    // Contract (objc2-io-kit 0.3.2 `# Safety`): `assertions_by_pid` must be a valid pointer.
    // Evidence: LOCAL FACT: `&raw mut raw` points to the live, aligned, initialized local
    // `*const CFDictionary`, valid for writes for the whole call; nothing else aliases it.
    // Postcondition: on success `raw` is null or a +1 CFDictionary ("Caller must CFRelease()
    // this dictionary when done", `IOPMLib.h`, `IOPMCopyAssertionsByProcess`).
    let rc = unsafe { IOPMCopyAssertionsByProcess(&raw mut raw) };
    if rc != 0 {
        return Err(IoReturn::new(rc));
    }
    let Some(raw) = NonNull::new(raw.cast_mut()) else {
        return Ok(None);
    };
    // SAFETY:
    // Operation: `CFRetained::from_raw(raw)`.
    // Contract (objc2-core-foundation 0.3.2): `raw` must be valid as a reference to a
    // `CFDictionary` (aligned, dereferenceable, initialized) and carry a +1 retain count that
    // the new `CFRetained` takes over.
    // Evidence:
    // - LOCAL FACT: `raw` is non-null (checked by `NonNull::new`) and was written by a
    //   successful `IOPMCopyAssertionsByProcess`.
    // - DEPENDENCY LEMMA (`IOPMLib.h`, `IOPMCopyAssertionsByProcess`): that result is a CFDictionary the caller owns
    //   and must release: a +1 reference transferred to us.
    // - TYPE FACT: the untyped `CFDictionary` matches any CF dictionary.
    // Postcondition: `dict` owns that reference and releases it exactly once; `raw` is not used
    // again.
    let dict = unsafe { CFRetained::from_raw(raw) };
    let value: CFRetained<CFType> = dict.into();
    // SAFETY:
    // Operation: `Plist::new(value)`.
    // Contract (`Plist::new` `# Safety`): `value` satisfies the `Plist` field invariant (a
    // property-list object, not mutated) while the result or any `Plist` taken from it lives.
    // Evidence:
    // - DEPENDENCY LEMMA (`IOPMLib.h`, `IOPMCopyAssertionsByProcess`): the result maps CFNumber
    //   pids to CFArrays of assertion CFDictionaries. IOKitUser builds it
    //   (`pwr_mgt.subproj/IOPMAssertions.c`, `_copyAssertionsByProcess`) with
    //   `CFDictionaryCreate` and the CF-type callbacks, from the pids and per-task arrays of an
    //   immutable `CFPropertyListCreateWithData` result (`_copyPMServerObject`), so every object
    //   in it is a property-list object.
    // - LOCAL FACT: IOKit handed us the only reference to the top-level dictionary (+1, above),
    //   and the nested objects come from an immutable property list, so nothing mutates them.
    // Postcondition: the returned `Plist` satisfies the `Plist` invariant.
    Ok(Some(unsafe { Plist::new(value) }))
}

/// The `keys` properties of the `IOPMrootDomain` registry entry, each `None` when absent: one
/// service lookup, then one `IORegistryEntryCreateCFProperties` snapshot of the whole property
/// table, so every value comes from the same instant.
///
/// # Errors
/// `op` with `ErrorKind::NotFound` (no code) when `IOPMrootDomain` cannot be found,
/// `ErrorKind::Other` (no code) when the matching dictionary cannot be created, or the
/// `kern_return_t` of a failed snapshot (`ErrorKind::Other` without a code for a NULL one).
pub(crate) fn root_domain_properties<const N: usize>(
    keys: [&'static str; N],
    op: &'static str,
) -> Result<[Option<CFRetained<CFType>>; N], Error> {
    // SAFETY:
    // Operation: call `IOServiceMatching(name)`.
    // Contract (objc2-io-kit 0.3.2 `# Safety`): `name` must be a valid pointer, and the
    // returned generics must be of the correct type.
    // Evidence:
    // - TYPE FACT: `c"IOPMrootDomain"` is a `'static` NUL-terminated C string literal, so the
    //   pointer is valid for reads up to and including its NUL for the whole call.
    // - TYPE FACT: the result type is the untyped `CFMutableDictionary`, which matches any
    //   dictionary.
    // Postcondition: `Some` holds a +1 matching dictionary owned by `mutable`.
    let mutable = unsafe { IOServiceMatching(c"IOPMrootDomain".as_ptr()) }
        .ok_or(Error::without_code(op, ErrorKind::Other))?;
    // The binding takes a `CFDictionary`; this extra reference is the one the call consumes.
    let matching: &CFDictionary = &mutable;
    let matching = matching.retain();
    // SAFETY:
    // Operation: call `IOServiceGetMatchingService(main_port, matching)`.
    // Contract (objc2-io-kit 0.3.2 docs; the binding has no `# Safety` section): `main_port` is
    // a main port or `kIOMainPortDefault`, and `matching` is a matching dictionary of which the
    // call consumes one reference.
    // Evidence:
    // - DEPENDENCY LEMMA (`IOKitLib.h`, `kIOMainPortDefault`): 0 (NULL) selects the default
    //   main port.
    // - LOCAL FACT: `matching` is an owned reference to the dictionary `IOServiceMatching` built;
    //   the binding hands that reference to IOKit, which consumes it, while `mutable` keeps
    //   and later drops its own.
    // Postcondition: the result is `IO_OBJECT_NULL` (0) or a service handle we must release.
    let service = unsafe { IOServiceGetMatchingService(MAIN_PORT_DEFAULT, Some(matching)) };
    if service == 0 {
        return Err(Error::without_code(op, ErrorKind::NotFound));
    }
    let mut raw: *mut CFMutableDictionary = ptr::null_mut();
    // SAFETY:
    // Operation: call `IORegistryEntryCreateCFProperties(entry, properties, allocator, options)`.
    // Contract (objc2-io-kit 0.3.2 `# Safety`): `properties` must be a valid pointer, and
    // `allocator` might not allow `None`.
    // Evidence:
    // - LOCAL FACT: `&raw mut raw` points to the live, aligned, initialized local
    //   `*mut CFMutableDictionary`, valid for writes for the whole call; nothing else aliases it.
    // - DEPENDENCY LEMMA (`CFBase.h`, `kCFAllocatorDefault`): for an allocator argument "the
    //   NULL argument indicates 'use the default'", and `kCFAllocatorDefault` "is a synonym for
    //   NULL", so `None` is the default allocator.
    // - LOCAL FACT: `service` is a live registry entry handle (non-zero, released just below).
    // - LOCAL FACT: `options` is 0, as `IOKitLib.h` requires ("No options are currently
    //   defined").
    // Postcondition: on success `raw` is a +1 CFDictionary ("The caller should release with
    // CFRelease", `IOKitLib.h`, `IORegistryEntryCreateCFProperties`).
    let rc = unsafe { IORegistryEntryCreateCFProperties(service, &raw mut raw, None, 0) };
    IOObjectRelease(service);
    if rc != 0 {
        return Err(Error::io_return(op, IoReturn::new(rc)));
    }
    let Some(raw) = NonNull::new(raw) else {
        return Err(Error::without_code(op, ErrorKind::Other));
    };
    // SAFETY:
    // Operation: `CFRetained::from_raw(raw)`.
    // Contract (objc2-core-foundation 0.3.2): `raw` must be valid as a reference to a
    // `CFMutableDictionary` (aligned, dereferenceable, initialized) and carry a +1 retain count
    // that the new `CFRetained` takes over.
    // Evidence:
    // - LOCAL FACT: `raw` is non-null (checked by `NonNull::new`) and was written by a
    //   successful `IORegistryEntryCreateCFProperties`.
    // - DEPENDENCY LEMMA (`IOKitLib.h`, `IORegistryEntryCreateCFProperties`): "A CFDictionary is
    //   created and returned the caller on success. The caller should release with CFRelease":
    //   a +1 reference transferred to us.
    // Postcondition: `table` owns that reference and releases it exactly once.
    let table = unsafe { CFRetained::from_raw(raw) };
    let table: &CFDictionary = &table;
    let table = table.retain();
    // SAFETY:
    // Operation: `CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>`.
    // Contract (objc2-core-foundation 0.3.2 `CFRetained::cast_unchecked`): the object must be
    // reinterpretable as `CFDictionary<CFString, CFType>`, and that type's invariants must hold.
    // Evidence:
    // - TYPE FACT: `table` is a `CFDictionary` (the untyped view), and `CFDictionary` is
    //   `'static`, so no borrowed data is involved.
    // - DEPENDENCY LEMMA (`IOKitLib.h`, `IORegistryEntryCreateCFProperties`): the snapshot is
    //   built from the kernel's property table, whose keys are `OSSymbol`s (created as
    //   `CFString`s) and whose values are created as CF objects (`CFDictionary`, `CFArray`,
    //   `CFSet`, `CFString`, `CFData`, `CFNumber`, `CFBoolean`), each a valid `CFType`.
    // - LOCAL FACT: we hold the only references to this fresh copy, so nothing mutates it.
    // Postcondition: the result owns the +1 reference `retain` took.
    let table = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(table) };
    Ok(keys.map(|key| table.get(&CFString::from_static_str(key))))
}

/// `proc_pidinfo(pid, flavor, 0, &mut T)`, or `None` unless it filled the whole struct.
///
/// # Safety
///
/// The caller must ensure that `flavor` is a `proc_pidinfo` flavor whose result struct is `T`,
/// and that every bit pattern of `T`'s size (in particular all zeros) is a valid `T`.
unsafe fn pid_info<T>(pid: i32, flavor: c_int) -> Option<T> {
    let size = c_int::try_from(size_of::<T>()).ok()?;
    let mut info = MaybeUninit::<T>::zeroed();
    // SAFETY:
    // Operation: call `libc::proc_pidinfo(pid, flavor, 0, buffer, buffersize)`.
    // Contract (`libproc.h`): `buffer` must be valid for writes of `buffersize` bytes; the
    // kernel writes at most `buffersize` bytes and returns how many it wrote (<= 0 on error).
    // Evidence: LOCAL FACT: `info.as_mut_ptr()` points to a live local of exactly `size_of::<T>()`
    // = `size` bytes, aligned for `T`, valid for writes, unaliased for the whole call.
    // Postcondition: the bytes the kernel wrote replace the zeros in `info`.
    let written =
        unsafe { libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast::<c_void>(), size) };
    if written != size {
        return None;
    }
    // SAFETY:
    // Operation: `MaybeUninit::assume_init`.
    // Contract (std): the value must be fully initialized and valid for `T`.
    // Evidence: LOCAL FACT: `MaybeUninit::zeroed` initialized every byte; the kernel only
    // overwrote bytes. PRECONDITION: any bit pattern, so this one, is a valid `T`.
    Some(unsafe { info.assume_init() })
}

/// `PROC_PIDT_SHORTBSDINFO`, readable for every process.
pub(crate) fn short_bsd_info(pid: i32) -> Option<libc::proc_bsdshortinfo> {
    // SAFETY:
    // Operation: call `pid_info::<proc_bsdshortinfo>(pid, PROC_PIDT_SHORTBSDINFO)`.
    // Contract (`pid_info` `# Safety`): the flavor's result struct is `T`, and every bit pattern
    // is a valid `T`.
    // Evidence: DEPENDENCY LEMMA (`sys/proc_info.h`): `PROC_PIDT_SHORTBSDINFO` fills a
    // `struct proc_bsdshortinfo`, which libc 0.2.191 mirrors. TYPE FACT: its fields are `u32`s
    // and a `c_char` array, for which every bit pattern is valid.
    unsafe { pid_info(pid, libc::PROC_PIDT_SHORTBSDINFO) }
}

/// `PROC_PIDTBSDINFO`, readable for this user's processes only (EPERM otherwise).
pub(crate) fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
    // SAFETY:
    // Operation: call `pid_info::<proc_bsdinfo>(pid, PROC_PIDTBSDINFO)`.
    // Contract (`pid_info` `# Safety`): the flavor's result struct is `T`, and every bit pattern
    // is a valid `T`.
    // Evidence: DEPENDENCY LEMMA (`sys/proc_info.h`): `PROC_PIDTBSDINFO` fills a
    // `struct proc_bsdinfo`, which libc 0.2.191 mirrors. TYPE FACT: its fields are integers and
    // `c_char` arrays, for which every bit pattern is valid.
    unsafe { pid_info(pid, libc::PROC_PIDTBSDINFO) }
}

/// `proc_pidpath`: the executable path, or `None` if unreadable.
pub(crate) fn pid_path(pid: i32) -> Option<PathBuf> {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE.cast_unsigned() as usize];
    let len = u32::try_from(buf.len()).ok()?;
    // SAFETY:
    // Operation: call `libc::proc_pidpath(pid, buffer, buffersize)`.
    // Contract (`libproc.h`): `buffer` must be valid for writes of `buffersize` bytes; it
    // returns the path length written (<= 0 on error).
    // Evidence: LOCAL FACT: `buf` is a live local array of exactly `len` bytes, valid for writes
    // and unaliased for the whole call.
    // Postcondition: on success the first `n` bytes of `buf` hold the path.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast::<c_void>(), len) };
    let n = usize::try_from(n)
        .ok()
        .filter(|&n| n > 0 && n <= buf.len())?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..n])))
}

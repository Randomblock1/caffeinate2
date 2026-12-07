//! Private SPI and SDK functions libc lacks, declared by hand: `IOPMSetSystemPowerSetting` (helper
//! only, `IOPMLibPrivate.h`, looked up with `dlsym` on first use so a macOS without it fails the
//! call with `kIOReturnUnsupported` instead of the binary failing to load) and
//! `launch_activate_socket` (`launch.h`), each with a SAFETY note and its source.
//!
//! The setter refuses unless it runs as root, before calling anything, so no test (none runs as
//! root but `root_e2e`) and no DEV process can change the setting; the daemon calls it only for
//! the PROD instance, which it runs only as root under launchd.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

mod imp {
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::sync::OnceLock;

    use libcaff::IoReturn;
    use objc2_core_foundation::{CFBoolean, CFString, CFType};

    /// `IOReturn IOPMSetSystemPowerSetting(CFStringRef key, CFTypeRef value)`, from
    /// `IOPMLibPrivate.h` (`IOKitUser`,
    /// <https://github.com/apple-oss-distributions/IOKitUser/blob/main/pwr_mgt.subproj/IOPMLibPrivate.h>).
    /// The two references are the non-null CF objects the C prototype takes, `IOReturn` is
    /// `kern_return_t`, an `int`, and the function neither keeps nor releases its arguments
    /// beyond the call (it sends them to powerd).
    type SetSystemPowerSetting = unsafe extern "C" fn(key: &CFString, value: &CFType) -> c_int;

    /// The SPI, looked up once in the images already loaded (IOKit is: libcaff links it).
    fn set_system_power_setting() -> Option<SetSystemPowerSetting> {
        static FOUND: OnceLock<Option<SetSystemPowerSetting>> = OnceLock::new();
        *FOUND.get_or_init(|| {
            // SAFETY:
            // Operation: `dlsym(RTLD_DEFAULT, symbol)` (dlsym(3)).
            // Contract: `symbol` must be a NUL-terminated string; `RTLD_DEFAULT` searches every
            // loaded image. It returns the address or NULL and keeps no pointer.
            // Evidence: TYPE FACT: the `c"..."` literal is a `&'static CStr`.
            let raw =
                unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"IOPMSetSystemPowerSetting".as_ptr()) };
            if raw.is_null() {
                return None;
            }
            // SAFETY:
            // Operation: `mem::transmute::<*mut c_void, SetSystemPowerSetting>(raw)`.
            // Contract (std): both types have the same size (a pointer), and the value must be
            // valid for the target type: a non-null pointer to a function with that ABI and
            // signature.
            // Evidence: LOCAL FACT: `raw` is non-null. DEPENDENCY LEMMA: on arm64 and x86_64
            // macOS, `dlsym` of a function symbol returns its entry point, and the symbol
            // `IOPMSetSystemPowerSetting` exported by IOKit is the C function declared in
            // `IOPMLibPrivate.h` with the prototype `SetSystemPowerSetting` mirrors (above).
            Some(unsafe { std::mem::transmute::<*mut c_void, SetSystemPowerSetting>(raw) })
        })
    }

    #[link(name = "System")]
    unsafe extern "C" {
        // SAFETY (declaration): `launch.h` (macOS SDK):
        // `int launch_activate_socket(const char *name, int **fds, size_t *cnt)`; on success
        // `*fds` is a malloc'd array of `*cnt` descriptors the caller owns and must free(3).
        fn launch_activate_socket(
            name: *const c_char,
            fds: *mut *mut c_int,
            cnt: *mut usize,
        ) -> c_int;
    }

    /// Sets `SleepDisabled` through the SPI. It refuses unless the process runs as root,
    /// before calling anything, so a test that reached it could not change the setting.
    ///
    /// # Errors
    /// `kIOReturnNotPrivileged` when not root, `kIOReturnUnsupported` when this macOS has no
    /// such SPI, else the SPI's `IOReturn`.
    pub fn set_sleep_disabled(disabled: bool) -> Result<(), IoReturn> {
        if crate::user::euid() != 0 {
            return Err(IoReturn::NOT_PRIVILEGED);
        }
        let Some(set) = set_system_power_setting() else {
            return Err(IoReturn::UNSUPPORTED);
        };
        let key = CFString::from_static_str("SleepDisabled");
        let value: &CFType = CFBoolean::new(disabled);
        // SAFETY:
        // Operation: call `IOPMSetSystemPowerSetting(key, value)` through the looked-up pointer.
        // Contract (`SetSystemPowerSetting` above): `key` and `value` must be valid CF objects
        // for the call.
        // Evidence: LOCAL FACT: `key` is a live `CFRetained<CFString>`; `value` is the static
        // `kCFBooleanTrue` or `kCFBooleanFalse` (TYPE FACT: `CFBoolean::new` returns
        // `&'static CFBoolean`), upcast to `CFType`. Both outlive the call.
        let rc = IoReturn::new(unsafe { set(&key, value) });
        if rc.is_success() { Ok(()) } else { Err(rc) }
    }

    /// Whether this macOS exports the SPI. Without it the helper boots, refuses every hold
    /// with `unsupported` and can still be uninstalled.
    #[must_use]
    pub fn available() -> bool {
        set_system_power_setting().is_some()
    }

    /// The listening sockets launchd made for this job's `Sockets` entry `name`.
    ///
    /// # Errors
    /// The errno `launch_activate_socket` returns: `ESRCH` when not started by launchd, `ENOENT`
    /// when the job has no such socket.
    pub fn activate_socket(name: &CStr) -> Result<Vec<OwnedFd>, c_int> {
        let mut fds: *mut c_int = std::ptr::null_mut();
        let mut count: usize = 0;
        // SAFETY:
        // Operation: call `launch_activate_socket(name, fds, cnt)`.
        // Contract (`launch.h`): `name` must be a NUL-terminated string; `fds` and `cnt` must
        // point to a writable `int *` and `size_t`.
        // Evidence: TYPE FACT: `name` is a `&CStr`, NUL-terminated and alive for the call. LOCAL
        // FACT: `&raw mut fds` and `&raw mut count` point to the live locals.
        // Postcondition: on 0, `fds` points to `count` descriptors this process now owns, in a
        // malloc'd array that must be freed.
        let rc = unsafe { launch_activate_socket(name.as_ptr(), &raw mut fds, &raw mut count) };
        if rc != 0 {
            return Err(rc);
        }
        if fds.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY:
        // Operation: `slice::from_raw_parts(fds, count)`.
        // Contract (std): `fds` must be non-null, aligned for `c_int`, valid for reads of
        // `count * 4` bytes within one allocation, point to `count` initialized `c_int`s, the
        // total size must not exceed `isize::MAX`, and nothing may mutate the memory while the
        // slice lives.
        // Evidence: LOCAL FACT: `fds` is non-null (checked above). POSTCONDITION of the call:
        // it is one malloc'd array of `count` initialized `int`s (malloc memory is aligned for
        // any fundamental type, and an allocation never exceeds `isize::MAX` bytes). Nothing else
        // knows the pointer, and the slice is last used before the `free` below.
        let raws: Vec<c_int> = unsafe { std::slice::from_raw_parts(fds, count) }.to_vec();
        let mut owned = Vec::with_capacity(count);
        for raw in raws {
            if raw >= 0 {
                // SAFETY:
                // Operation: `OwnedFd::from_raw_fd(raw)`.
                // Contract (std): `raw` must be an open descriptor nothing else owns or closes.
                // Evidence: POSTCONDITION above: the caller owns every descriptor in the array,
                // and each index is read once, so each descriptor gets exactly one owner.
                owned.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
        }
        // SAFETY:
        // Operation: `free(ptr)` (malloc(3)).
        // Contract: `ptr` must have come from malloc and not have been freed.
        // Evidence: POSTCONDITION above: `launch.h` says "The caller is responsible for calling
        // free(3) on the returned pointer"; it is freed once, here, and not used after.
        unsafe { libc::free(fds.cast::<c_void>()) };
        Ok(owned)
    }
}

pub use imp::{activate_socket, available, set_sleep_disabled};

#[cfg(test)]
mod tests {
    // Not root: refused before the lookup, so this changes nothing.
    #[test]
    fn refuses_unless_root() {
        if crate::user::euid() != 0 {
            assert_eq!(
                super::set_sleep_disabled(false),
                Err(libcaff::IoReturn::NOT_PRIVILEGED)
            );
        }
    }

    #[test]
    fn the_spi_is_found() {
        assert!(super::available());
    }
}

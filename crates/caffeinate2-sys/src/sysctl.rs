//! String sysctls: `kern.osproductversion`, for the macOS 15 check at the start of `caff` and the
//! tray, and `kern.bootsessionuuid`, which the helper writes into its ownership record.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{CStr, c_void};
use std::ptr;

/// The major macOS version from `sysctl kern.osproductversion` (`"15.4.1"` → 15), or `None` when it
/// cannot be read or parsed. `caff` and the tray refuse to run below 15. The key exists on every
/// macOS the binaries load on (their deployment target is 15.0), so `None` is a failed read, and
/// the callers then run.
#[must_use]
pub fn macos_major() -> Option<u32> {
    major(&string(c"kern.osproductversion")?)
}

/// This boot session's id, `sysctl kern.bootsessionuuid` (a new one at every boot), or `None` when
/// it cannot be read.
#[must_use]
pub fn boot_session_uuid() -> Option<String> {
    string(c"kern.bootsessionuuid").filter(|s| !s.is_empty())
}

/// A string sysctl of at most 63 bytes, without its NUL.
fn string(name: &CStr) -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY:
    // Operation: `sysctlbyname(name, oldp, oldlenp, NULL, 0)` (sysctl(3)), a read.
    // Contract: `name` must be NUL-terminated; `oldp` must be writable for `*oldlenp` bytes, and
    // the kernel writes at most that many and stores the length written in `*oldlenp` (or fails
    // with ENOMEM when the value is longer); a null `newp` with `newlen` 0 sets nothing.
    // Evidence: `name` is a `&CStr`, NUL-terminated (TYPE FACT); `buf` is a live local array of
    // `len` bytes and `len` a live local, both exclusively borrowed for the call.
    // Postcondition: on success the first `len` bytes of `buf` hold the value.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let text = buf.get(..len.min(buf.len()))?;
    let text = text.strip_suffix(b"\0").unwrap_or(text);
    String::from_utf8(text.to_vec()).ok()
}

/// The number before the first `.` of a product version (`"15.4.1"`, `"26"`).
fn major(version: &str) -> Option<u32> {
    let head = version.split('.').next()?;
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    head.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{boot_session_uuid, macos_major, major};

    #[test]
    fn major_of_product_versions() {
        assert_eq!(major("15.4.1"), Some(15));
        assert_eq!(major("26"), Some(26));
        assert_eq!(major("27.2"), Some(27));
        assert_eq!(major("14.7.6"), Some(14));
        assert_eq!(major(""), None);
        assert_eq!(major(".1"), None);
        assert_eq!(major("x15"), None);
    }

    // A UUID in its usual text form, the same for every read within one boot.
    #[test]
    fn this_boot_has_a_session_uuid() {
        let id = boot_session_uuid().unwrap();
        assert_eq!(id.len(), 36, "{id}");
        assert_eq!(id.matches('-').count(), 4, "{id}");
        assert_eq!(boot_session_uuid().as_deref(), Some(id.as_str()));
    }

    #[test]
    fn this_mac_reads_at_least_15() {
        // The binaries are built for macOS 15 and later.
        assert!(
            macos_major().is_some_and(|m| m >= 15),
            "{:?}",
            macos_major()
        );
    }
}

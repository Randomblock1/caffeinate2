//! `os_signpost` intervals for Instruments (the os_signpost and Points of Interest instruments),
//! subsystem `com.randomblock1.caffeinate2`, category `PointsOfInterest`. Built with the
//! `signpost` feature they are always on; otherwise `CAFF_PROFILE=1` in the environment turns them
//! on, read once. Off, a [`Span`] costs one load of an initialized `OnceLock`; on, it also asks
//! `os_signpost_enabled`, so nothing is written unless a tool is recording.
//!
//! Names are `&'static CStr` literals: `os_signpost` records a name as an offset from the image
//! that holds it (`__dso_handle`), so it must live in this binary, never on the heap.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{CStr, c_char, c_void};
use std::sync::OnceLock;

/// `os_signpost_type_t` (`<os/signpost.h>`).
const INTERVAL_BEGIN: u8 = 1;
const INTERVAL_END: u8 = 2;

/// An `os_log_t`: an immortal object `os_log_create` returns; never released.
#[derive(Clone, Copy)]
struct Log(*mut c_void);

// SAFETY:
// Operation: sharing an `os_log_t` across threads.
// Contract: `<os/log.h>`: log objects are thread-safe and the ones `os_log_create` returns are
// never deallocated while the process runs.
// Evidence: `Log` is only made by `log()` from `os_log_create` and never released.
unsafe impl Send for Log {}
// SAFETY: as for `Send`: the object is thread-safe and immortal.
unsafe impl Sync for Log {}

unsafe extern "C" {
    // The block's obligation: these match `<os/log.h>` and `<os/signpost.h>` (libsystem_trace,
    // part of libSystem): `os_log_t os_log_create(const char *, const char *)`,
    // `bool os_signpost_enabled(os_log_t)`, `os_signpost_id_t os_signpost_id_generate(os_log_t)`
    // (a `uint64_t`) and `void _os_signpost_emit_with_name_impl(void *dso, os_log_t log,
    // os_signpost_type_t type, os_signpost_id_t spid, const char *name, const char *format,
    // uint8_t *buf, uint32_t size)`, the function the `os_signpost_interval_*` macros expand to
    // (`os_signpost_type_t` is a `uint8_t` enum). `__dso_handle` is the linker-made symbol for
    // the mach header of the image that refers to it.
    fn os_log_create(subsystem: *const c_char, category: *const c_char) -> *mut c_void;
    fn os_signpost_enabled(log: *mut c_void) -> bool;
    fn os_signpost_id_generate(log: *mut c_void) -> u64;
    fn _os_signpost_emit_with_name_impl(
        dso: *const c_void,
        log: *mut c_void,
        kind: u8,
        id: u64,
        name: *const c_char,
        format: *const c_char,
        buf: *mut u8,
        size: u32,
    );
    static __dso_handle: u8;
}

/// The log, or `None` when signposts are off.
fn log() -> Option<Log> {
    static LOG: OnceLock<Option<Log>> = OnceLock::new();
    *LOG.get_or_init(|| {
        let on = cfg!(feature = "signpost")
            || std::env::var_os("CAFF_PROFILE").is_some_and(|v| v == "1");
        if !on {
            return None;
        }
        // SAFETY:
        // Operation: `os_log_create(subsystem, category)` (os_log_create(3)).
        // Contract: both arguments must be NUL-terminated strings; it returns a log object,
        // never NULL (`OS_LOG_DISABLED` at worst), which the caller may keep forever.
        // Evidence: LOCAL FACT: both are `c"..."` literals, NUL-terminated and `'static`.
        let log = unsafe {
            os_log_create(
                c"com.randomblock1.caffeinate2".as_ptr(),
                c"PointsOfInterest".as_ptr(),
            )
        };
        (!log.is_null()).then_some(Log(log))
    })
}

/// An `os_signpost` interval named `name`: begun by [`Span::begin`], ended when dropped.
#[must_use = "the interval ends when the span is dropped"]
#[derive(Debug)]
pub struct Span {
    /// The log, interval id and name while an interval is open.
    open: Option<(usize, u64, &'static CStr)>,
}

impl Span {
    /// Begins an interval, or does nothing when signposts are off or no tool is recording.
    pub fn begin(name: &'static CStr) -> Span {
        let Some(log) = log() else {
            return Span { open: None };
        };
        // SAFETY:
        // Operation: `os_signpost_enabled(log)` (os_signpost(3)).
        // Contract: `log` must be a log object. Evidence: `Log` holds `os_log_create`'s result.
        if !unsafe { os_signpost_enabled(log.0) } {
            return Span { open: None };
        }
        // SAFETY:
        // Operation: `os_signpost_id_generate(log)`. Contract and evidence as above.
        let id = unsafe { os_signpost_id_generate(log.0) };
        emit(log, INTERVAL_BEGIN, id, name);
        Span {
            open: Some((log.0 as usize, id, name)),
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((log, id, name)) = self.open.take() {
            emit(Log(log as *mut c_void), INTERVAL_END, id, name);
        }
    }
}

fn emit(log: Log, kind: u8, id: u64, name: &'static CStr) {
    // An os_log argument buffer with no arguments: the summary byte and the argument count.
    let mut buf = [0u8; 2];
    // SAFETY:
    // Operation: `_os_signpost_emit_with_name_impl(dso, log, type, id, name, format, buf, size)`,
    // what `os_signpost_interval_begin`/`_end` expand to.
    // Contract: `dso` must be the mach header of the image holding `name` and `format`, both
    // NUL-terminated and alive for the process (they are recorded as offsets from `dso`); `log`
    // a log object; `buf` writable for `size` bytes holding an os_log argument buffer that
    // matches `format`; the id must come from `os_signpost_id_generate` on `log`.
    // Evidence: `&raw const __dso_handle` is this image's header (the linker's symbol); `name`
    // is a `&'static CStr` (literals in this binary, the module rule) and the format an empty
    // `c""` literal with no conversions, matching `buf`: summary 0, zero arguments (LOCAL FACT);
    // `log` holds `os_log_create`'s result and `id` came from `os_signpost_id_generate` on it.
    unsafe {
        _os_signpost_emit_with_name_impl(
            (&raw const __dso_handle).cast(),
            log.0,
            kind,
            id,
            name.as_ptr(),
            c"".as_ptr(),
            buf.as_mut_ptr(),
            2,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::Span;

    // Off or on, with or without a recording tool, a span begins and ends without effect on the
    // caller.
    #[test]
    fn a_span_begins_and_ends() {
        let span = Span::begin(c"test");
        drop(span);
        let _nested = (Span::begin(c"outer"), Span::begin(c"inner"));
    }
}

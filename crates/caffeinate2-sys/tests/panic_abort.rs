//! Checks that a panic aborts without allocating: the test re-executes its own binary with
//! `CAFFEINATE2_PANIC_PROBE` set; the child installs the hook and panics on a spawned thread; the
//! parent asserts death by SIGABRT and the panic line on stderr. This binary's global allocator
//! reports every allocation made once the child arms it, just before the panic, so an allocating
//! hook fails the test.

#![allow(
    unsafe_code,
    reason = "a counting `GlobalAlloc`; listed in crates/unsafe-allowlist.txt"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

const PROBE: &str = "CAFFEINATE2_PANIC_PROBE";
const ALLOCATED: &str = "ALLOCATED DURING THE PANIC";

/// Set right before the probe's panic.
static ARMED: AtomicBool = AtomicBool::new(false);

/// The system allocator, reporting on stderr every allocation made while armed.
struct Watch;

// SAFETY:
// Operation: implementing `GlobalAlloc` by forwarding to `System`.
// Contract (std `GlobalAlloc`): the methods must uphold the trait's allocation contract and must
// not unwind.
// Evidence: every method forwards its arguments unchanged to `System`, which upholds the
// contract; the report before it is one `write(2)` of a static buffer, which neither allocates
// nor unwinds.
unsafe impl GlobalAlloc for Watch {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        report();
        // SAFETY: the caller's contract for `alloc` is `System.alloc`'s, passed on unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract for `dealloc` is `System.dealloc`'s, passed on unchanged;
        // every pointer here came from `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        report();
        // SAFETY: as for `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        report();
        // SAFETY: as for `dealloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static WATCH: Watch = Watch;

fn report() {
    if ARMED.load(Ordering::Relaxed) {
        let line = b"ALLOCATED DURING THE PANIC\n";
        // SAFETY:
        // Operation: `write(2, buf, nbyte)` (write(2)).
        // Contract: `buf` readable for `nbyte` bytes for the call.
        // Evidence: `line` is a static byte string of exactly `line.len()` bytes.
        let _ = unsafe { libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len()) };
    }
}

/// The child: `hook` installs the hook; a first, caught panic warms std's per-thread panic state
/// (lazily created thread-locals may allocate), then the armed panic must not allocate.
fn probe(hook: fn()) {
    let _ = std::thread::spawn(move || {
        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let _ = std::panic::catch_unwind(|| panic!("warm-up"));
        std::panic::set_hook(quiet);
        hook();
        ARMED.store(true, Ordering::SeqCst);
        panic!("probe panic");
    })
    .join();
}

/// Runs `test` again as the child, with the probe on, and checks it died of the panic.
fn run_child(test: &str) {
    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(exe)
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(PROBE, "1")
        .output()
        .expect("spawn the probe child");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGABRT),
        "child status {:?}, stderr:\n{stderr}",
        output.status
    );
    let expected = format!("panic: probe panic at {}:", file!());
    assert!(
        stderr.lines().any(|line| line.starts_with(&expected)),
        "stderr has no line starting {expected:?}:\n{stderr}"
    );
    assert!(!stderr.contains(ALLOCATED), "the hook allocated:\n{stderr}");
}

// Without the hook, the panic unwinds the spawned thread only and `join` returns `Err`; the child
// then exits 0 and the signal assertion fails.
#[test]
fn panic_on_a_spawned_thread_aborts_the_process() {
    if std::env::var_os(PROBE).is_some() {
        probe(caffeinate2_sys::process::abort_on_panic);
        return;
    }
    run_child("panic_on_a_spawned_thread_aborts_the_process");
}

// The helper's and the tray's hook, which also writes the line to the unified log.
#[test]
fn panic_with_the_unified_log_hook_aborts_without_allocating() {
    if std::env::var_os(PROBE).is_some() {
        probe(|| caffeinate2_sys::process::abort_on_panic_to(c"panic-test"));
        return;
    }
    run_child("panic_with_the_unified_log_hook_aborts_without_allocating");
}

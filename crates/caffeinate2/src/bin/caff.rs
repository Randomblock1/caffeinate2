//! `caff`: the full CLI. `#![no_main]` with an `extern "C" fn main`: the panic hook, the stdio
//! reservation, the macOS 15 check, then `caffeinate2::caff::main` (which starts the log once
//! `--log-level` is parsed). The run-time `Selection` (PROD in release builds, DEV in debug
//! builds or under `--instance-dir` or `CAFF_INSTANCE_DIR`) gives the helper `Instance`, settings
//! paths and login item there.

// `cargo test` builds every bin as a libtest harness too; that build keeps the harness's own
// empty `main`, or the test run would start `caff` instead of the tests.
#![cfg_attr(not(test), no_main)]
#![allow(
    unsafe_code,
    reason = "`#[unsafe(no_mangle)] extern \"C\" fn main`; listed in crates/unsafe-allowlist.txt"
)]

#[cfg(not(test))]
use std::ffi::{OsString, c_char, c_int};

#[cfg(not(test))]
use caffeinate2::caff::messages::Msg;
#[cfg(not(test))]
use caffeinate2_sys::{log, spawn, sysctl};

// The `no_mangle` obligation: the drop-in's `main` (`src/bin/caffeinate2.rs`) proves the same
// contract with the same evidence: `#![no_main]`, no other `main` symbol, and `main`'s C
// signature.
#[cfg(not(test))]
#[unsafe(no_mangle)]
extern "C" fn main(_argc: c_int, _argv: *const *const c_char) -> c_int {
    caffeinate2_sys::process::abort_on_panic();
    // Before any fd exists, so none of caff's lands on a closed 0-2, and the caller's fds of 3
    // or more are told apart from caff's own.
    let _ = spawn::reserve_stdio();
    // An unreadable version runs.
    if sysctl::macos_major().is_some_and(|major| major < 15) {
        log::write_stderr(Msg::NeedsMacos15.text().as_bytes());
        return 1;
    }
    let argv: Vec<OsString> = std::env::args_os().collect();
    caffeinate2::caff::main(&argv)
}

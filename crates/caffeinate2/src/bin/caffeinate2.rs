//! `caffeinate2`: the drop-in for `/usr/bin/caffeinate`. `#![no_main]` with an `extern "C" fn
//! main`, so signal dispositions pass through untouched; the panic hook first, then
//! `caffeinate2::dropin`.

// `cargo test` builds every bin as a libtest harness too; that build keeps the harness's own
// empty `main`, or the test run would start the drop-in and hold an idle assertion forever.
#![cfg_attr(not(test), no_main)]
#![allow(
    unsafe_code,
    reason = "the `no_mangle` main and the `launch_utility` call; listed in \
              crates/unsafe-allowlist.txt"
)]

#[cfg(not(test))]
use std::ffi::{OsString, c_char, c_int};

#[cfg(not(test))]
use caffeinate2::dropin::run::{self, Start};

// The `no_mangle` obligation, laid out as a safety proof:
// Operation: `#[unsafe(no_mangle)]` on `main`.
// Contract: no other `main` symbol exists in the linked program, and the signature is what the C
// runtime calls, `int main(int, char **)`.
// Evidence: `#![no_main]` stops rustc from emitting its own `main` (Reference, "The `no_main`
// attribute"), and nothing else in this package or its dependencies defines a `main` symbol (the
// library crates are libraries). `extern "C" fn(c_int, *const *const c_char) -> c_int` is the C
// ABI of `main`; the pointers are not read (arguments come from `std::env::args_os`).
#[cfg(not(test))]
#[unsafe(no_mangle)]
extern "C" fn main(_argc: c_int, _argv: *const *const c_char) -> c_int {
    caffeinate2_sys::process::abort_on_panic();
    let argv: Vec<OsString> = std::env::args_os().collect();
    match run::main(&argv) {
        Start::Exit(code) => code,
        Start::Launch { utility, launch } => {
            // SAFETY:
            // Operation: `launch_utility(&utility, &launch, launch.gated(), run::prepare_exec,
            // run::hold_for_utility)`.
            // Contract (its `# Safety`): at the call, (1) no fd of 3 or more is owned by a value
            // reachable from a static, a thread-local or `launch`, (2) no CF or IOKit call has
            // been made, (3) the holder calls no framework but CF and IOKit and uses no fd of 3
            // or more it did not open but the gate's.
            // Evidence: before this point the process ran only the C runtime's start-up, which
            // runs no Rust code under `no_main`, and the calls above (LOCAL FACT):
            // `abort_on_panic`, which installs a panic hook and touches no CF (its module doc);
            // `std::env::args_os`, which reads the argument vector (AXIOM, std docs); and
            // `run::main`, which before returning `Start::Launch` made no CF or IOKit call and
            // stored no fd (its Safety-usable invariant). So no Rust value owns an fd of 3 or
            // more; `launch` in particular is a `Launch`, whose fields (a `DropInPlan` of
            // integers, bools, `Option<Vec<OsString>>` and `Option<LidClosedLimits>`, and an
            // `Option<DropTo>` of integers and an `Option<OsString>`) own no file descriptor
            // (TYPE FACT). That is (1), and no CF or IOKit call has been made, which is (2). (3)
            // is `hold_for_utility`'s Safety-usable invariant.
            let _threaded = unsafe {
                caffeinate2_sys::dropin::launch_utility(
                    &utility,
                    &launch,
                    launch.gated(),
                    run::prepare_exec,
                    run::hold_for_utility,
                )
            };
            panic!("caffeinate2 cannot fork: the process has run more than one thread")
        }
    }
}

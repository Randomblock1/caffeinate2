//! The drop-in's start-up, as a shell sees it: spawn, run, exit, waited for. `usage_error` stops
//! at the argument check (no IOKit at all); `idle_around_true` takes an idle-sleep assertion, the
//! most ordinary kind, for as long as `/usr/bin/true` runs (a few milliseconds), then releases it.
//! Both are harmless on a working Mac: nothing is held once a sample ends. Quit the menu bar app
//! first, as for the live tests: App Watcher could hold Lid-Closed Mode for the assertions.

use std::process::{Command, Stdio};

const DROPIN: &str = env!("CARGO_BIN_EXE_caffeinate2");

fn main() {
    divan::main();
}

fn run(args: &[&str]) -> Option<i32> {
    Command::new(DROPIN)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn the drop-in")
        .code()
}

#[divan::bench]
fn usage_error() {
    assert_ne!(run(&["-x"]), Some(0), "an unknown option is refused");
}

#[divan::bench(sample_count = 50)]
fn idle_around_true() {
    assert_eq!(run(&["-i", "/usr/bin/true"]), Some(0));
}

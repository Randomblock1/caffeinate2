//! The drop-in holder's fd cleanup after its fork, in a forked child each time: the open fds
//! listed by `PROC_PIDLISTFDS` against the `close()` loop over the whole descriptor table
//! (`getdtablesize()`, `kern.maxfilesperproc` under a high `ulimit -n`). Both include the fork
//! and the wait.

fn main() {
    divan::main();
}

#[divan::bench]
fn listed() {
    caffeinate2_sys::dropin::close_from_in_child(true).expect("child");
}

#[divan::bench(sample_count = 20)]
fn every_slot() {
    caffeinate2_sys::dropin::close_from_in_child(false).expect("child");
}

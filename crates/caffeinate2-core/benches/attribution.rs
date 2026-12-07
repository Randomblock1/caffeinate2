//! Attribution of the running system's active assertions, read-only: cold (a new `Attributor`,
//! as `caff status` makes) and warm (one kept across polls, as the tray keeps it). The snapshot is
//! taken once, outside the timing.

use caffeinate2_core::attribution::live::{LiveProcesses, holder};
use caffeinate2_core::attribution::{Attributor, Holder, Viewer};

fn main() {
    divan::main();
}

fn viewer() -> Viewer {
    Viewer {
        uid: caffeinate2_sys::user::uid(),
        tray_pid: None,
        home: caffeinate2_sys::user::home_dir(),
    }
}

fn with_holders(run: impl FnOnce(&[Holder<'_>])) {
    let snapshot = libcaff::snapshot().unwrap_or_default();
    let holders: Vec<Holder<'_>> = snapshot.iter().filter(|a| a.active).map(holder).collect();
    run(&holders);
}

#[divan::bench]
fn cold(bencher: divan::Bencher<'_, '_>) {
    let viewer = viewer();
    with_holders(|holders| {
        bencher
            .bench(|| Attributor::new().poll(divan::black_box(holders), &LiveProcesses, &viewer));
    });
}

#[divan::bench]
fn warm(bencher: divan::Bencher<'_, '_>) {
    let viewer = viewer();
    with_holders(|holders| {
        let mut at = Attributor::new();
        at.poll(holders, &LiveProcesses, &viewer);
        bencher.bench_local(|| at.poll(divan::black_box(holders), &LiveProcesses, &viewer));
    });
}

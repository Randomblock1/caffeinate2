//! `snapshot()` against the running powerd (the copy and the decoding), and, with the internal
//! `__bench` feature, the decoding alone of a dictionary built in memory:
//! `cargo bench -p libcaff --features __bench`.

fn main() {
    divan::main();
}

/// One `IOPMCopyAssertionsByProcess` round trip to powerd and its decoding: read-only.
#[divan::bench]
fn snapshot() -> usize {
    libcaff::snapshot().map_or(0, |all| all.len())
}

/// The decoding alone: `processes` pids with four assertions each.
#[cfg(feature = "__bench")]
#[divan::bench(args = [4, 32, 256])]
fn decode(bencher: divan::Bencher<'_, '_>, processes: i64) {
    let by_pid = libcaff::__bench::by_pid(processes, 4);
    bencher.bench_local(|| libcaff::__bench::decode(divan::black_box(&by_pid)));
}

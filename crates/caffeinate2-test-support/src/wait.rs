//! Polling with a deadline on the monotonic clock.

use std::time::Duration;

use caffeinate2_sys::clock;

/// `n` milliseconds.
#[must_use]
pub const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Polls `cond` every 10 ms until it holds (`true`) or `limit` passes (`false`).
pub fn wait_until(limit: Duration, cond: impl FnMut() -> bool) -> bool {
    poll_until(limit, ms(10), cond)
}

/// Polls `cond` every `every` until it holds (`true`) or `limit` passes (`false`).
pub fn poll_until(limit: Duration, every: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = clock::monotonic() + limit;
    loop {
        if cond() {
            return true;
        }
        if clock::monotonic() >= end {
            return false;
        }
        std::thread::sleep(every);
    }
}

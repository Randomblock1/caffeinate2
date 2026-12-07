//! Clocks: `CLOCK_MONOTONIC_RAW` (counts sleep), `CLOCK_UPTIME_RAW` (stops in sleep) and wall
//! time. `std::time::Instant` is banned in their place: on Darwin it is `CLOCK_UPTIME_RAW`.
//! Local time is `caffeinate2_core`'s, through `jiff`.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ops::Add;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `CLOCK_MONOTONIC_RAW` (`mach_continuous_time`): keeps counting while the Mac sleeps, so a
/// deadline measured on it is wall-clock length, and it is the clock kqueue's
/// `NOTE_MACH_CONTINUOUS_TIME` timers count. Not plain `CLOCK_MONOTONIC`: on Darwin that one is
/// derived from the wall clock, has microsecond resolution, is slewed by NTP, and was measured
/// 6.7 s behind this clock 14 minutes after a boot. Every helper deadline and the client's
/// reconnect arithmetic use it.
#[must_use]
pub fn monotonic() -> Duration {
    read(libc::CLOCK_MONOTONIC_RAW)
}

/// A [`monotonic`] reading (counts time asleep; not `std::time::Instant`, which stops): the
/// helper's deadlines and the client's reconnect arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mono(pub Duration);

impl Mono {
    /// How long after `earlier` this is; zero if it is not after.
    #[must_use]
    pub fn since(self, earlier: Mono) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}

impl Add<Duration> for Mono {
    type Output = Mono;
    fn add(self, d: Duration) -> Mono {
        Mono(self.0.saturating_add(d))
    }
}

/// `CLOCK_UPTIME_RAW`: stops while the Mac sleeps, like `DISPATCH_TIME_NOW`.
#[must_use]
pub fn uptime() -> Duration {
    read(libc::CLOCK_UPTIME_RAW)
}

/// Unix seconds now, for display (the helper's `Now.wall`). A clock before 1970 reads 0.
#[must_use]
pub fn wall_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read(clock: libc::clockid_t) -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY:
    // Operation: `clock_gettime(clock_id, tp)` (clock_gettime(3)).
    // Contract: `tp` must point to a `struct timespec` valid for writes for the call.
    // Evidence: LOCAL FACT: `&raw mut ts` points to the live, initialized, aligned local `ts` of
    // type `libc::timespec`, which libc 0.2.191 declares with the SDK's layout, and nothing else
    // refers to it during the call. `clock` is one of the two constants above, both clocks that
    // `clock_gettime(3)` documents; an unknown id would only return EINVAL.
    // Postcondition: on success `ts` holds the reading; on failure it keeps the zeros.
    let rc = unsafe { libc::clock_gettime(clock, &raw mut ts) };
    if rc != 0 {
        return Duration::ZERO;
    }
    let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nanos = u32::try_from(ts.tv_nsec).unwrap_or(0);
    Duration::new(secs, nanos)
}

#[cfg(test)]
mod tests {
    use super::{monotonic, uptime, wall_secs};

    #[test]
    fn clocks_move_forward() {
        let (m0, u0) = (monotonic(), uptime());
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(monotonic() > m0);
        assert!(uptime() > u0);
        // Uptime first: until the Mac first sleeps after boot the two clocks agree, so
        // the later read must be the one expected to be larger.
        let up = uptime();
        assert!(
            monotonic() >= up,
            "CLOCK_MONOTONIC_RAW also counts time asleep"
        );
        assert!(wall_secs() > 1_700_000_000);
    }
}

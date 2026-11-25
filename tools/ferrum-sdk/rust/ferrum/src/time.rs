//! Time helpers plus the single-threaded sync primitives the SDK can support.
//!
//! There is no thread support in SDK M1, so `sync` is limited to no-op lock
//! types that keep source compatibility with code that guards a shared global
//! today and may want real threads later.  They are honest about it: no
//! spinning, no atomics-based lock that could deadlock across a context switch
//! the SDK has no way to schedule.

pub use crate::process::{clock_ns, realtime_secs, sleep_ms, uptime_ms};
pub use crate::abi::{CLOCK_MONOTONIC, CLOCK_REALTIME};

/// Deadline helper over the monotonic clock.
pub struct Instant(u64);

impl Instant {
    pub fn now() -> Self {
        Instant(uptime_ms())
    }
    pub fn elapsed_ms(&self) -> u64 {
        uptime_ms().saturating_sub(self.0)
    }
}

/// Sleep until `ms` monotonic milliseconds have elapsed.
pub fn sleep_until(deadline_ms: u64) {
    loop {
        let now = uptime_ms();
        if now >= deadline_ms {
            return;
        }
        sleep_ms(deadline_ms - now);
    }
}

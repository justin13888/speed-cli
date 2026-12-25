//! Warmup-aware sampling primitives shared by every protocol client.

use std::time::{Duration, Instant};

/// Offset of `now` from the test start in microseconds — the sample's
/// position on the test's monotonic time axis (where 0 is the test start).
#[inline]
pub fn offset_us(start: Instant, now: Instant) -> u64 {
    now.duration_since(start).as_micros() as u64
}

/// Classify a *completed* sample as warmup.
///
/// `completed_offset_us` is the sample's completion time on the test's monotonic
/// axis (`t_start_us + duration_us`). The tag decides which samples *count* as
/// operations (success rates, error tallies). Byte totals do not use it: they
/// apportion each sample across the measurement window, so an operation that
/// spans the warmup edge contributes exactly its post-warmup share. See
/// [`ThroughputResult::bytes_transferred`](crate::report::ThroughputResult::bytes_transferred).
#[inline]
pub fn sample_is_warmup(completed_offset_us: u64, warmup: Duration) -> bool {
    completed_offset_us < warmup.as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spanning_request_completing_after_warmup_is_measurement() {
        let warmup = Duration::from_secs(1);
        // The bug scenario: a single 8 MB download starts at t≈0 (inside warmup)
        // but takes 9.65 s under full-duplex contention. It completes long after
        // warmup, so it must count — tagging at start would zero the whole test.
        assert!(!sample_is_warmup(9_650_000, warmup));
        // A quick request that both starts and finishes inside warmup is warmup.
        assert!(sample_is_warmup(500_000, warmup));
    }

    #[test]
    fn warmup_boundary_is_half_open() {
        let warmup = Duration::from_secs(1);
        // Completing exactly at the warmup edge counts as measurement; a hair
        // before it is still warmup.
        assert!(!sample_is_warmup(1_000_000, warmup));
        assert!(sample_is_warmup(999_999, warmup));
    }

    #[test]
    fn zero_warmup_never_tags() {
        assert!(!sample_is_warmup(0, Duration::ZERO));
        assert!(!sample_is_warmup(1, Duration::ZERO));
    }
}

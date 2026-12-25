//! Deadline-based send pacing.

use std::time::{Duration, Instant};

/// The timer can't wait for less than about this, so shorter waits are saved
/// up instead of being rounded up one by one.
const TIMER_TICK: Duration = Duration::from_millis(1);

/// A sender this far behind schedule (stalled process, blocked socket) drops
/// the backlog rather than blasting it out at once.
const MAX_CATCH_UP: Duration = Duration::from_millis(20);

/// Keeps a sender on a byte-rate schedule. Each packet has a due time counted
/// from the start of the run, so late wake-ups are made up for and the average
/// rate holds, where sleeping a fixed gap per packet drifts slow.
pub struct Pacer {
    /// `None` means saturate.
    bytes_per_sec: Option<f64>,
    due: Instant,
    unyielded: u32,
}

impl Pacer {
    pub fn new(rate_bps: u64) -> Self {
        Self {
            bytes_per_sec: (rate_bps > 0).then_some(rate_bps as f64 / 8.0),
            due: Instant::now(),
            unyielded: 0,
        }
    }

    /// How many `size`-byte packets to send per burst, up to `max`: about one
    /// timer tick's worth, so pacing stays as smooth as the timer allows.
    pub fn burst(&self, size: usize, max: usize) -> usize {
        match self.bytes_per_sec {
            None => max,
            Some(rate) => {
                let per_tick = rate * TIMER_TICK.as_secs_f64() / size.max(1) as f64;
                (per_tick as usize).clamp(1, max)
            }
        }
    }

    /// Account for `bytes` just sent and return how long to wait.
    fn advance(&mut self, bytes: u64, now: Instant) -> Duration {
        let Some(rate) = self.bytes_per_sec else {
            return Duration::ZERO;
        };
        self.due += Duration::from_secs_f64(bytes as f64 / rate);
        if let Some(oldest) = now.checked_sub(MAX_CATCH_UP) {
            self.due = self.due.max(oldest);
        }
        self.due.saturating_duration_since(now)
    }

    /// Account for `bytes` just sent and wait until more may go out.
    pub async fn sent(&mut self, bytes: u64) {
        let wait = self.advance(bytes, Instant::now());
        self.unyielded += 1;
        if wait >= TIMER_TICK {
            tokio::time::sleep(wait).await;
        } else if self.unyielded < 256 {
            return;
        } else {
            tokio::task::yield_now().await;
        }
        self.unyielded = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_the_average_rate_and_drops_long_stalls() {
        // 8 Mbps = 1000 bytes per ms.
        let mut p = Pacer::new(8_000_000);
        let t0 = p.due;
        assert_eq!(p.advance(1000, t0), Duration::from_millis(1));
        // Woke 4 ms late: no waiting until the schedule catches up.
        let late = t0 + Duration::from_millis(5);
        assert_eq!(p.advance(1000, late), Duration::ZERO);
        assert_eq!(p.advance(4000, late), Duration::from_millis(1));
        // A one-second stall owes at most MAX_CATCH_UP.
        let stalled = t0 + Duration::from_secs(1);
        assert_eq!(p.advance(1000, stalled), Duration::ZERO);
        assert_eq!(p.advance(21_000, stalled), Duration::from_millis(1));
    }

    #[test]
    fn bursts_cover_one_tick() {
        assert_eq!(Pacer::new(0).burst(1200, 64), 64);
        assert_eq!(Pacer::new(100_000_000).burst(1200, 64), 10);
        assert_eq!(Pacer::new(1_000_000).burst(1200, 64), 1);
    }
}

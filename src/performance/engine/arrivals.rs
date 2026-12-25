//! Receiver-side accounting for uploads.
//!
//! A sender only knows when bytes entered a local buffer, which on a slow or
//! long path is well before they are delivered. The server therefore records
//! when payload actually arrived and hands that timeline back to the client,
//! which reports it as the result.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Default bucket width.
const BUCKET: Duration = Duration::from_millis(100);

/// Payload bytes received per fixed-width interval since the transfer began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrivalSeries {
    pub width_us: u64,
    /// When the last byte arrived, so a final partial bucket isn't mistaken
    /// for a slow full one.
    pub end_us: u64,
    pub buckets: Vec<u64>,
}

impl Default for ArrivalSeries {
    fn default() -> Self {
        Self::with_width(BUCKET)
    }
}

impl ArrivalSeries {
    pub fn with_width(width: Duration) -> Self {
        Self {
            width_us: (width.as_micros() as u64).max(1),
            end_us: 0,
            buckets: Vec::new(),
        }
    }

    /// Record `bytes` arriving `elapsed` after the transfer began.
    pub fn record(&mut self, elapsed: Duration, bytes: u64) {
        let us = elapsed.as_micros() as u64;
        let bucket = (us / self.width_us) as usize;
        if bucket >= self.buckets.len() {
            self.buckets.resize(bucket + 1, 0);
        }
        self.buckets[bucket] += bytes;
        self.end_us = self.end_us.max(us);
    }

    /// Like [`record`](Self::record), folding anything beyond the first `max`
    /// buckets into the last of them.
    pub fn record_bounded(&mut self, elapsed: Duration, bytes: u64, max: usize) {
        let limit = Duration::from_micros(self.width_us * max as u64 - 1);
        self.record(elapsed.min(limit), bytes);
    }

    pub fn total_bytes(&self) -> u64 {
        self.buckets.iter().sum()
    }

    /// `(offset, duration, bytes)` in microseconds for each non-empty bucket.
    pub fn intervals(&self) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
        self.buckets
            .iter()
            .enumerate()
            .filter(|(_, bytes)| **bytes > 0)
            .map(|(i, bytes)| {
                let from = i as u64 * self.width_us;
                let to = (from + self.width_us).min(self.end_us.max(from + 1));
                (from, to - from, *bytes)
            })
    }
}

/// Identifies one upload stream, chosen at random by the client.
pub type SessionId = [u8; 16];

/// Sessions kept for collection before the oldest is dropped.
const MAX_SESSIONS: usize = 1024;

/// A live upload's timeline: the data path writes it while a report request
/// may be reading it.
#[derive(Clone)]
pub struct Arrivals {
    started: Instant,
    series: Arc<Mutex<ArrivalSeries>>,
}

impl Arrivals {
    pub fn record(&self, bytes: u64) {
        self.series.lock().record(self.started.elapsed(), bytes);
    }
}

/// The server's recent upload sessions, shared by all of its connections.
#[derive(Clone, Default)]
pub struct SessionStore(Arc<Mutex<VecDeque<(SessionId, Arrivals)>>>);

impl SessionStore {
    /// Start recording a session; its clock begins now.
    pub fn begin(&self, id: SessionId) -> Arrivals {
        let arrivals = Arrivals {
            started: Instant::now(),
            series: Arc::default(),
        };
        let mut sessions = self.0.lock();
        if sessions.len() >= MAX_SESSIONS {
            sessions.pop_front();
        }
        sessions.push_back((id, arrivals.clone()));
        arrivals
    }

    /// Hand over a session's timeline and forget the session.
    pub fn take(&self, id: &SessionId) -> Option<ArrivalSeries> {
        let mut sessions = self.0.lock();
        let index = sessions.iter().position(|(other, _)| other == id)?;
        let (_, arrivals) = sessions.remove(index)?;
        let series = arrivals.series.lock().clone();
        Some(series)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_conserve_bytes_and_trim_the_last_interval() {
        let mut s = ArrivalSeries::with_width(Duration::from_millis(100));
        s.record(Duration::from_millis(10), 5);
        s.record(Duration::from_millis(350), 7);
        assert_eq!(s.buckets, [5, 0, 0, 7]);
        assert_eq!(s.total_bytes(), 12);
        assert_eq!(
            s.intervals().collect::<Vec<_>>(),
            [(0, 100_000, 5), (300_000, 50_000, 7)]
        );
    }

    #[test]
    fn sessions_are_collected_once_and_bounded() {
        let store = SessionStore::default();
        store.begin([1; 16]).record(42);
        assert_eq!(store.take(&[1; 16]).unwrap().total_bytes(), 42);
        assert!(store.take(&[1; 16]).is_none());

        store.begin([2; 16]);
        for i in 0..MAX_SESSIONS as u128 {
            store.begin((i + 1000).to_le_bytes());
        }
        assert!(store.take(&[2; 16]).is_none(), "oldest session is evicted");
    }
}

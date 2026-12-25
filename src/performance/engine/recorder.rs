//! Per-stream sample recorder shared by every bulk-transfer client.

use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use super::sampler::{offset_us, sample_is_warmup};
use crate::report::{ConnectionError, Sample};

/// Operations shorter than this are merged into one sample. Far finer than
/// any window the report analyses, and it keeps a multi-gigabit run from
/// recording one sample per socket read.
const MIN_SAMPLE: Duration = Duration::from_millis(10);

/// Collects one stream's samples and mirrors them to the live progress
/// collector.
pub struct StreamRecorder {
    start: Instant,
    warmup: Duration,
    live: UnboundedSender<Sample>,
    samples: Vec<Sample>,
    pending: Option<(Instant, u64)>,
}

impl StreamRecorder {
    pub fn new(start: Instant, warmup: Duration, live: UnboundedSender<Sample>) -> Self {
        Self {
            start,
            warmup,
            live,
            samples: Vec::new(),
            pending: None,
        }
    }

    /// Record `bytes` moved by an operation that began at `op_start` and
    /// finished now.
    pub fn transferred(&mut self, op_start: Instant, bytes: u64) {
        let (since, total) = self.pending.get_or_insert((op_start, 0));
        *total += bytes;
        if since.elapsed() >= MIN_SAMPLE {
            self.flush();
        }
    }

    /// Record a failed operation that began at `op_start`.
    pub fn failed(&mut self, op_start: Instant, error: ConnectionError) {
        self.flush();
        let (t, us, warmup) = self.interval(op_start);
        self.push(Sample::failure(t, us, error, 0, warmup));
    }

    /// Finish recording and hand back the samples.
    pub fn finish(mut self) -> Vec<Sample> {
        self.flush();
        self.samples
    }

    fn flush(&mut self) {
        if let Some((since, bytes)) = self.pending.take()
            && bytes > 0
        {
            let (t, us, warmup) = self.interval(since);
            self.push(Sample::success(t, us, bytes, warmup));
        }
    }

    fn interval(&self, since: Instant) -> (u64, u64, bool) {
        let t = offset_us(self.start, since);
        let us = since.elapsed().as_micros() as u64;
        (t, us, sample_is_warmup(t + us, self.warmup))
    }

    fn push(&mut self, sample: Sample) {
        let _ = self.live.send(sample.clone());
        self.samples.push(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_quick_operations_without_losing_bytes() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut r = StreamRecorder::new(Instant::now(), Duration::ZERO, tx);
        for _ in 0..1000 {
            r.transferred(Instant::now(), 10);
        }
        r.failed(Instant::now(), ConnectionError::Timeout("x".into()));
        r.transferred(Instant::now(), 5);
        let samples = r.finish();
        assert!(samples.len() < 100, "{} samples", samples.len());
        assert_eq!(samples.iter().map(|s| s.bytes).sum::<u64>(), 10_005);
        assert_eq!(samples.iter().filter(|s| !s.is_success()).count(), 1);
    }
}

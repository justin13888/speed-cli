//! Per-stream sample recorder shared by every bulk-transfer client.

use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use super::arrivals::ArrivalSeries;
use super::sampler::{offset_us, sample_is_warmup};
use crate::report::{ConnectionError, MeasuredBy, Sample, StreamSamples, ThroughputResult};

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

    /// Record what the receiver saw of a transfer that began at `since`.
    pub fn arrived(&mut self, since: Instant, series: &ArrivalSeries) {
        self.flush();
        let base = offset_us(self.start, since);
        for (from, us, bytes) in series.intervals() {
            let t = base + from;
            let warmup = sample_is_warmup(t + us, self.warmup);
            self.push(Sample::success(t, us, bytes, warmup));
        }
    }

    /// Record a failed operation that began at `op_start`.
    pub fn failed(&mut self, op_start: Instant, error: ConnectionError) {
        self.flush();
        let (t, us, warmup) = self.interval(op_start);
        self.push(Sample::failure(t, us, error, 0, warmup));
    }

    /// Finish recording a stream whose samples describe delivered bytes: a
    /// download, or an upload fed from the receiver's timeline.
    pub fn finish(mut self) -> StreamOutput {
        self.flush();
        StreamOutput {
            samples: self.samples,
            measured_by: MeasuredBy::Receiver,
            requests: 0,
        }
    }

    /// Finish an upload whose samples so far are the sender's own view,
    /// replacing them with the receiver's timelines (one per connection the
    /// stream used). Failures are kept. Without the timelines the sender's
    /// view stands, marked as such.
    pub fn finish_upload(
        mut self,
        timelines: Option<Vec<(Instant, ArrivalSeries)>>,
    ) -> StreamOutput {
        self.flush();
        let Some(timelines) = timelines else {
            tracing::warn!(
                "no delivery report from the server; upload throughput is the sender's view \
                 and may read high"
            );
            return StreamOutput {
                measured_by: MeasuredBy::Sender,
                ..self.finish()
            };
        };
        self.samples.retain(|s| !s.is_success());
        // The live display already has the sender's samples.
        self.live = tokio::sync::mpsc::unbounded_channel().0;
        for (since, series) in &timelines {
            self.arrived(*since, series);
        }
        self.samples.sort_by_key(|s| s.t_start_us);
        self.finish()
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

/// An upload payload, random so compressing middleboxes can't shrink it.
pub fn random_payload(size: usize) -> bytes::Bytes {
    use rand::RngCore as _;
    let mut data = vec![0u8; size.max(1)];
    rand::rng().fill_bytes(&mut data);
    data.into()
}

/// What one stream's task hands back.
#[derive(Default)]
pub struct StreamOutput {
    pub samples: Vec<Sample>,
    pub measured_by: MeasuredBy,
    /// HTTP requests completed inside the measurement window.
    pub requests: u64,
}

/// Fold joined stream tasks into a result. A task that panicked contributes
/// an empty stream, so stream ids stay stable.
pub fn collect_streams(
    label: &str,
    joined: Vec<Result<StreamOutput, tokio::task::JoinError>>,
    warmup: Duration,
    duration: Duration,
) -> ThroughputResult {
    let mut measured_by = MeasuredBy::Receiver;
    let streams = joined
        .into_iter()
        .enumerate()
        .map(|(idx, output)| {
            let output = output.unwrap_or_else(|e| {
                tracing::error!("{label} task {idx} panicked or was cancelled: {e}");
                StreamOutput::default()
            });
            if output.measured_by == MeasuredBy::Sender {
                measured_by = MeasuredBy::Sender;
            }
            StreamSamples {
                stream_id: idx as u32,
                start_offset_us: output.samples.first().map(|s| s.t_start_us).unwrap_or(0),
                samples: output.samples,
            }
        })
        .collect();
    let mut result = ThroughputResult::new(streams, warmup, duration);
    result.measured_by = measured_by;
    result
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
        let samples = r.finish().samples;
        assert!(samples.len() < 100, "{} samples", samples.len());
        assert_eq!(samples.iter().map(|s| s.bytes).sum::<u64>(), 10_005);
        assert_eq!(samples.iter().filter(|s| !s.is_success()).count(), 1);
    }

    #[test]
    fn upload_reports_the_receivers_view_and_keeps_failures() {
        let start = Instant::now();
        let recorder = || {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let mut r = StreamRecorder::new(start, Duration::ZERO, tx);
            r.transferred(start, 1_000_000); // buffered locally
            r.failed(start, ConnectionError::Timeout("x".into()));
            r
        };
        let mut series = ArrivalSeries::default();
        series.record(Duration::from_millis(50), 600_000);

        let out = recorder().finish_upload(Some(vec![(start, series)]));
        assert_eq!(out.measured_by, MeasuredBy::Receiver);
        assert_eq!(out.samples.iter().map(|s| s.bytes).sum::<u64>(), 600_000);
        assert_eq!(out.samples.iter().filter(|s| !s.is_success()).count(), 1);

        let out = recorder().finish_upload(None);
        assert_eq!(out.measured_by, MeasuredBy::Sender);
        assert_eq!(out.samples.iter().map(|s| s.bytes).sum::<u64>(), 1_000_000);
    }
}

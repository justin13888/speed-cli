//! Shared measurement engine: the warmup-aware sampling primitives, the
//! generic stats collector, and progress-bar plumbing that every protocol
//! client builds on. Centralizing these keeps the per-protocol clients thin
//! and gives throughput/latency timing a single source of truth.

pub mod arrivals;
pub mod collector;
pub mod progress;
pub mod recorder;
mod sampler;

pub use arrivals::{ArrivalSeries, Arrivals, SessionId, SessionStore};
pub use collector::{LatencyStatsCollector, ThroughputStatsCollector};
pub use progress::{ProgressBarType, create_progress_bar};
pub use recorder::{StreamOutput, StreamRecorder, collect_streams, random_payload};
pub use sampler::{offset_us, sample_is_warmup};

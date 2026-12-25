use axum::http::HeaderMap;
use chrono::Utc;
use colored::Colorize as _;
use eyre::{Context, Result};
use reqwest::ClientBuilder;
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use std::{
    sync::Once,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use tracing::trace;

use crate::{
    TestType,
    constants::{HTTP2_CONNECTION_WINDOW, HTTP2_MAX_FRAME_SIZE, HTTP2_STREAM_WINDOW},
    performance::engine::{
        ArrivalSeries, LatencyStatsCollector, ProgressBarType, StreamOutput, StreamRecorder,
        ThroughputStatsCollector, collect_streams, create_progress_bar, offset_us, random_payload,
    },
    performance::http::HttpVersion,
    performance::http::server::decode_base64_urlsafe,
    performance::http::transport::HttpClient,
    report::{
        ConnectionError, ConnectionTimings, HttpTestConfig, LatencyMeasurement, LatencyResult,
        NetworkTestResult, PeerIdentity, TestReport, ThroughputResult,
    },
    utils::format::format_bytes,
};

const SERVER_ID_HEADER: &str = "x-speed-cli-server-id";

fn parse_server_identity(headers: &HeaderMap) -> Option<PeerIdentity> {
    let value = headers.get(SERVER_ID_HEADER)?.to_str().ok()?;
    let bytes = decode_base64_urlsafe(value)?;
    ciborium::from_reader::<PeerIdentity, _>(bytes.as_slice()).ok()
}

static CRYPTO_PROVIDER_INIT: Once = Once::new();

fn ensure_crypto_provider() {
    CRYPTO_PROVIDER_INIT.call_once(|| {
        let _ = CryptoProvider::install_default(aws_lc_rs::default_provider());
    });
}

pub async fn run_http_test(config: HttpTestConfig) -> Result<TestReport> {
    tracing::info!(
        "{}",
        format!(
            "Starting {} speed test to server {}...",
            config.http_version,
            config.server_url.cyan()
        )
        .green()
        .bold()
    );

    let start_time = Utc::now();

    let mut result = NetworkTestResult::new_http().with_accounting(config.accounting);

    let client = create_http_client(&config).await?;

    let info_url = format!("{}/info", config.server_url);
    let (server_identity, preflight_remote) =
        match tokio::time::timeout(Duration::from_secs(5), client.get(&info_url)).await {
            Ok(Ok((head, _))) => (parse_server_identity(&head.headers), head.remote_addr),
            Ok(Err(e)) => {
                return Err(eyre::eyre!(
                    "Server pre-flight check failed for {info_url}: {e}"
                ));
            }
            Err(_) => {
                return Err(eyre::eyre!(
                    "Server pre-flight check timed out after 5s ({info_url})"
                ));
            }
        };

    // Time to first byte on a warmed connection: the pre-flight above already
    // established the TCP/TLS (or QUIC) connection, so this probe's
    // request-sent → response-headers time isolates request→first-byte without
    // connection-setup cost. `reqwest` doesn't expose the underlying TCP/TLS
    // split or the HTTP/3 QUIC handshake, so TTFB is the handshake metric we
    // can report for HTTP. Best-effort — a failed probe just leaves it unset.
    {
        let probe_start = Instant::now();
        let latency_url = format!("{}/latency", config.server_url);
        if client.head(&latency_url).await.is_ok() {
            result.connection = Some(ConnectionTimings {
                ttfb_us: Some(probe_start.elapsed().as_micros() as u64),
                ..Default::default()
            });
        }
    }

    let transfer = Transfer::new(&client, &config);
    match config.test_type {
        TestType::LatencyOnly => {
            result.latency =
                measure_http_latency(&client, &config.server_url, config.duration, config.warmup)
                    .await?;
        }
        TestType::Download => {
            for &size in &config.payload_sizes {
                result.download.insert(size, transfer.download(size).await?);
            }
        }
        TestType::Upload => {
            for &size in &config.payload_sizes {
                result.upload.insert(size, transfer.upload(size).await?);
            }
        }
        TestType::Bidirectional => {
            for &size in &config.payload_sizes {
                result.download.insert(size, transfer.download(size).await?);
                result.upload.insert(size, transfer.upload(size).await?);
            }
        }
        TestType::Simultaneous => {
            for &size in &config.payload_sizes {
                let (download, upload) =
                    tokio::join!(transfer.download(size), transfer.upload(size));
                result.download.insert(size, download?);
                result.upload.insert(size, upload?);
            }
        }
        TestType::FullDuplex => {
            return Err(eyre::eyre!(
                "FullDuplex test type is TCP-only; HTTP is request/response. \
                 Use --type=simultaneous for parallel up/down on HTTP."
            ));
        }
        TestType::LatencyUnderLoad => {
            return Err(eyre::eyre!(
                "latency-under-load is UDP-only; use --protocol udp"
            ));
        }
    }

    let mut report: TestReport = (start_time, config, result).into();
    // Reqwest doesn't expose the underlying socket's local_addr; we
    // record the server-side address only.
    report.peers.client.remote_addr = preflight_remote;
    report.peers.server.identity = server_identity;
    Ok(report)
}

async fn create_http_client(config: &HttpTestConfig) -> Result<HttpClient> {
    ensure_crypto_provider();
    if matches!(config.http_version, HttpVersion::HTTP3) {
        return HttpClient::connect_h3(config).await;
    }

    let mut builder = ClientBuilder::new()
        // Measure the path to the server, never the path to whatever proxy
        // HTTP_PROXY happens to name.
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(100)
        .tcp_keepalive(Duration::from_secs(60))
        .tcp_nodelay(true)
        .use_rustls_tls()
        .danger_accept_invalid_certs(true)
        .local_address(config.local.addr);

    #[cfg(target_os = "linux")]
    if let Some(interface) = &config.local.interface {
        builder = builder.interface(interface);
    }

    match config.http_version {
        HttpVersion::HTTP1 => {
            builder = builder.http1_only();
        }
        HttpVersion::HTTP2 | HttpVersion::H2C => {
            // Explicit large flow-control windows rather than adaptive: reqwest's
            // adaptive window *overrides* these setters and sizes from the
            // bandwidth-delay product, which collapses to the 64 KiB default on a
            // low-latency path and throttles throughput. See constants for why.
            //
            // NOTE: the receive (download) direction is fully tunable here, and
            // the server raises its send buffer to match (see
            // `HTTP2_MAX_SEND_BUF`). The client *send* (upload) direction is
            // bounded by hyper-util's 400 KB default send buffer, which reqwest
            // 0.12 does not expose a setter for — so h2/h2c uploads over a single
            // multiplexed connection can still under-perform HTTP/1. Revisit if
            // reqwest adds `http2_max_send_buf_size`.
            builder = builder
                .http2_prior_knowledge()
                .http2_initial_stream_window_size(HTTP2_STREAM_WINDOW)
                .http2_initial_connection_window_size(HTTP2_CONNECTION_WINDOW)
                .http2_max_frame_size(HTTP2_MAX_FRAME_SIZE);
        }
        HttpVersion::HTTP3 => unreachable!("handled above"),
    }

    let client = builder.build().context("Failed to create HTTP client")?;
    Ok(HttpClient::Tcp(client))
}

async fn measure_http_latency(
    client: &HttpClient,
    server_url: &str,
    duration: Duration,
    warmup: Duration,
) -> Result<Option<LatencyResult>> {
    let url = format!("{server_url}/latency");
    let mut measurements = Vec::new();

    tracing::info!("Measuring HTTP latency for {duration:?}...");

    let progress_bar = create_progress_bar(ProgressBarType::Latency, duration);
    let start = Instant::now();
    let (stats_collector, tx) = LatencyStatsCollector::new(progress_bar.clone(), start, duration);

    while start.elapsed() < duration {
        let request_start = Instant::now();
        let t_start_us = offset_us(start, request_start);
        let in_warmup = start.elapsed() < warmup;
        match stall_guard(client.head(&url)).await {
            Ok(_response) => {
                let rtt_us = request_start.elapsed().as_micros() as u64;
                let measurement = LatencyMeasurement::success(t_start_us, rtt_us);
                if !in_warmup {
                    measurements.push(measurement.clone());
                    let _ = tx.send(measurement);
                }
            }
            Err(e) => {
                let measurement = LatencyMeasurement::dropped(t_start_us);
                if !in_warmup {
                    measurements.push(measurement.clone());
                    let _ = tx.send(measurement);
                }
                trace!("HTTP request error while measuring latency: {e:?}");
            }
        }

        sleep(Duration::from_millis(100)).await;
    }

    drop(tx);

    measurements = stats_collector
        .finish(progress_bar, "Latency measurement complete".to_string())
        .await;

    if measurements.is_empty() {
        return Ok(None);
    }

    Ok(Some(LatencyResult {
        measurements,
        timestamp: chrono::Utc::now(),
    }))
}

/// Parameters shared by the HTTP throughput runs of one test.
#[derive(Clone)]
struct Transfer {
    client: HttpClient,
    server_url: String,
    connections: usize,
    chunk_size: usize,
    duration: Duration,
    warmup: Duration,
}

impl Transfer {
    fn new(client: &HttpClient, config: &HttpTestConfig) -> Self {
        Self {
            client: client.clone(),
            server_url: config.server_url.clone(),
            connections: config.parallel_connections,
            chunk_size: config.chunk_size,
            duration: config.duration,
            warmup: config.warmup,
        }
    }

    async fn download(&self, payload_size: usize) -> Result<ThroughputResult> {
        self.run(ProgressBarType::Download, payload_size, |t, start, rec| {
            t.download_stream(payload_size, start, rec)
        })
        .await
    }

    async fn upload(&self, payload_size: usize) -> Result<ThroughputResult> {
        // One immutable random chunk, shared by every request of every task:
        // cloning `Bytes` only bumps a refcount.
        let chunk = random_payload(self.chunk_size.min(payload_size));
        self.run(ProgressBarType::Upload, payload_size, |t, start, rec| {
            t.upload_stream(payload_size, chunk.clone(), start, rec)
        })
        .await
    }

    /// Run one task per connection and fold their output into a result.
    async fn run<F, Fut>(
        &self,
        direction: ProgressBarType,
        payload_size: usize,
        task: F,
    ) -> Result<ThroughputResult>
    where
        F: Fn(Self, Instant, StreamRecorder) -> Fut,
        Fut: Future<Output = StreamOutput> + Send + 'static,
    {
        let label = match direction {
            ProgressBarType::Upload => "upload",
            _ => "download",
        };
        tracing::info!(
            "Starting {label} test with {} payload size and {} parallel connections...",
            format_bytes(payload_size).yellow(),
            self.connections.to_string().yellow()
        );
        let progress_bar = create_progress_bar(direction, self.duration);
        let start = Instant::now();
        let (collector, tx) =
            ThroughputStatsCollector::new(progress_bar.clone(), start, self.duration);

        let tasks: Vec<_> = (0..self.connections)
            .map(|_| {
                let recorder = StreamRecorder::new(start, self.warmup, tx.clone());
                tokio::spawn(task(self.clone(), start, recorder))
            })
            .collect();
        drop(tx);

        let joined = futures::future::join_all(tasks).await;
        let _ = collector
            .finish(progress_bar, format!("HTTP {label} complete"))
            .await;
        let requests = joined.iter().flatten().map(|o| o.requests).sum();
        let mut result = collect_streams(label, joined, self.warmup, self.duration);
        result.completed_requests = Some(requests);
        Ok(result)
    }

    fn in_window(&self, start: Instant) -> bool {
        (self.warmup..self.duration).contains(&start.elapsed())
    }

    /// Back-to-back GETs until the deadline, sampled as body data arrives.
    /// The request in flight at the deadline is dropped: its bytes up to
    /// that point are already recorded.
    async fn download_stream(
        self,
        payload_size: usize,
        start: Instant,
        mut recorder: StreamRecorder,
    ) -> StreamOutput {
        let deadline = tokio::time::Instant::from_std(start + self.duration);
        let url = format!(
            "{}/download?size={payload_size}&chunk_size={}",
            self.server_url, self.chunk_size
        );
        let mut completed = 0;
        let mut failures = 0;
        while start.elapsed() < self.duration && failures < MAX_FAILURES {
            let request = self.download_once(&url, deadline, &mut recorder);
            let request_start = Instant::now();
            match tokio::time::timeout_at(deadline, request).await {
                Ok(Ok(())) => completed += u64::from(self.in_window(start)),
                Ok(Err(e)) => {
                    recorder.failed(request_start, e);
                    failures += 1;
                    sleep(RETRY_DELAY).await;
                }
                Err(_) => break,
            }
        }
        StreamOutput {
            requests: completed,
            ..recorder.finish()
        }
    }

    async fn download_once(
        &self,
        url: &str,
        deadline: tokio::time::Instant,
        recorder: &mut StreamRecorder,
    ) -> std::result::Result<(), ConnectionError> {
        let mut op_start = Instant::now();
        let (_, mut body) = stall_guard(self.client.get(url)).await?;
        while let Some(chunk) = stall_guard(body.chunk()).await? {
            recorder.transferred(op_start, chunk.len() as u64);
            op_start = Instant::now();
            // The caller's timeout can't fire while data is always ready.
            if tokio::time::Instant::now() >= deadline {
                std::future::pending::<()>().await;
            }
        }
        Ok(())
    }

    /// Back-to-back POSTs. The server answers each with a timeline of when
    /// its bytes arrived, and only that is reported.
    async fn upload_stream(
        self,
        payload_size: usize,
        chunk: bytes::Bytes,
        start: Instant,
        mut recorder: StreamRecorder,
    ) -> StreamOutput {
        let deadline = start + self.duration;
        let url = format!("{}/upload", self.server_url);
        let mut completed = 0;
        let mut failures = 0;
        while start.elapsed() < self.duration && failures < MAX_FAILURES {
            let request_start = Instant::now();
            let request = upload_once(&self, &url, payload_size, chunk.clone(), deadline);
            // The body ends at the deadline, so what is left afterwards is
            // only the drain of data already in flight.
            let limit = self.duration.saturating_sub(start.elapsed()) + STALL_TIMEOUT;
            let outcome = tokio::time::timeout(limit, request)
                .await
                .unwrap_or_else(|_| {
                    Err(ConnectionError::Timeout(
                        "the server did not confirm the upload".into(),
                    ))
                });
            match outcome {
                Ok(series) => {
                    // The reply follows the last byte directly, which dates
                    // the timeline far better than the request does: that
                    // may have queued behind megabytes of other streams.
                    let began = Instant::now()
                        .checked_sub(Duration::from_micros(series.end_us))
                        .unwrap_or(request_start);
                    recorder.arrived(began.max(request_start), &series);
                    completed += u64::from(self.in_window(start));
                }
                Err(e) => {
                    recorder.failed(request_start, e);
                    failures += 1;
                    sleep(RETRY_DELAY).await;
                }
            }
        }
        StreamOutput {
            requests: completed,
            ..recorder.finish()
        }
    }
}

/// Give up on a request that makes no progress for this long. There is
/// deliberately no limit on a request's *total* time: a large body over a
/// slow link is exactly what a speed test has to sit through.
const STALL_TIMEOUT: Duration = Duration::from_secs(15);
/// Stop hammering a server after this many failed requests on one stream.
const MAX_FAILURES: u32 = 5;
const RETRY_DELAY: Duration = Duration::from_millis(200);

async fn stall_guard<T>(
    op: impl Future<Output = std::result::Result<T, ConnectionError>>,
) -> std::result::Result<T, ConnectionError> {
    match tokio::time::timeout(STALL_TIMEOUT, op).await {
        Ok(result) => result,
        Err(_) => Err(ConnectionError::Timeout(format!(
            "no progress for {STALL_TIMEOUT:?}"
        ))),
    }
}

/// Upload up to `payload_size` bytes as a single streamed POST, ending the
/// body early at `deadline`. Returns when the server says it arrived.
async fn upload_once(
    transfer: &Transfer,
    url: &str,
    payload_size: usize,
    chunk: bytes::Bytes,
    deadline: Instant,
) -> std::result::Result<ArrivalSeries, ConnectionError> {
    let body = futures::stream::unfold(payload_size, move |remaining| {
        let next = (remaining > 0 && Instant::now() < deadline).then(|| {
            let n = remaining.min(chunk.len());
            (chunk.slice(0..n), remaining - n)
        });
        std::future::ready(next)
    });
    let reply = transfer.client.post(url, body).await?;
    serde_json::from_slice(&reply)
        .map_err(|e| ConnectionError::TransferFailed(format!("unexpected upload response: {e}")))
}

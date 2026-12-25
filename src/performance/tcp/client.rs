use chrono::Utc;
use colored::Colorize as _;
use eyre::Result;

use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::future::join_all;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout, timeout_at};
use tracing::trace;

use crate::{
    TestType,
    performance::engine::{
        ArrivalSeries, LatencyStatsCollector, ProgressBarType, SessionId, StreamOutput,
        StreamRecorder, ThroughputStatsCollector, collect_streams, create_progress_bar, offset_us,
        random_payload,
    },
    performance::handshake::{REPORT_TIMEOUT, client_report_io, upload_command},
    performance::tcp::handshake::client_hello,
    report::{
        ConnectionError, ConnectionTimings, LatencyMeasurement, LatencyResult, NetworkTestResult,
        PeerIdentity, TcpTestConfig, TestReport, ThroughputResult,
    },
    utils::format::format_bytes,
    utils::net::{LocalBind, connect_tcp, host_port},
};

pub async fn run_tcp_client(config: TcpTestConfig) -> Result<TestReport> {
    let server_addr = host_port(&config.server, config.port);

    tracing::info!(
        "{}",
        format!("Starting TCP test to server {}...", server_addr.cyan())
            .green()
            .bold()
    );

    // Pre-flight: confirm we can reach the server before running the full
    // test. Saves the user a 30-second timeout when the server is down.
    // The pre-flight socket also carries the addresses we record on the
    // report's local view, so the report knows which client/server pair
    // it describes.
    let connect_start = Instant::now();
    let (preflight_local, preflight_peer) = match tokio::time::timeout(
        Duration::from_secs(5),
        connect_tcp(&server_addr, config.socket_buffer, &config.local),
    )
    .await
    {
        Ok(Ok(stream)) => (stream.local_addr().ok(), stream.peer_addr().ok()),
        Ok(Err(e)) => {
            return Err(eyre::eyre!(
                "TCP pre-flight connect to {} failed: {}",
                server_addr,
                e
            ));
        }
        Err(_) => {
            return Err(eyre::eyre!(
                "TCP pre-flight connect to {} timed out after 5s",
                server_addr
            ));
        }
    };
    // The pre-flight connect is a clean TCP three-way handshake to the test
    // endpoint, so its wall-clock time is the TCP handshake time.
    let tcp_handshake_us = connect_start.elapsed().as_micros() as u64;

    // Identity handshake on a fresh connection. Also proves the server serves
    // us, not merely accepts and drops the connection, which would otherwise
    // read as a link with zero throughput.
    let hello = client_hello(&server_addr, &PeerIdentity::local(), &config.local)
        .await
        .ok_or_else(|| {
            eyre::eyre!(
                "{server_addr} accepted the connection but didn't answer; \
                 check the server's --allow list"
            )
        })?;

    let start_time = Utc::now();

    let mut result = NetworkTestResult::new_tcp().with_accounting(config.accounting);
    result.connection = Some(ConnectionTimings {
        tcp_handshake_us: Some(tcp_handshake_us),
        ..Default::default()
    });

    let transfer = Transfer::new(&config);
    match config.test_type {
        TestType::LatencyOnly => {
            result.latency = measure_tcp_latency(&config).await?;
        }
        TestType::Download => {
            for &size in &config.payload_sizes {
                result.download.insert(size, transfer.download().await);
            }
        }
        TestType::Upload => {
            for &size in &config.payload_sizes {
                result.upload.insert(size, transfer.upload(size).await);
            }
        }
        TestType::Bidirectional => {
            for &size in &config.payload_sizes {
                result.download.insert(size, transfer.download().await);
                result.upload.insert(size, transfer.upload(size).await);
            }
        }
        TestType::Simultaneous => {
            for &size in &config.payload_sizes {
                let (download, upload) = tokio::join!(transfer.download(), transfer.upload(size));
                result.download.insert(size, download);
                result.upload.insert(size, upload);
            }
        }
        TestType::FullDuplex => {
            for &size in &config.payload_sizes {
                let (download, upload) = transfer.full_duplex(size).await;
                result.download.insert(size, download);
                result.upload.insert(size, upload);
            }
        }
        TestType::LatencyUnderLoad => {
            return Err(eyre::eyre!(
                "latency-under-load is UDP-only; use --protocol udp"
            ));
        }
    }

    let mut report: TestReport = (start_time, config, result).into();
    report.peers.client.local_addr = preflight_local;
    report.peers.client.remote_addr = preflight_peer;
    report.peers.server.identity = Some(hello.server_identity);
    report.peers.server.observed_client_addr = Some(hello.observed_client_addr);
    Ok(report)
}

/// Measure TCP application-level RTT on a *warmed* TCP connection by
/// pinging the server's `'P'` handler. Distinct from connect-time
/// latency: a TCP three-way handshake involves an extra packet round
/// and is heavily influenced by syncookies / accept-queue depth, which
/// is not what most users mean by "TCP latency". This number is
/// directly comparable to UDP and HTTP RTT in this same tool.
async fn measure_tcp_latency(config: &TcpTestConfig) -> Result<Option<LatencyResult>> {
    let addr = host_port(&config.server, config.port);
    let duration = config.duration;
    let warmup = config.warmup;
    let mut measurements = Vec::new();

    tracing::info!("Measuring TCP in-stream RTT for {duration:?}...");

    let progress_bar = create_progress_bar(ProgressBarType::Latency, duration);
    let start = Instant::now();
    let (stats_collector, tx) = LatencyStatsCollector::new(progress_bar.clone(), start, duration);

    let mut stream = match connect_tcp(&addr, config.socket_buffer, &config.local).await {
        Ok(s) => s,
        Err(e) => {
            return Err(eyre::eyre!(
                "TCP latency: connect to {} failed: {}",
                addr,
                e
            ));
        }
    };
    if let Err(e) = stream.set_nodelay(true) {
        tracing::debug!("TCP set_nodelay failed on latency stream: {e}");
    }
    if let Err(e) = stream.write_all(b"P").await {
        return Err(eyre::eyre!(
            "TCP latency: failed to send 'P' command: {}",
            e
        ));
    }
    sleep(Duration::from_millis(10)).await;

    let mut send_buf = [0u8; 8];
    let mut recv_buf = [0u8; 8];
    let probe_interval = Duration::from_millis(10);

    while start.elapsed() < duration {
        let in_warmup = start.elapsed() < warmup;
        let probe_start = Instant::now();
        let t_start_us = offset_us(start, probe_start);
        let nonce: u64 = probe_start.elapsed().as_micros() as u64;
        send_buf.copy_from_slice(&nonce.to_le_bytes());
        let measurement = match stream.write_all(&send_buf).await {
            Ok(()) => {
                match tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut recv_buf))
                    .await
                {
                    Ok(Ok(_)) => {
                        let echoed = u64::from_le_bytes(recv_buf);
                        if echoed != nonce {
                            tracing::debug!("TCP latency: nonce mismatch, discarding sample");
                            LatencyMeasurement::dropped(t_start_us)
                        } else {
                            LatencyMeasurement::success(
                                t_start_us,
                                probe_start.elapsed().as_micros() as u64,
                            )
                        }
                    }
                    Ok(Err(e)) => {
                        trace!("TCP latency read error: {e}");
                        LatencyMeasurement::dropped(t_start_us)
                    }
                    Err(_) => {
                        tracing::debug!("TCP latency: read timeout, dropped sample");
                        LatencyMeasurement::dropped(t_start_us)
                    }
                }
            }
            Err(e) => {
                trace!("TCP latency write error: {e}");
                LatencyMeasurement::dropped(t_start_us)
            }
        };

        if !in_warmup {
            measurements.push(measurement.clone());
            let _ = tx.send(measurement);
        }

        sleep(probe_interval).await;
    }

    let _ = stream.shutdown().await;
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

/// Stop retrying a stream after this many connection failures, so a server
/// that went away can't turn the test into a busy loop.
const MAX_FAILURES: u32 = 5;
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// Parameters shared by the throughput runs of one test.
#[derive(Clone)]
struct Transfer {
    addr: String,
    connections: usize,
    read_buffer_size: usize,
    duration: Duration,
    warmup: Duration,
    socket_buffer: Option<usize>,
    local: LocalBind,
}

impl Transfer {
    fn new(config: &TcpTestConfig) -> Self {
        Self {
            addr: host_port(&config.server, config.port),
            connections: config.parallel_connections,
            read_buffer_size: config.read_buffer_size,
            duration: config.duration,
            warmup: config.warmup,
            socket_buffer: config.socket_buffer,
            local: config.local.clone(),
        }
    }

    async fn download(&self) -> ThroughputResult {
        tracing::info!(
            "Starting TCP download over {} connection(s)...",
            self.connections.to_string().yellow()
        );
        let bar = create_progress_bar(ProgressBarType::Download, self.duration);
        let start = Instant::now();
        let (collector, tx) = ThroughputStatsCollector::new(bar.clone(), start, self.duration);
        let tasks: Vec<_> = (0..self.connections)
            .map(|_| {
                let recorder = StreamRecorder::new(start, self.warmup, tx.clone());
                tokio::spawn(self.clone().download_stream(start, recorder))
            })
            .collect();
        drop(tx);
        let joined = join_all(tasks).await;
        let _ = collector.finish(bar, "Download complete".into()).await;
        collect_streams("TCP download", joined, self.warmup, self.duration)
    }

    async fn upload(&self, payload_size: usize) -> ThroughputResult {
        tracing::info!(
            "Starting TCP upload with {} payload size over {} connection(s)...",
            format_bytes(payload_size).yellow(),
            self.connections.to_string().yellow()
        );
        let payload = random_payload(payload_size);
        let bar = create_progress_bar(ProgressBarType::Upload, self.duration);
        let start = Instant::now();
        let (collector, tx) = ThroughputStatsCollector::new(bar.clone(), start, self.duration);
        let tasks: Vec<_> = (0..self.connections)
            .map(|_| {
                let recorder = StreamRecorder::new(start, self.warmup, tx.clone());
                tokio::spawn(self.clone().upload_stream(payload.clone(), start, recorder))
            })
            .collect();
        drop(tx);
        let joined = join_all(tasks).await;
        let _ = collector.finish(bar, "Upload complete".into()).await;
        collect_streams("TCP upload", joined, self.warmup, self.duration)
    }

    /// Read and write at once on every connection. Returns `(download, upload)`,
    /// directly comparable because both came from the same connections.
    async fn full_duplex(&self, payload_size: usize) -> (ThroughputResult, ThroughputResult) {
        tracing::info!(
            "Starting TCP full-duplex with {} payload size over {} connection(s)...",
            format_bytes(payload_size).yellow(),
            self.connections.to_string().yellow()
        );
        let payload = random_payload(payload_size);
        let dl_bar = create_progress_bar(ProgressBarType::Download, self.duration);
        let ul_bar = create_progress_bar(ProgressBarType::Upload, self.duration);
        let start = Instant::now();
        let (dl_collector, dl_tx) =
            ThroughputStatsCollector::new(dl_bar.clone(), start, self.duration);
        let (ul_collector, ul_tx) =
            ThroughputStatsCollector::new(ul_bar.clone(), start, self.duration);
        let tasks: Vec<_> = (0..self.connections)
            .map(|_| {
                let dl = StreamRecorder::new(start, self.warmup, dl_tx.clone());
                let ul = StreamRecorder::new(start, self.warmup, ul_tx.clone());
                tokio::spawn(
                    self.clone()
                        .full_duplex_stream(payload.clone(), start, dl, ul),
                )
            })
            .collect();
        drop((dl_tx, ul_tx));
        let mut downs = Vec::with_capacity(tasks.len());
        let mut ups = Vec::with_capacity(tasks.len());
        for joined in join_all(tasks).await {
            let (dl, ul) = joined.unwrap_or_else(|e| {
                tracing::error!("TCP full-duplex task panicked or was cancelled: {e}");
                Default::default()
            });
            downs.push(Ok(dl));
            ups.push(Ok(ul));
        }
        let _ = dl_collector
            .finish(dl_bar, "Full-duplex download complete".into())
            .await;
        let _ = ul_collector
            .finish(ul_bar, "Full-duplex upload complete".into())
            .await;
        (
            collect_streams("TCP full-duplex", downs, self.warmup, self.duration),
            collect_streams("TCP full-duplex", ups, self.warmup, self.duration),
        )
    }

    /// Connect and send `command`.
    async fn open(&self, command: &[u8]) -> std::io::Result<TcpStream> {
        let mut stream = connect_tcp(&self.addr, self.socket_buffer, &self.local).await?;
        if let Err(e) = stream.set_nodelay(true) {
            tracing::debug!("TCP set_nodelay failed: {e}");
        }
        stream.write_all(command).await?;
        Ok(stream)
    }

    fn deadline(&self, start: Instant) -> tokio::time::Instant {
        tokio::time::Instant::from_std(start + self.duration)
    }

    async fn download_stream(self, start: Instant, mut recorder: StreamRecorder) -> StreamOutput {
        let deadline = self.deadline(start);
        let mut failures = 0;
        while start.elapsed() < self.duration && failures < MAX_FAILURES {
            let attempt = Instant::now();
            match timeout_at(deadline, self.open(b"D")).await {
                Ok(Ok(mut stream)) => {
                    self.read_until(deadline, &mut stream, &mut recorder).await;
                    abort(stream);
                }
                Ok(Err(e)) => recorder.failed(attempt, connect_error(e)),
                Err(_) => break,
            }
            if start.elapsed() < self.duration {
                failures += 1;
                sleep(RETRY_DELAY).await;
            }
        }
        recorder.finish()
    }

    async fn upload_stream(
        self,
        payload: Bytes,
        start: Instant,
        mut recorder: StreamRecorder,
    ) -> StreamOutput {
        let deadline = self.deadline(start);
        let mut sessions = Vec::new();
        let mut failures = 0;
        while start.elapsed() < self.duration && failures < MAX_FAILURES {
            let attempt = Instant::now();
            let (session, command) = upload_command(b'U');
            match timeout_at(deadline, self.open(&command)).await {
                Ok(Ok(mut stream)) => {
                    sessions.push((Instant::now(), session));
                    write_until(deadline, &payload, &mut stream, &mut recorder).await;
                    abort(stream);
                }
                Ok(Err(e)) => recorder.failed(attempt, connect_error(e)),
                Err(_) => break,
            }
            if start.elapsed() < self.duration {
                failures += 1;
                sleep(RETRY_DELAY).await;
            }
        }
        recorder.finish_upload(self.timelines(sessions).await)
    }

    async fn full_duplex_stream(
        self,
        payload: Bytes,
        start: Instant,
        mut dl: StreamRecorder,
        mut ul: StreamRecorder,
    ) -> (StreamOutput, StreamOutput) {
        let deadline = self.deadline(start);
        let (session, command) = upload_command(b'F');
        let mut stream = match timeout_at(deadline, self.open(&command)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                let message = e.to_string();
                dl.failed(start, connect_error(e));
                ul.failed(start, ConnectionError::ConnectionFailed(message));
                return (dl.finish(), ul.finish());
            }
            Err(_) => return (dl.finish(), ul.finish()),
        };
        let began = Instant::now();
        let (mut read_half, mut write_half) = stream.split();
        tokio::join!(
            self.read_until(deadline, &mut read_half, &mut dl),
            write_until(deadline, &payload, &mut write_half, &mut ul),
        );
        abort(stream);
        let timelines = self.timelines(vec![(began, session)]).await;
        (dl.finish(), ul.finish_upload(timelines))
    }

    async fn read_until(
        &self,
        deadline: tokio::time::Instant,
        reader: &mut (impl AsyncRead + Unpin),
        recorder: &mut StreamRecorder,
    ) {
        let mut buf = vec![0u8; self.read_buffer_size];
        while tokio::time::Instant::now() < deadline {
            let op_start = Instant::now();
            match timeout_at(deadline, reader.read(&mut buf)).await {
                Ok(Ok(0)) => {
                    let e = "the server closed the connection mid-test".into();
                    return recorder.failed(op_start, ConnectionError::TransferFailed(e));
                }
                Ok(Ok(n)) => recorder.transferred(op_start, n as u64),
                Ok(Err(e)) => {
                    let e = ConnectionError::TransferFailed(e.to_string());
                    return recorder.failed(op_start, e);
                }
                Err(_) => return,
            }
        }
    }

    /// Fetch the server's arrival timeline for each session, or `None` if
    /// any of them is unavailable.
    async fn timelines(
        &self,
        sessions: Vec<(Instant, SessionId)>,
    ) -> Option<Vec<(Instant, ArrivalSeries)>> {
        let mut timelines = Vec::with_capacity(sessions.len());
        for (began, session) in sessions {
            let fetch = async {
                let mut stream = connect_tcp(&self.addr, self.socket_buffer, &self.local).await?;
                let (mut read_half, mut write_half) = stream.split();
                client_report_io(&mut read_half, &mut write_half, &session).await
            };
            match timeout(REPORT_TIMEOUT, fetch).await {
                Ok(Ok(series)) => timelines.push((began, series)),
                Ok(Err(e)) => {
                    tracing::debug!("TCP delivery report failed: {e}");
                    return None;
                }
                Err(_) => {
                    tracing::debug!("TCP delivery report timed out");
                    return None;
                }
            }
        }
        Some(timelines)
    }
}

fn connect_error(e: std::io::Error) -> ConnectionError {
    ConnectionError::ConnectionFailed(e.to_string())
}

async fn write_until(
    deadline: tokio::time::Instant,
    payload: &Bytes,
    writer: &mut (impl AsyncWrite + Unpin),
    recorder: &mut StreamRecorder,
) {
    // `timeout_at` polls the transfer first, so on a link that never makes it
    // wait the deadline has to be checked here too.
    while tokio::time::Instant::now() < deadline {
        let op_start = Instant::now();
        match timeout_at(deadline, writer.write_all(payload)).await {
            Ok(Ok(())) => recorder.transferred(op_start, payload.len() as u64),
            Ok(Err(e)) => {
                let e = ConnectionError::TransferFailed(e.to_string());
                return recorder.failed(op_start, e);
            }
            Err(_) => return,
        }
    }
}

/// Close with a reset. A normal close would keep delivering whatever is
/// still buffered, delaying the report and competing with the next test.
fn abort(stream: TcpStream) {
    if let Err(e) = socket2::SockRef::from(&stream).set_linger(Some(Duration::ZERO)) {
        tracing::debug!("TCP set_linger failed: {e}");
    }
}

//! UDP blaster client.
//!
//! Three modes:
//! - **Latency**: send PING / wait for PONG, measure round-trip time.
//! - **Download**: ask the server to send to us at `target_rate_bps`
//!   for `duration`, count what we got. Loss / OOO / jitter are
//!   computed locally from the DATA stream.
//! - **Upload**: send to the server at the target rate, then ask for a
//!   REPORT to see how many packets actually arrived.
//!
//! Throughput runs fan out across `parallel_streams` independent sockets (each
//! a separate server session) with the target rate split evenly across them.
//! See [`super::pacer`] for how the rate is held; `target_rate_bps = 0`
//! ("saturate") lets the kernel + scheduler decide.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use chrono::Utc;
use colored::Colorize as _;
use eyre::{Result, eyre};
use futures::future::join_all;
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout, timeout_at};
use tracing::trace;

use super::batch::{BatchIo, split_datagrams};
use super::pacer::Pacer;
use super::protocol::{
    BlasterPacket, DATA_HEADER_LEN, DataBatchWriter, Mode, ReceiveStats, now_us,
};
use super::tune_socket_buffers;
use crate::{
    TestType,
    performance::engine::{
        ArrivalSeries, LatencyStatsCollector, ProgressBarType, StreamOutput, StreamRecorder,
        ThroughputStatsCollector, collect_streams, create_progress_bar, offset_us, random_payload,
    },
    report::{
        ConnectionError, LatencyMeasurement, LatencyResult, NetworkTestResult, PeerIdentity,
        TestReport, ThroughputResult, UdpRunStats, UdpStatsSide, UdpTestConfig,
    },
    utils::format::format_bytes,
    utils::net::host_port,
};

/// Probe cadence for the latency-under-load stress test (~200 Hz). Tight enough
/// to catch the brief spikes a WiFi card / AP throws under load; `LatencyOnly`
/// keeps the gentler 100 ms cadence.
const STRESS_PROBE_INTERVAL: Duration = Duration::from_millis(5);

/// Idle/loaded split for the latency-under-load test: a short idle baseline,
/// then the remainder under load. The baseline is a third of the run, clamped
/// to `[1s, 5s]` and never longer than the whole test.
fn baseline_duration(total: Duration) -> Duration {
    (total / 3)
        .clamp(Duration::from_secs(1), Duration::from_secs(5))
        .min(total)
}

pub async fn run_udp_client(config: UdpTestConfig) -> Result<TestReport> {
    let server_addr = host_port(&config.server, config.port);
    tracing::info!(
        "{}",
        format!("Starting UDP test to server {}...", server_addr.cyan())
            .green()
            .bold()
    );

    let server = resolve_addr(&server_addr).await?;

    // Pre-flight: check the server answers at all, and capture the socket's
    // addresses and the peer's view of us for the report.
    let (preflight_local, preflight_peer, server_hello) = {
        let socket = bind_for(server).await?;
        socket.connect(server).await?;
        let mut buf = vec![0u8; 4096];
        let mut answered = false;
        for _ in 0..PROBE_ATTEMPTS {
            let ping = BlasterPacket::Ping {
                send_ts_us: now_us(),
            };
            socket.send(&ping.encode_to_vec(None)).await?;
            match timeout(PROBE_TIMEOUT, socket.recv(&mut buf)).await {
                Ok(Ok(_)) => {
                    answered = true;
                    break;
                }
                Ok(Err(e)) => return Err(eyre!("UDP pre-flight to {server_addr} failed: {e}")),
                Err(_) => {}
            }
        }
        if !answered {
            return Err(eyre!(
                "UDP pre-flight: no response from {server_addr}. Is UDP blocked by a firewall?"
            ));
        }
        // Best-effort: any failure leaves the server side of `peers` empty,
        // but the test still runs.
        let server_hello = run_udp_hello(&socket).await;
        (
            socket.local_addr().ok(),
            socket.peer_addr().ok(),
            server_hello,
        )
    };
    if !matches!(config.test_type, TestType::LatencyOnly) {
        check_path_mtu(server, config.payload_sizes.iter().copied()).await?;
    }

    let start_time = Utc::now();
    let mut result = NetworkTestResult::new_udp().with_accounting(config.accounting);
    let duration = Duration::from_secs(config.duration);
    let warmup = config.warmup;
    let socket_buffer = config.socket_buffer.unwrap_or(super::SOCKET_BUFFER_BYTES);

    let transfer = |payload_size, duration, warmup| Transfer {
        server,
        payload_size,
        duration,
        warmup,
        target_rate_bps: config.target_rate_bps,
        streams: config.parallel_streams.max(1),
        socket_buffer,
    };

    match config.test_type {
        TestType::LatencyOnly => {
            result.latency = run_latency(
                server,
                duration,
                warmup,
                Duration::from_millis(100),
                socket_buffer,
                "latency",
            )
            .await?;
        }
        TestType::LatencyUnderLoad => {
            let baseline = baseline_duration(duration);
            let load = duration
                .saturating_sub(baseline)
                .max(Duration::from_secs(1));
            let payload = config.payload_sizes.iter().copied().next().unwrap_or(1200);
            tracing::info!(
                "WiFi latency stress: {baseline:?} idle baseline, then {load:?} under saturating load"
            );

            // Idle baseline first: probe at the stress cadence with no load.
            result.latency = run_latency(
                server,
                baseline,
                Duration::ZERO,
                STRESS_PROBE_INTERVAL,
                socket_buffer,
                "idle baseline",
            )
            .await?;

            // Then probe latency while saturating the link in both directions.
            // The load generators run silently so the latency bar stays legible.
            let generator = transfer(payload, load, Duration::ZERO);
            let (loaded, dl, ul) = tokio::join!(
                run_latency(
                    server,
                    load,
                    Duration::ZERO,
                    STRESS_PROBE_INTERVAL,
                    socket_buffer,
                    "under load",
                ),
                generator.run(Mode::Download, false),
                generator.run(Mode::Upload, false),
            );
            result.latency_under_load = loaded?;
            result.download.insert(payload, dl?);
            result.upload.insert(payload, ul?);
        }
        TestType::Download => {
            for &size in &config.payload_sizes {
                let run = transfer(size, duration, warmup);
                result
                    .download
                    .insert(size, run.run(Mode::Download, true).await?);
            }
        }
        TestType::Upload => {
            for &size in &config.payload_sizes {
                let run = transfer(size, duration, warmup);
                result
                    .upload
                    .insert(size, run.run(Mode::Upload, true).await?);
            }
        }
        TestType::Bidirectional => {
            for &size in &config.payload_sizes {
                let run = transfer(size, duration, warmup);
                result
                    .download
                    .insert(size, run.run(Mode::Download, true).await?);
                result
                    .upload
                    .insert(size, run.run(Mode::Upload, true).await?);
            }
        }
        TestType::Simultaneous => {
            for &size in &config.payload_sizes {
                let run = transfer(size, duration, warmup);
                let (dl, ul) =
                    tokio::join!(run.run(Mode::Download, true), run.run(Mode::Upload, true));
                result.download.insert(size, dl?);
                result.upload.insert(size, ul?);
            }
        }
        TestType::FullDuplex => {
            return Err(eyre!(
                "FullDuplex test type is TCP-only. Use --type=simultaneous for UDP."
            ));
        }
    }

    let mut report: TestReport = (start_time, config, result).into();
    report.peers.client.local_addr = preflight_local;
    report.peers.client.remote_addr = preflight_peer;
    if let Some(h) = server_hello {
        report.peers.server.identity = Some(h.0);
        report.peers.server.observed_client_addr = Some(h.1);
    }
    Ok(report)
}

/// Send a `Hello` and await `HelloAck` on the given (already-connected)
/// UDP socket. Returns `(server_identity, observed_client_addr)` on
/// success, or `None` if the server didn't reply with a parseable
/// `HelloAck` within a short window.
async fn run_udp_hello(socket: &UdpSocket) -> Option<(PeerIdentity, std::net::SocketAddr)> {
    let mut id_buf = Vec::new();
    ciborium::into_writer(&PeerIdentity::local(), &mut id_buf).ok()?;
    let hello = BlasterPacket::Hello {
        identity_cbor: id_buf,
        t_send_us: now_us(),
    };
    socket.send(&hello.encode_to_vec(None)).await.ok()?;

    let mut buf = vec![0u8; 8192];
    let n = match timeout(Duration::from_millis(500), socket.recv(&mut buf)).await {
        Ok(Ok(n)) => n,
        _ => return None,
    };
    let (decoded, _) = BlasterPacket::decode(&buf[..n])?;
    let BlasterPacket::HelloAck {
        identity_cbor,
        observed_client_addr_cbor,
        ..
    } = decoded
    else {
        return None;
    };
    let identity: PeerIdentity = ciborium::from_reader(identity_cbor.as_slice()).ok()?;
    let addr: std::net::SocketAddr =
        ciborium::from_reader(observed_client_addr_cbor.as_slice()).ok()?;
    Some((identity, addr))
}

async fn run_latency(
    server: SocketAddr,
    duration: Duration,
    warmup: Duration,
    probe_interval: Duration,
    socket_buffer: usize,
    label: &str,
) -> Result<Option<LatencyResult>> {
    tracing::info!("Measuring UDP latency ({label}) for {duration:?}...");
    let progress_bar = create_progress_bar(ProgressBarType::Latency, duration);

    let socket = bind_for(server).await?;
    socket.connect(server).await?;
    tune_socket_buffers(&socket, socket_buffer);

    let start = Instant::now();
    let (stats_collector, tx) = LatencyStatsCollector::new(progress_bar.clone(), start, duration);
    let mut buf = [0u8; 4096];
    let mut measurements = Vec::new();

    while start.elapsed() < duration {
        let in_warmup = start.elapsed() < warmup;
        let probe_start = Instant::now();
        let t_start_us = offset_us(start, probe_start);

        let send_ts_us = now_us();
        let ping = BlasterPacket::Ping { send_ts_us };
        // Skip replies to earlier probes that arrived after their timeout, or
        // a slow link would be credited with near-zero round trips.
        let reply = async {
            loop {
                let n = socket.recv(&mut buf).await?;
                if let Some((BlasterPacket::Pong { send_ts_us: echoed }, _)) =
                    BlasterPacket::decode(&buf[..n])
                    && echoed == send_ts_us
                {
                    return Ok::<_, std::io::Error>(());
                }
            }
        };
        let m = match socket.send(&ping.encode_to_vec(None)).await {
            Ok(_) => match timeout(Duration::from_secs(1), reply).await {
                Ok(Ok(())) => LatencyMeasurement::success(
                    t_start_us,
                    probe_start.elapsed().as_micros() as u64,
                ),
                _ => LatencyMeasurement::dropped(t_start_us),
            },
            Err(e) => {
                trace!("UDP send error: {e}");
                LatencyMeasurement::dropped(t_start_us)
            }
        };

        if !in_warmup {
            measurements.push(m.clone());
            let _ = tx.send(m);
        }

        sleep(probe_interval).await;
    }

    drop(tx);
    measurements = stats_collector
        .finish(
            progress_bar,
            format!("Latency measurement complete ({label})"),
        )
        .await;

    if measurements.is_empty() {
        return Ok(None);
    }
    Ok(Some(LatencyResult {
        measurements,
        timestamp: Utc::now(),
    }))
}

/// Resolve a `host:port` string to a single socket address. The throughput
/// sockets are left unconnected (so the GSO send path can supply an explicit
/// destination — `sendmsg` with a destination on a *connected* socket fails
/// with `EISCONN`), so we resolve the peer address once up front.
async fn resolve_addr(server_addr: &str) -> Result<SocketAddr> {
    tokio::net::lookup_host(server_addr)
        .await?
        .next()
        .ok_or_else(|| eyre!("UDP: no address for {server_addr}"))
}

/// Bind an ephemeral socket of the same address family as `server`.
async fn bind_for(server: SocketAddr) -> std::io::Result<UdpSocket> {
    let any: IpAddr = match server {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    UdpSocket::bind((any, 0)).await
}

/// IP + UDP header bytes in front of each datagram.
fn ip_udp_header(server: SocketAddr) -> usize {
    if server.is_ipv6() { 48 } else { 28 }
}

/// Largest datagram an ordinary 1500-byte path carries in one piece.
fn max_unfragmented(server: SocketAddr) -> usize {
    1500 - ip_udp_header(server)
}

/// Check that datagrams meant to travel in one piece actually fit the path.
/// They are sent with the don't-fragment bit, so an oversized one simply
/// vanishes, and the test would report a dead or empty link.
async fn check_path_mtu(
    server: SocketAddr,
    payload_sizes: impl Iterator<Item = usize>,
) -> Result<()> {
    let headers = ip_udp_header(server);
    let mut wanted = 0;
    for size in payload_sizes {
        let datagram = size + DATA_HEADER_LEN;
        if datagram > max_unfragmented(server) {
            tracing::warn!(
                "{size} B UDP payloads exceed a 1500 B MTU and will be split into IP fragments; \
                 losing any fragment loses the whole datagram"
            );
        } else {
            wanted = wanted.max(datagram);
        }
    }
    // Every IP path carries this much.
    if wanted + headers <= 1280 {
        return Ok(());
    }

    let socket = bind_for(server).await?;
    // Sets don't-fragment, exactly as the test's own sockets have it.
    let _batch = BatchIo::new(&socket)?;
    let sizes: Vec<usize> = (1280 - headers..wanted)
        .step_by(4)
        .chain([wanted])
        .collect();
    let mut best = 0;
    let mut buf = [0u8; 2048];
    for _ in 0..PROBE_ATTEMPTS {
        for &size in sizes.iter().rev().filter(|&&size| size > best) {
            // The pong echoes `send_ts_us`, which here names the probe.
            let ping = BlasterPacket::Ping {
                send_ts_us: size as u64,
            };
            let mut datagram = ping.encode_to_vec(None).to_vec();
            datagram.resize(size, 0);
            // Too big for the local interface fails right here (EMSGSIZE).
            if let Err(e) = socket.send_to(&datagram, server).await {
                trace!("MTU probe of {size} B: {e}");
            }
        }
        let give_up = tokio::time::Instant::now() + PROBE_TIMEOUT;
        while best < wanted
            && let Ok(received) = timeout_at(give_up, socket.recv_from(&mut buf)).await
        {
            if let Ok((n, _)) = received
                && let Some((BlasterPacket::Pong { send_ts_us }, _)) =
                    BlasterPacket::decode(&buf[..n])
            {
                best = best.max(send_ts_us as usize);
            }
        }
        if best >= wanted {
            return Ok(());
        }
    }
    if best == 0 {
        return Err(eyre!("UDP path MTU check: no reply from {server}"));
    }
    Err(eyre!(
        "{} B UDP payloads don't fit this path: they need an MTU of {} but it carries about {}. \
         Use --sizes {} or smaller.",
        wanted - DATA_HEADER_LEN,
        wanted + headers,
        best + headers,
        best - DATA_HEADER_LEN,
    ))
}

const PROBE_ATTEMPTS: usize = 3;
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Split a target rate evenly across `streams` so the aggregate matches
/// the request. `0` means "saturate" and is passed through unchanged.
fn split_rate(total_bps: u64, streams: usize) -> u64 {
    if total_bps == 0 {
        return 0;
    }
    (total_bps / streams.max(1) as u64).max(1)
}

/// Fold a per-session receiver stat into the run aggregate: counts sum,
/// jitter takes the worst stream (conservative), and `observed_by` is
/// kept from the first stream (every stream observes the same side).
fn merge_udp_stats(acc: &mut Option<UdpRunStats>, s: UdpRunStats) {
    match acc {
        None => *acc = Some(s),
        Some(a) => {
            a.received_packets += s.received_packets;
            a.bytes_received += s.bytes_received;
            a.lost_packets += s.lost_packets;
            a.out_of_order += s.out_of_order;
            a.duplicates += s.duplicates;
            a.jitter_us = a.jitter_us.max(s.jitter_us);
        }
    }
}

/// Per-stream task output: this stream's samples plus its per-session
/// receiver stats (`None` when the stream couldn't collect them).
type UdpStreamOutput = (StreamOutput, Option<UdpRunStats>);

/// How long to wait for each reply while starting or finishing a session,
/// and how often to ask again.
const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);
const CONTROL_ATTEMPTS: usize = 10;

/// Parameters of one throughput run.
#[derive(Clone)]
struct Transfer {
    server: SocketAddr,
    payload_size: usize,
    duration: Duration,
    warmup: Duration,
    target_rate_bps: u64,
    streams: usize,
    socket_buffer: usize,
}

impl Transfer {
    /// Run every stream as its own socket (a separate server session), paced
    /// at its share of the target rate, on one shared clock.
    async fn run(&self, mode: Mode, show_progress: bool) -> Result<ThroughputResult> {
        let (label, bar) = match mode {
            Mode::Upload => ("upload", ProgressBarType::Upload),
            _ => ("download", ProgressBarType::Download),
        };
        tracing::info!(
            "UDP {label}: {} payload, {} target rate, {} stream(s)",
            format_bytes(self.payload_size).yellow(),
            match self.target_rate_bps {
                0 => "saturate".to_string(),
                bps => format!("{} Mbps", bps as f64 / 1e6),
            }
            .yellow(),
            self.streams.to_string().yellow(),
        );
        let bar = if show_progress {
            create_progress_bar(bar, self.duration)
        } else {
            indicatif::ProgressBar::hidden()
        };
        let start = Instant::now();
        let (collector, tx) = ThroughputStatsCollector::new(bar.clone(), start, self.duration);
        let tasks: Vec<_> = (0..self.streams)
            .map(|_| {
                let recorder = StreamRecorder::new(start, self.warmup, tx.clone());
                let this = self.clone();
                tokio::spawn(async move {
                    match mode {
                        Mode::Upload => this.upload_stream(start, recorder).await,
                        _ => this.download_stream(start, recorder).await,
                    }
                })
            })
            .collect();
        drop(tx);
        let joined = join_all(tasks).await;
        let _ = collector.finish(bar, format!("UDP {label} complete")).await;

        let mut stats = None;
        let mut outputs = Vec::with_capacity(joined.len());
        let mut last_error = None;
        for (idx, joined) in joined.into_iter().enumerate() {
            outputs.push(match joined {
                Ok(Ok((output, s))) => {
                    if let Some(s) = s {
                        merge_udp_stats(&mut stats, s);
                    }
                    Ok(output)
                }
                Ok(Err(e)) => {
                    tracing::warn!("UDP {label} stream {idx} failed: {e}");
                    last_error = Some(e);
                    Ok(StreamOutput::default())
                }
                Err(e) => Err(e),
            });
        }
        if let Some(e) = last_error
            && stats.is_none()
        {
            return Err(e.wrap_err(format!("every UDP {label} stream failed")));
        }
        let mut result = collect_streams(label, outputs, self.warmup, self.duration);
        result.udp_stats = stats;
        Ok(result)
    }

    /// Start a session on `socket`: prove our address with the server's
    /// token, then wait for its go-ahead. Returns when the server's clock for
    /// this session started, as seen from here. A download's first data
    /// packet counts as the go-ahead, in case that one got lost.
    async fn begin(&self, socket: &UdpSocket, mode: Mode) -> Result<Instant> {
        let mut token = 0;
        let mut buf = vec![0u8; u16::MAX as usize];
        for _ in 0..CONTROL_ATTEMPTS {
            let start = BlasterPacket::Start {
                mode,
                target_rate_bps: split_rate(self.target_rate_bps, self.streams),
                payload_size: self.payload_size as u32,
                duration_ms: self.duration.as_millis() as u64,
                token,
            };
            let sent = Instant::now();
            socket
                .send_to(&start.encode_to_vec(None), self.server)
                .await?;
            while let Ok(Ok((n, _))) = timeout(CONTROL_TIMEOUT, socket.recv_from(&mut buf)).await {
                match BlasterPacket::decode(&buf[..n]) {
                    Some((BlasterPacket::Challenge { token: t }, _)) if t != token => {
                        token = t;
                        break;
                    }
                    Some((BlasterPacket::Started | BlasterPacket::Data { .. }, _)) => {
                        return Ok(sent);
                    }
                    _ => {}
                }
            }
        }
        Err(eyre!(
            "the server at {} did not start the test",
            self.server
        ))
    }

    async fn download_stream(
        self,
        start: Instant,
        mut recorder: StreamRecorder,
    ) -> Result<UdpStreamOutput> {
        let socket = bind_for(self.server).await?;
        tune_socket_buffers(&socket, self.socket_buffer);
        // GRO: the kernel coalesces several arriving datagrams into one recv.
        // The socket only ever *sends* small control packets here, so the
        // don't-fragment bit quinn-udp sets is harmless.
        let batch = BatchIo::new(&socket)?;
        self.begin(&socket, Mode::Download).await?;

        let mut buf = vec![0u8; u16::MAX as usize];
        let mut rx_stats = ReceiveStats::default();
        // A transient recv error (e.g. an ICMP port-unreachable surfaced on
        // the socket) shouldn't abort the whole download; bail only after
        // several in a row, which signals the socket is genuinely dead.
        let mut consecutive_errors = 0u32;
        const MAX_CONSECUTIVE_RECV_ERRORS: u32 = 8;
        let deadline = tokio::time::Instant::from_std(start + self.duration);

        while start.elapsed() < self.duration {
            let op_start = Instant::now();
            match timeout_at(deadline, batch.recv_coalesced(&socket, &mut buf)).await {
                Ok(Ok((len, stride, _src))) => {
                    consecutive_errors = 0;
                    let recv_ts = now_us();
                    let mut bytes = 0;
                    // A GRO buffer may carry several datagrams back to back.
                    for dgram in split_datagrams(&buf[..len], stride) {
                        if let Some((BlasterPacket::Data { seq, send_ts_us }, payload_len)) =
                            BlasterPacket::decode(dgram)
                        {
                            rx_stats.record(seq, payload_len as u64, send_ts_us, recv_ts);
                            bytes += payload_len as u64;
                        }
                    }
                    recorder.transferred(op_start, bytes);
                }
                Ok(Err(e)) => {
                    let e = ConnectionError::Unknown(format!("UDP recv error: {e}"));
                    recorder.failed(op_start, e);
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_RECV_ERRORS {
                        tracing::warn!(
                            "UDP download stream: {consecutive_errors} consecutive recv errors, stopping"
                        );
                        break;
                    }
                }
                Err(_) => break,
            }
        }

        // Stop the sender. Repeated in case one is lost; if all are, the
        // sender still stops by itself when the duration is up.
        for _ in 0..3 {
            let fin = BlasterPacket::Fin.encode_to_vec(None);
            let _ = socket.send_to(&fin, self.server).await;
        }

        let stats = UdpRunStats {
            observed_by: UdpStatsSide::Local,
            received_packets: rx_stats.received,
            bytes_received: rx_stats.bytes_received,
            lost_packets: rx_stats.lost(),
            out_of_order: rx_stats.out_of_order,
            duplicates: rx_stats.duplicates,
            jitter_us: rx_stats.jitter_us(),
        };
        Ok((recorder.finish(), Some(stats)))
    }

    async fn upload_stream(
        self,
        start: Instant,
        mut recorder: StreamRecorder,
    ) -> Result<UdpStreamOutput> {
        let socket = bind_for(self.server).await?;
        tune_socket_buffers(&socket, self.socket_buffer);
        let began = self.begin(&socket, Mode::Upload).await?;

        let payload = random_payload(self.payload_size);
        let mut pacer = Pacer::new(split_rate(self.target_rate_bps, self.streams));
        let datagram = DATA_HEADER_LEN + self.payload_size;
        // GSO hands the kernel several datagrams per syscall, but sets
        // don't-fragment, so larger datagrams go out one by one instead.
        let batch = if datagram <= max_unfragmented(self.server) {
            Some(BatchIo::new(&socket)?)
        } else {
            None
        };
        let segments = batch.as_ref().map_or(1, |b| {
            pacer.burst(self.payload_size, b.segments_for(datagram))
        });
        let mut writer = DataBatchWriter::new(&payload, segments);
        let burst_bytes = (segments * self.payload_size) as u64;

        let mut sent: u64 = 0;
        while start.elapsed() < self.duration {
            let op_start = Instant::now();
            let bytes = writer.frame_batch(sent + 1, now_us());
            let outcome = match &batch {
                Some(batch) => {
                    batch
                        .send_segmented(&socket, self.server, bytes, datagram)
                        .await
                }
                None => socket.send_to(bytes, self.server).await.map(drop),
            };
            match outcome {
                Ok(()) => {
                    recorder.transferred(op_start, burst_bytes);
                    sent += segments as u64;
                    pacer.sent(burst_bytes).await;
                }
                Err(e) => {
                    // Usually a full send queue (ENOBUFS): record it, back
                    // off, carry on. `sent` stays put because nothing left,
                    // so the receiver sees no gap.
                    let e = ConnectionError::TransferFailed(format!("UDP send: {e}"));
                    recorder.failed(op_start, e);
                    sleep(Duration::from_millis(1)).await;
                }
            }
        }

        let Some(report) = self.finish_session(&socket).await else {
            return Ok((recorder.finish_upload(None), None));
        };
        let (stats, arrivals) = report;
        // The server can't see packets lost after the last one it received.
        let unique = stats.received_packets.saturating_sub(stats.duplicates);
        let stats = UdpRunStats {
            lost_packets: sent.saturating_sub(unique),
            ..stats
        };
        let output = recorder.finish_upload(Some(vec![(began, arrivals)]));
        Ok((output, Some(stats)))
    }

    /// End an upload session and collect the server's REPORT.
    async fn finish_session(&self, socket: &UdpSocket) -> Option<(UdpRunStats, ArrivalSeries)> {
        let mut buf = vec![0u8; 4096];
        for _ in 0..CONTROL_ATTEMPTS {
            let fin = BlasterPacket::Fin.encode_to_vec(None);
            let _ = socket.send_to(&fin, self.server).await;
            while let Ok(Ok((n, _))) = timeout(CONTROL_TIMEOUT, socket.recv_from(&mut buf)).await {
                if let Some((
                    BlasterPacket::Report {
                        received,
                        bytes_received,
                        lost,
                        out_of_order,
                        jitter_us,
                        duplicates,
                        arrivals,
                    },
                    _,
                )) = BlasterPacket::decode(&buf[..n])
                {
                    let stats = UdpRunStats {
                        observed_by: UdpStatsSide::Remote,
                        received_packets: received,
                        bytes_received,
                        lost_packets: lost,
                        out_of_order,
                        duplicates,
                        jitter_us,
                    };
                    return Some((stats, arrivals));
                }
            }
        }
        None
    }
}

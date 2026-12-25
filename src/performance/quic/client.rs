//! Raw QUIC test client.
//!
//! Opens one QUIC connection and drives the requested test over a set
//! of parallel bidirectional streams — the QUIC-idiomatic analog of the
//! raw-TCP test's parallel connections. Mirrors the raw-TCP client's
//! sample/stream/report plumbing so the two protocols are directly
//! comparable.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::Utc;
use colored::Colorize as _;
use eyre::{Result, eyre};
use futures::future::join_all;
use quinn::{ClientConfig, Connection, Endpoint, RecvStream, SendStream};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::time::timeout_at;

use crate::performance::engine::{
    ArrivalSeries, LatencyStatsCollector, ProgressBarType, SessionId, StreamOutput, StreamRecorder,
    ThroughputStatsCollector, collect_streams, create_progress_bar, offset_us, random_payload,
};
use crate::performance::handshake::{
    REPORT_TIMEOUT, client_hello_io, client_report_io, upload_command,
};
use crate::performance::quic::{QUIC_RAW_ALPN, quic_endpoint, quic_transport_config};
use crate::report::{
    ConnectionError, ConnectionTimings, LatencyMeasurement, LatencyResult, NetworkTestResult,
    PeerIdentity, QuicTestConfig, TestReport, ThroughputResult,
};
use crate::utils::format::format_bytes;
use crate::utils::net::{LocalBind, host_port};
use crate::{CongestionAlgorithm, TestType};

/// Certificate verifier that accepts any server certificate. This
/// mirrors `reqwest`'s `danger_accept_invalid_certs(true)` used
/// everywhere else in this tool: speed-cli targets self-signed test
/// servers, so chain validation is intentionally skipped.
#[derive(Debug)]
struct AcceptAnyServerCert;

impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
        ]
    }
}

fn client_config(congestion: CongestionAlgorithm, alpn: &[u8]) -> Result<ClientConfig> {
    let mut crypto =
        rustls::ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| eyre!("QUIC client TLS setup: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
            .with_no_client_auth();
    crypto.alpn_protocols = vec![alpn.to_vec()];

    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(crypto)
        .map_err(|e| eyre!("QUIC client crypto config: {e}"))?;
    let mut config = ClientConfig::new(Arc::new(quic));
    // The client's controller governs upload; the server-side listener
    // (selected by port) governs download. Both sides use the same
    // algorithm because the client dials the matching listener.
    config.transport_config(quic_transport_config(congestion));
    Ok(config)
}

/// Open a QUIC connection to `target` (`host:port`) speaking `alpn`. Shared by
/// the raw-QUIC and HTTP/3 clients.
pub(crate) async fn dial(
    target: &str,
    local: &LocalBind,
    congestion: CongestionAlgorithm,
    alpn: &[u8],
) -> Result<(Endpoint, Connection)> {
    let addr = local
        .resolve(target)
        .await
        .map_err(|e| eyre!("QUIC: resolving {target}: {e}"))?[0];
    let socket = local
        .udp_socket(addr)
        .map_err(|e| eyre!("QUIC: client socket: {e}"))?;
    let mut endpoint = quic_endpoint(socket, None)?;
    endpoint.set_default_client_config(client_config(congestion, alpn)?);
    let conn = endpoint
        .connect(addr, "localhost")
        .map_err(|e| eyre!("QUIC: connect to {addr}: {e}"))?
        .await
        .map_err(|e| eyre!("QUIC: handshake with {addr}: {e}"))?;
    Ok((endpoint, conn))
}

pub async fn run_quic_client(config: QuicTestConfig) -> Result<TestReport> {
    tracing::info!(
        "{}",
        format!(
            "Starting raw-QUIC test to server {}:{}...",
            config.server.cyan(),
            config.port
        )
        .green()
        .bold()
    );

    // Time the connection establishment: `connect().await` resolves once the
    // QUIC handshake completes, which subsumes the TLS 1.3 exchange.
    let handshake_start = Instant::now();
    let (endpoint, conn) = dial(
        &host_port(&config.server, config.port),
        &config.local,
        config.congestion,
        QUIC_RAW_ALPN,
    )
    .await?;
    let quic_handshake_us = handshake_start.elapsed().as_micros() as u64;
    let remote_addr = conn.remote_address();

    // Best-effort identity handshake on a dedicated bidi stream.
    let server_identity = quic_hello(&conn).await;

    let start_time = Utc::now();
    let mut result = NetworkTestResult::new_quic().with_accounting(config.accounting);
    result.connection = Some(ConnectionTimings {
        quic_handshake_us: Some(quic_handshake_us),
        ..Default::default()
    });

    let transfer = Transfer::new(&conn, &config);
    match config.test_type {
        TestType::LatencyOnly => {
            result.latency = measure_latency(&conn, &config).await?;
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
            return Err(eyre!("latency-under-load is UDP-only; use --protocol udp"));
        }
    }

    conn.close(0u32.into(), b"done");
    endpoint.wait_idle().await;

    let mut report: TestReport = (start_time, config, result).into();
    report.peers.client.remote_addr = Some(remote_addr);
    if let Some((identity, observed)) = server_identity {
        report.peers.server.identity = Some(identity);
        report.peers.server.observed_client_addr = Some(observed);
    }
    Ok(report)
}

/// Best-effort identity handshake. Returns `None` if the server didn't
/// answer the `'H'` exchange.
async fn quic_hello(conn: &Connection) -> Option<(PeerIdentity, SocketAddr)> {
    let (mut send, mut recv) = conn.open_bi().await.ok()?;
    let result = tokio::time::timeout(
        crate::performance::handshake::HELLO_TIMEOUT,
        client_hello_io(&mut recv, &mut send, &PeerIdentity::local()),
    )
    .await
    .ok()?
    .ok()?;
    let _ = send.finish();
    Some((result.server_identity, result.observed_client_addr))
}

/// Parameters shared by the throughput runs of one test.
#[derive(Clone)]
struct Transfer {
    conn: Connection,
    connections: usize,
    read_buffer_size: usize,
    duration: Duration,
    warmup: Duration,
}

impl Transfer {
    fn new(conn: &Connection, config: &QuicTestConfig) -> Self {
        Self {
            conn: conn.clone(),
            connections: config.parallel_connections,
            read_buffer_size: config.read_buffer_size,
            duration: config.duration,
            warmup: config.warmup,
        }
    }

    async fn download(&self) -> ThroughputResult {
        tracing::info!(
            "Starting raw-QUIC download over {} stream(s)...",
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
        collect_streams("raw-QUIC download", joined, self.warmup, self.duration)
    }

    async fn upload(&self, payload_size: usize) -> ThroughputResult {
        tracing::info!(
            "Starting raw-QUIC upload with {} payload size over {} stream(s)...",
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
        collect_streams("raw-QUIC upload", joined, self.warmup, self.duration)
    }

    /// Read and write at once on every stream. Returns `(download, upload)`,
    /// directly comparable because both came from the same streams.
    async fn full_duplex(&self, payload_size: usize) -> (ThroughputResult, ThroughputResult) {
        tracing::info!(
            "Starting raw-QUIC full-duplex with {} payload size over {} stream(s)...",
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
                tracing::error!("raw-QUIC full-duplex task panicked or was cancelled: {e}");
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
            collect_streams("raw-QUIC full-duplex", downs, self.warmup, self.duration),
            collect_streams("raw-QUIC full-duplex", ups, self.warmup, self.duration),
        )
    }

    async fn open(
        &self,
        command: &[u8],
    ) -> std::result::Result<(SendStream, RecvStream), ConnectionError> {
        let failed = |e: String| ConnectionError::ConnectionFailed(e);
        let (mut send, recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|e| failed(e.to_string()))?;
        send.write_all(command)
            .await
            .map_err(|e| failed(e.to_string()))?;
        Ok((send, recv))
    }

    fn deadline(&self, start: Instant) -> tokio::time::Instant {
        tokio::time::Instant::from_std(start + self.duration)
    }

    async fn download_stream(self, start: Instant, mut recorder: StreamRecorder) -> StreamOutput {
        match self.open(b"D").await {
            Ok((mut send, mut recv)) => {
                let _ = send.finish();
                self.read_until(self.deadline(start), &mut recv, &mut recorder)
                    .await;
            }
            Err(e) => recorder.failed(start, e),
        }
        recorder.finish()
    }

    async fn upload_stream(
        self,
        payload: Bytes,
        start: Instant,
        mut recorder: StreamRecorder,
    ) -> StreamOutput {
        let (session, command) = upload_command(b'U');
        let mut send = match self.open(&command).await {
            Ok((send, _recv)) => send,
            Err(e) => {
                recorder.failed(start, e);
                return recorder.finish();
            }
        };
        let began = Instant::now();
        write_until(self.deadline(start), &payload, &mut send, &mut recorder).await;
        recorder.finish_upload(self.timeline(began, session).await)
    }

    async fn full_duplex_stream(
        self,
        payload: Bytes,
        start: Instant,
        mut dl: StreamRecorder,
        mut ul: StreamRecorder,
    ) -> (StreamOutput, StreamOutput) {
        let (session, command) = upload_command(b'F');
        let (mut send, mut recv) = match self.open(&command).await {
            Ok(halves) => halves,
            Err(e) => {
                dl.failed(start, e.clone());
                ul.failed(start, e);
                return (dl.finish(), ul.finish());
            }
        };
        let began = Instant::now();
        let deadline = self.deadline(start);
        tokio::join!(
            self.read_until(deadline, &mut recv, &mut dl),
            write_until(deadline, &payload, &mut send, &mut ul),
        );
        let timeline = self.timeline(began, session).await;
        (dl.finish(), ul.finish_upload(timeline))
    }

    async fn read_until(
        &self,
        deadline: tokio::time::Instant,
        recv: &mut RecvStream,
        recorder: &mut StreamRecorder,
    ) {
        let mut buf = vec![0u8; self.read_buffer_size];
        while tokio::time::Instant::now() < deadline {
            let op_start = Instant::now();
            let error = match timeout_at(deadline, recv.read(&mut buf)).await {
                Ok(Ok(Some(n))) => {
                    recorder.transferred(op_start, n as u64);
                    continue;
                }
                Ok(Ok(None)) => "the server closed the stream mid-test".to_string(),
                Ok(Err(e)) => e.to_string(),
                Err(_) => break,
            };
            return recorder.failed(op_start, ConnectionError::TransferFailed(error));
        }
        let _ = recv.stop(0u32.into());
    }

    /// Fetch the server's arrival timeline for an upload.
    async fn timeline(
        &self,
        began: Instant,
        session: SessionId,
    ) -> Option<Vec<(Instant, ArrivalSeries)>> {
        let fetch = async {
            let (mut send, mut recv) = self.conn.open_bi().await?;
            client_report_io(&mut recv, &mut send, &session).await
        };
        match tokio::time::timeout(REPORT_TIMEOUT, fetch).await {
            Ok(Ok(series)) => Some(vec![(began, series)]),
            Ok(Err(e)) => {
                tracing::debug!("raw-QUIC delivery report failed: {e}");
                None
            }
            Err(_) => {
                tracing::debug!("raw-QUIC delivery report timed out");
                None
            }
        }
    }
}

/// Write until the deadline, then reset the stream so data still buffered
/// here is dropped instead of competing with the next test.
async fn write_until(
    deadline: tokio::time::Instant,
    payload: &Bytes,
    send: &mut SendStream,
    recorder: &mut StreamRecorder,
) {
    // `timeout_at` polls the transfer first, so on a link that never makes it
    // wait the deadline has to be checked here too.
    while tokio::time::Instant::now() < deadline {
        let op_start = Instant::now();
        match timeout_at(deadline, send.write_all(payload)).await {
            Ok(Ok(())) => recorder.transferred(op_start, payload.len() as u64),
            Ok(Err(e)) => {
                let e = ConnectionError::TransferFailed(e.to_string());
                return recorder.failed(op_start, e);
            }
            Err(_) => break,
        }
    }
    let _ = send.reset(0u32.into());
}

async fn measure_latency(
    conn: &Connection,
    config: &QuicTestConfig,
) -> Result<Option<LatencyResult>> {
    let duration = config.duration;
    let warmup = config.warmup;
    tracing::info!("Measuring raw-QUIC in-stream RTT for {duration:?}...");

    let pb = create_progress_bar(ProgressBarType::Latency, duration);
    let start = Instant::now();
    let (collector, tx) = LatencyStatsCollector::new(pb.clone(), start, duration);

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| eyre!("raw-QUIC latency: open_bi: {e}"))?;
    send.write_all(b"P")
        .await
        .map_err(|e| eyre!("raw-QUIC latency: send 'P': {e}"))?;

    let mut send_buf = [0u8; 8];
    let mut recv_buf = [0u8; 8];
    while start.elapsed() < duration {
        let in_warmup = start.elapsed() < warmup;
        let probe = Instant::now();
        let t_start_us = offset_us(start, probe);
        let nonce: u64 = probe.elapsed().as_micros() as u64;
        send_buf.copy_from_slice(&nonce.to_le_bytes());

        let measurement = match send.write_all(&send_buf).await {
            Ok(()) => {
                match tokio::time::timeout(Duration::from_secs(2), recv.read_exact(&mut recv_buf))
                    .await
                {
                    Ok(Ok(())) => {
                        LatencyMeasurement::success(t_start_us, probe.elapsed().as_micros() as u64)
                    }
                    _ => LatencyMeasurement::dropped(t_start_us),
                }
            }
            Err(_) => LatencyMeasurement::dropped(t_start_us),
        };
        if !in_warmup {
            let _ = tx.send(measurement);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = send.finish();
    drop(tx);

    let measurements = collector
        .finish(pb, "raw-QUIC latency measurement complete".to_string())
        .await;
    if measurements.is_empty() {
        return Ok(None);
    }
    Ok(Some(LatencyResult {
        measurements,
        timestamp: chrono::Utc::now(),
    }))
}

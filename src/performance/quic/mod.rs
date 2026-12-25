//! Raw QUIC stream throughput test — the QUIC analog of the raw-TCP
//! test.
//!
//! The wire shape mirrors the raw-TCP protocol: each QUIC bidirectional
//! stream carries one single-byte command (`'U'`/`'D'`/`'F'`/`'P'`/`'H'`)
//! followed by the corresponding data flow. Multiple parallel streams
//! ride a single QUIC connection — that multiplexing is the whole point
//! of measuring QUIC separately from TCP.
//!
//! A dedicated private ALPN (`speedcli-quic-raw`) keeps this listener
//! strictly distinct from the HTTP/3 listener: an HTTP/3 client and a
//! raw-QUIC client can never cross-connect because ALPN negotiation
//! fails.

pub mod client;
pub mod server;

use std::sync::Arc;

use crate::CongestionAlgorithm;
use crate::constants::{QUIC_CONNECTION_WINDOW, QUIC_STREAM_WINDOW};
use crate::performance::udp::{SOCKET_BUFFER_BYTES, tune_socket_buffers};

/// ALPN identifier for the raw-QUIC test protocol.
pub const QUIC_RAW_ALPN: &[u8] = b"speedcli-quic-raw";

/// Build the quinn transport config for the requested congestion
/// controller. CUBIC is quinn's default; it is set explicitly anyway so
/// the two arms stay symmetric and the choice is visible in one place.
/// Shared by the raw-QUIC and HTTP/3 clients and servers.
pub fn quic_transport_config(congestion: CongestionAlgorithm) -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    match congestion {
        CongestionAlgorithm::Cubic => transport
            .congestion_controller_factory(Arc::new(quinn::congestion::CubicConfig::default())),
        CongestionAlgorithm::Bbr => transport
            .congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default())),
    };
    transport
        .stream_receive_window(QUIC_STREAM_WINDOW.into())
        .receive_window(QUIC_CONNECTION_WINDOW.into())
        .send_window(QUIC_CONNECTION_WINDOW.into());
    Arc::new(transport)
}

/// Build an endpoint on `socket` with buffers big enough for a fast, long
/// path. quinn leaves the OS default (about 200 KB on Linux), which overflows
/// on a burst and makes the test report a lossy link.
pub fn quic_endpoint(
    socket: std::net::UdpSocket,
    server: Option<quinn::ServerConfig>,
) -> eyre::Result<quinn::Endpoint> {
    tune_socket_buffers(&socket, SOCKET_BUFFER_BYTES);
    let runtime = Arc::new(quinn::TokioRuntime);
    quinn::Endpoint::new(quinn::EndpointConfig::default(), server, socket, runtime)
        .map_err(|e| eyre::eyre!("QUIC endpoint: {e}"))
}

/// Close every connection and give the peers a moment to hear about it.
///
/// QUIC lingers for three probe timeouts after a close. Those grow with the
/// round trip, which a throughput test inflates by filling queues, so an
/// unbounded wait can take many seconds. The close itself goes out at once.
pub async fn close_endpoint(endpoint: &quinn::Endpoint, reason: &[u8]) {
    endpoint.close(0u32.into(), reason);
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, endpoint.wait_idle()).await;
}

const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

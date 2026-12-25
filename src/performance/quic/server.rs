//! Raw QUIC test server.
//!
//! Accepts QUIC connections, then per connection accepts bidirectional
//! streams. Each stream begins with a one-byte command and is handled
//! exactly like a raw-TCP connection.

use std::net::SocketAddr;
use std::sync::Arc;

use eyre::{Result, eyre};
use quinn::{RecvStream, SendStream};
use tokio_util::sync::CancellationToken;

use crate::CongestionAlgorithm;
use crate::performance::engine::{Arrivals, SessionStore};
use crate::performance::handshake::{read_session, server_hello_io, server_report_io};
use crate::performance::http::payload::chunk_of;
use crate::performance::quic::{QUIC_RAW_ALPN, quic_endpoint, quic_transport_config};
use crate::utils::allow::AllowList;
use crate::utils::tls::TlsMaterial;

/// Configuration for the raw-QUIC server.
pub struct QuicServerConfig {
    /// Shared TLS material (QUIC mandates TLS).
    pub tls: TlsMaterial,
    /// Per-write chunk size for download/full-duplex sends.
    pub buffer_size: usize,
    /// Congestion controller for this listener. The server binds one
    /// listener per algorithm; clients choose by dialing the matching
    /// advertised port.
    pub congestion: CongestionAlgorithm,
    /// Clients to accept.
    pub allow: AllowList,
}

/// Bind a QUIC endpoint for the raw-QUIC test on `addr` (port `0` =>
/// OS-assigned). Returns the endpoint and the real local port.
pub fn bind_quic(addr: SocketAddr, cfg: &QuicServerConfig) -> Result<(quinn::Endpoint, u16)> {
    let server_config = cfg.tls.server_config(&[QUIC_RAW_ALPN])?;
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(server_config)
        .map_err(|e| eyre!("raw-QUIC crypto config: {e}"))?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic));
    server_config.transport_config(quic_transport_config(cfg.congestion));
    let endpoint = std::net::UdpSocket::bind(addr)
        .map_err(eyre::Report::from)
        .and_then(|socket| quic_endpoint(socket, Some(server_config)))
        .map_err(|e| eyre!("raw-QUIC endpoint bind on {addr}: {e}"))?;
    let port = endpoint
        .local_addr()
        .map_err(|e| eyre!("raw-QUIC endpoint local_addr: {e}"))?
        .port();
    Ok((endpoint, port))
}

/// Run the raw-QUIC accept loop on a pre-bound endpoint until `cancel`
/// fires.
pub async fn run_quic_server(
    endpoint: quinn::Endpoint,
    cfg: QuicServerConfig,
    cancel: CancellationToken,
) -> Result<()> {
    let cfg = Arc::new(cfg);
    let sessions = SessionStore::default();
    tracing::info!("raw-QUIC server listening on {}", endpoint.local_addr()?);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("raw-QUIC server received shutdown signal, draining...");
                break;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                if !cfg.allow.permits(incoming.remote_address().ip()) {
                    incoming.refuse();
                    continue;
                }
                let cfg = cfg.clone();
                let cancel = cancel.clone();
                let sessions = sessions.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(incoming, cfg, sessions, cancel).await {
                        tracing::debug!("raw-QUIC connection ended: {e}");
                    }
                });
            }
        }
    }

    endpoint.close(0u32.into(), b"shutdown");
    endpoint.wait_idle().await;
    Ok(())
}

async fn handle_connection(
    incoming: quinn::Incoming,
    cfg: Arc<QuicServerConfig>,
    sessions: SessionStore,
    cancel: CancellationToken,
) -> Result<()> {
    let conn = incoming.await.map_err(|e| eyre!("QUIC handshake: {e}"))?;
    let peer = conn.remote_address();
    tracing::debug!("raw-QUIC connection from {peer}");

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accepted = conn.accept_bi() => {
                match accepted {
                    Ok((send, recv)) => {
                        let cfg = cfg.clone();
                        let sessions = sessions.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_stream(send, recv, peer, cfg, sessions).await {
                                tracing::debug!("raw-QUIC stream ended: {e}");
                            }
                        });
                    }
                    // Connection closed / drained — stop accepting.
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

async fn handle_stream(
    mut send: SendStream,
    mut recv: RecvStream,
    peer: SocketAddr,
    cfg: Arc<QuicServerConfig>,
    sessions: SessionStore,
) -> Result<()> {
    let mut cmd = [0u8; 1];
    recv.read_exact(&mut cmd)
        .await
        .map_err(|e| eyre!("read command byte: {e}"))?;

    match cmd[0] {
        b'U' => {
            let arrivals = sessions.begin(read_session(&mut recv).await?);
            handle_upload(&mut recv, &arrivals).await
        }
        b'D' => handle_download(&mut send, cfg.buffer_size).await,
        b'F' => {
            let arrivals = sessions.begin(read_session(&mut recv).await?);
            handle_full_duplex(&mut send, &mut recv, cfg.buffer_size, &arrivals).await
        }
        b'R' => {
            server_report_io(&mut recv, &mut send, &sessions).await?;
            let _ = send.finish();
            Ok(())
        }
        b'P' => handle_ping(&mut send, &mut recv).await,
        b'H' => {
            server_hello_io(&mut recv, &mut send, peer).await?;
            let _ = send.finish();
            Ok(())
        }
        other => Err(eyre!("unknown raw-QUIC command byte: {other}")),
    }
}

/// Upload: drain the receive stream until the client finishes it.
async fn handle_upload(recv: &mut RecvStream, arrivals: &Arrivals) -> Result<()> {
    let mut buf = vec![0u8; 131_072];
    while let Some(n) = recv
        .read(&mut buf)
        .await
        .map_err(|e| eyre!("upload read: {e}"))?
    {
        arrivals.record(n as u64);
    }
    Ok(())
}

/// Download: stream random data until the client stops the stream.
async fn handle_download(send: &mut SendStream, buffer_size: usize) -> Result<()> {
    let chunk = chunk_of(buffer_size.max(1));
    loop {
        if send.write_chunk(chunk.clone()).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// Full-duplex: read and write concurrently until either side ends.
async fn handle_full_duplex(
    send: &mut SendStream,
    recv: &mut RecvStream,
    buffer_size: usize,
    arrivals: &Arrivals,
) -> Result<()> {
    let chunk = chunk_of(buffer_size.max(1));
    let write_fut = async {
        loop {
            if send.write_chunk(chunk.clone()).await.is_err() {
                break;
            }
        }
    };
    let read_fut = async {
        let mut buf = vec![0u8; 131_072];
        while let Ok(Some(n)) = recv.read(&mut buf).await {
            arrivals.record(n as u64);
        }
    };
    tokio::join!(write_fut, read_fut);
    Ok(())
}

/// Ping: echo 8-byte timestamps back to the client.
async fn handle_ping(send: &mut SendStream, recv: &mut RecvStream) -> Result<()> {
    let mut buf = [0u8; 8];
    while recv.read_exact(&mut buf).await.is_ok() {
        if send.write_all(&buf).await.is_err() {
            break;
        }
    }
    Ok(())
}

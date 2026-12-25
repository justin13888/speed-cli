//! UDP blaster server.
//!
//! Listens on a single UDP socket, demultiplexes by source address, and
//! handles three session kinds: download (server sends), upload (server
//! receives), and latency (PING/PONG echo). Sessions are bounded by
//! `MAX_SESSIONS` with LRU eviction and reaped when idle for longer
//! than `SESSION_IDLE_TIMEOUT`. There's no congestion control. A
//! session starts only after the client echoes a token sent to its source
//! address, so forged packets can't aim a download at someone else.

use colored::*;
use eyre::Result;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::{BuildHasher as _, RandomState};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::net::{ToSocketAddrs, UdpSocket};
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace};

use super::pacer::Pacer;
use super::protocol::{
    BlasterPacket, DataPacketWriter, MAX_REPORT_BUCKETS, Mode, ReceiveStats, now_us,
};
use crate::constants::MAX_UDP_PAYLOAD_SIZE;
use crate::performance::engine::ArrivalSeries;
use crate::report::PeerIdentity;
use crate::utils::allow::AllowList;

/// Hard ceiling on per-source sessions. Beyond this we evict the
/// least-recently-active session.
pub const MAX_SESSIONS: usize = 10_000;
/// Sessions idle longer than this are reaped.
pub const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest session a client may ask for.
const MAX_SESSION_DURATION: Duration = Duration::from_secs(24 * 60 * 60);
/// Cadence of the idle-eviction task.
const EVICTION_INTERVAL: Duration = Duration::from_secs(30);

/// Per-source session state. Discriminated by `mode` so we know how to
/// react to subsequent packets after the START handshake.
#[derive(Debug)]
struct Session {
    /// Recorded at START; not yet branched on, but kept as session state for
    /// diagnostics and future per-mode packet routing.
    #[allow(dead_code)]
    mode: Mode,
    last_seen: Instant,
    /// Receiver-side stats - meaningful for Upload sessions; we
    /// populate it incidentally on Download sessions too in case the
    /// client sends ACKs or similar in a future protocol extension.
    rx: ReceiveStats,
    /// For download sessions only: the background send task.
    download_handle: Option<tokio::task::JoinHandle<()>>,
    /// When payload arrived, relative to `started`.
    started: Instant,
    arrivals: ArrivalSeries,
    /// Cooperative stop signal for the background download sender. The sender
    /// polls this once per packet (a relaxed atomic load) instead of locking
    /// the whole session map every packet, which used to serialize all
    /// concurrent download streams on one mutex in the hot path.
    cancel: CancellationToken,
}

impl Drop for Session {
    fn drop(&mut self) {
        // However the session leaves the map — FIN, LRU eviction, idle reap,
        // re-START, or shutdown drain — cancelling here stops its background
        // download sender without each removal site having to remember to.
        self.cancel.cancel();
    }
}

pub struct BlasterServer {
    socket: Arc<UdpSocket>,
    sessions: Arc<Mutex<HashMap<SocketAddr, Session>>>,
    /// Keys the START tokens. Random per process.
    token_key: RandomState,
    allow: AllowList,
}

impl BlasterServer {
    /// `socket_buffer` overrides the default per-direction buffer size
    /// ([`super::SOCKET_BUFFER_BYTES`]); `None` keeps the default.
    /// Unlike TCP, UDP sockets have no kernel autotuning, so the
    /// enlarged default is always applied.
    pub async fn new(addr: impl ToSocketAddrs, socket_buffer: Option<usize>) -> Result<Self> {
        let socket = UdpSocket::bind(&addr).await?;
        super::tune_socket_buffers(&socket, socket_buffer.unwrap_or(super::SOCKET_BUFFER_BYTES));
        Ok(Self {
            socket: Arc::new(socket),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            token_key: RandomState::new(),
            allow: AllowList::default(),
        })
    }

    pub fn with_allow(mut self, allow: AllowList) -> Self {
        self.allow = allow;
        self
    }

    /// The address this server's UDP socket is bound to. Useful when
    /// the server bound an OS-assigned ephemeral port.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    pub async fn run(&self, cancel: CancellationToken) -> Result<()> {
        info!(
            "UDP blaster server listening on {}",
            self.socket.local_addr()?.to_string().green()
        );

        // Idle-eviction task
        let sessions = self.sessions.clone();
        let cancel_evict = cancel.clone();
        let evict_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(EVICTION_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let now = Instant::now();
                        let mut s = sessions.lock();
                        let before = s.len();
                        s.retain(|_, sess| now.duration_since(sess.last_seen) < SESSION_IDLE_TIMEOUT);
                        let after = s.len();
                        if before != after {
                            debug!("Evicted {} idle UDP sessions ({} remaining)", before - after, after);
                        }
                    }
                    _ = cancel_evict.cancelled() => break,
                }
            }
        });

        // Any datagram must fit whole, or its bytes are under-counted.
        let mut buf = vec![0u8; u16::MAX as usize];
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("UDP blaster server received shutdown signal");
                    break;
                }
                recv = self.socket.recv_from(&mut buf) => {
                    match recv {
                        Ok((_, peer)) if !self.allow.permits(peer.ip()) => {}
                        Ok((n, peer)) => {
                            let data = &buf[..n];
                            self.handle_packet(peer, data).await;
                        }
                        Err(e) => {
                            error!("UDP recv error: {}", e);
                        }
                    }
                }
            }
        }

        evict_task.abort();

        // Drain any in-flight download tasks so we don't leave them
        // hammering closed sockets.
        let mut sessions = self.sessions.lock();
        for (_, sess) in sessions.drain() {
            if let Some(h) = &sess.download_handle {
                h.abort();
            }
        }

        Ok(())
    }

    async fn handle_packet(&self, peer: SocketAddr, data: &[u8]) {
        let Some((packet, payload_len)) = BlasterPacket::decode(data) else {
            trace!("dropped non-blaster packet from {}", peer);
            return;
        };
        let recv_ts = now_us();

        match packet {
            BlasterPacket::Start {
                mode,
                target_rate_bps,
                payload_size,
                duration_ms,
                token,
            } => {
                let expected = self.token_for(peer);
                let accepted = token == expected;
                // Reply before the sender starts, so the reply can't be
                // overtaken by data.
                let reply = if accepted {
                    BlasterPacket::Started
                } else {
                    BlasterPacket::Challenge { token: expected }
                };
                if let Err(e) = self.socket.send_to(&reply.encode_to_vec(None), peer).await {
                    debug!("START reply to {peer} failed: {e}");
                }
                if accepted {
                    self.handle_start(peer, mode, target_rate_bps, payload_size, duration_ms);
                }
            }
            BlasterPacket::Data { seq, send_ts_us } => {
                self.handle_data(peer, seq, send_ts_us, payload_len as u64, recv_ts);
            }
            BlasterPacket::Fin => {
                self.handle_fin(peer).await;
            }
            BlasterPacket::Ping { send_ts_us } => {
                let pong = BlasterPacket::Pong { send_ts_us }.encode_to_vec(None);
                if let Err(e) = self.socket.send_to(&pong, peer).await {
                    debug!("pong send failed to {}: {}", peer, e);
                }
            }
            BlasterPacket::Hello { .. } => {
                self.handle_hello(peer).await;
            }
            BlasterPacket::Pong { .. }
            | BlasterPacket::Report { .. }
            | BlasterPacket::Challenge { .. }
            | BlasterPacket::Started
            | BlasterPacket::HelloAck { .. } => {
                // Only servers send these. Ignore.
            }
        }
    }

    async fn handle_hello(&self, peer: SocketAddr) {
        let mut id_buf = Vec::new();
        if ciborium::into_writer(&PeerIdentity::local(), &mut id_buf).is_err() {
            return;
        }
        let mut addr_buf = Vec::new();
        if ciborium::into_writer(&peer, &mut addr_buf).is_err() {
            return;
        }
        let ack = BlasterPacket::HelloAck {
            identity_cbor: id_buf,
            observed_client_addr_cbor: addr_buf,
            server_epoch_us: now_us(),
        };
        let bytes = ack.encode_to_vec(None);
        if let Err(e) = self.socket.send_to(&bytes, peer).await {
            debug!("HelloAck send failed to {}: {}", peer, e);
        }
    }

    /// The token a client at `peer` must present to start a session. Never 0,
    /// which clients use to ask for one.
    fn token_for(&self, peer: SocketAddr) -> u64 {
        self.token_key.hash_one(peer).max(1)
    }

    fn handle_start(
        &self,
        peer: SocketAddr,
        mode: Mode,
        target_rate_bps: u64,
        payload_size: u32,
        duration_ms: u64,
    ) {
        let duration = Duration::from_millis(duration_ms).min(MAX_SESSION_DURATION);
        let payload_size = (payload_size as usize).min(MAX_UDP_PAYLOAD_SIZE);
        let bucket = (duration / 100).max(Duration::from_millis(100));

        // Admit-or-evict. We also reset any prior session for this peer
        // so a re-tested client gets fresh stats. Dropping the removed
        // sessions cancels their download senders (see `impl Drop for Session`).
        let cancel = CancellationToken::new();
        {
            let mut sessions = self.sessions.lock();
            if let Some(prev) = sessions.remove(&peer)
                && let Some(h) = &prev.download_handle
            {
                h.abort();
            }
            if !sessions.contains_key(&peer)
                && sessions.len() >= MAX_SESSIONS
                && let Some(victim) = sessions
                    .iter()
                    .min_by_key(|(_, s)| s.last_seen)
                    .map(|(a, _)| *a)
            {
                debug!("session cap reached, evicting LRU {} for {}", victim, peer);
                if let Some(s) = sessions.remove(&victim)
                    && let Some(h) = &s.download_handle
                {
                    h.abort();
                }
            }
            sessions.insert(
                peer,
                Session {
                    mode,
                    last_seen: Instant::now(),
                    rx: ReceiveStats::default(),
                    download_handle: None,
                    started: Instant::now(),
                    arrivals: ArrivalSeries::with_width(bucket),
                    cancel: cancel.clone(),
                },
            );
        }

        info!(
            "blaster START from {} mode={:?} rate={} bps payload={} duration={}ms",
            peer.to_string().cyan(),
            mode,
            target_rate_bps,
            payload_size,
            duration_ms
        );

        if mode == Mode::Download {
            // Spawn a sender task that runs for the requested duration.
            let socket = self.socket.clone();
            let handle = tokio::spawn(download_sender(
                socket,
                peer,
                target_rate_bps,
                payload_size,
                duration,
                cancel,
            ));
            if let Some(s) = self.sessions.lock().get_mut(&peer) {
                s.download_handle = Some(handle);
            }
        }
    }

    fn handle_data(
        &self,
        peer: SocketAddr,
        seq: u64,
        send_ts_us: u64,
        payload_bytes: u64,
        recv_ts_us: u64,
    ) {
        let mut sessions = self.sessions.lock();
        let Some(sess) = sessions.get_mut(&peer) else {
            // No START seen for this peer; ignore. We deliberately do
            // *not* auto-create a session on bare DATA, that was the
            // STP-era DoS vector we fixed earlier.
            return;
        };
        let now = Instant::now();
        sess.last_seen = now;
        sess.arrivals.record_bounded(
            now.duration_since(sess.started),
            payload_bytes,
            MAX_REPORT_BUCKETS,
        );
        sess.rx.record(seq, payload_bytes, send_ts_us, recv_ts_us);
    }

    /// Answer FIN with the session's totals. The session stays until it is
    /// reaped or restarted, so a client whose REPORT got lost can ask again.
    async fn handle_fin(&self, peer: SocketAddr) {
        let report = {
            let mut sessions = self.sessions.lock();
            let Some(sess) = sessions.get_mut(&peer) else {
                return;
            };
            sess.cancel.cancel();
            BlasterPacket::Report {
                received: sess.rx.received,
                bytes_received: sess.rx.bytes_received,
                lost: sess.rx.lost(),
                out_of_order: sess.rx.out_of_order,
                jitter_us: sess.rx.jitter_us(),
                duplicates: sess.rx.duplicates,
                arrivals: sess.arrivals.clone(),
            }
        };
        if let Err(e) = self.socket.send_to(&report.encode_to_vec(None), peer).await {
            debug!("REPORT to {peer} failed: {e}");
        }
    }
}

/// Run the server-side sender for a Download session.
async fn download_sender(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    target_rate_bps: u64,
    payload_size: usize,
    duration: Duration,
    cancel: CancellationToken,
) {
    use rand::RngCore as _;
    let mut payload = vec![0u8; payload_size];
    rand::rng().fill_bytes(&mut payload);
    // One reusable packet buffer: the payload is constant for the session, so
    // each send rewrites only seq + timestamp instead of reallocating and
    // re-copying the payload.
    let mut packet = DataPacketWriter::new(&payload);

    let mut pacer = Pacer::new(target_rate_bps);
    let start = Instant::now();
    let mut seq: u64 = 1;
    while start.elapsed() < duration && !cancel.is_cancelled() {
        let bytes = packet.frame(seq, now_us());
        if let Err(e) = socket.send_to(bytes, peer).await {
            debug!("blaster download send_to {} failed: {}", peer, e);
            break;
        }
        seq += 1;
        pacer.sent(payload_size as u64).await;
    }

    // End the session. The client should also send FIN to collect a
    // REPORT, but if it doesn't we'll be reaped by idle eviction.
    debug!("blaster download to {} sent {} packets", peer, seq - 1);
}

/// Convenience entry point used from `main.rs`.
pub async fn run_udp_server(addr: impl ToSocketAddrs, cancel: CancellationToken) -> Result<()> {
    let server = BlasterServer::new(addr, None).await?;
    server.run(cancel).await
}

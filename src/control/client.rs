//! Client side of the control handshake.
//!
//! Before running any test, a client fetches the server's
//! [`ServerManifest`] from its control endpoint and verifies that the
//! two binaries speak the same wire protocol. A version mismatch is a
//! hard error raised *before* any test runs, so the user gets a clear
//! message instead of a confusing failure deep inside a measurement.

use std::time::Duration;

use colored::Colorize as _;
use eyre::{Result, eyre};

use crate::CongestionAlgorithm;
use crate::constants::PROTOCOL_VERSION;
use crate::control::manifest::{ServerManifest, TestTransport};
use crate::performance::http::transport::root_cause;
use crate::utils::net::{LocalBind, host_port};

/// Outcome of a successful handshake: the server's manifest plus the
/// host the client used to reach the control endpoint.
#[derive(Debug, Clone)]
pub struct Handshake {
    pub manifest: ServerManifest,
    /// Host the user gave (and the client reached the control endpoint
    /// on). Substituted for each listener's advertised `host` when
    /// dialing, because the server may have bound `0.0.0.0`.
    pub server_host: String,
}

impl Handshake {
    /// Resolve the `(host, port)` a client should dial for `transport`.
    /// Errors if the server did not advertise that transport. Resolves
    /// the cubic listener for QUIC transports (manifest ordering makes
    /// first-match == cubic).
    pub fn endpoint(&self, transport: TestTransport) -> Result<(String, u16)> {
        match self.manifest.listener(transport) {
            Some(entry) => Ok((self.server_host.clone(), entry.port)),
            None => Err(eyre!(
                "server does not expose the {} test listener (not in manifest)",
                transport.label()
            )),
        }
    }

    /// Resolve the `(host, port)` for `transport` with a specific
    /// congestion controller. Only the QUIC transports advertise more
    /// than one; asking an old (or non-QUIC) listener for bbr yields a
    /// clear error rather than silently testing cubic.
    pub fn endpoint_with(
        &self,
        transport: TestTransport,
        congestion: CongestionAlgorithm,
    ) -> Result<(String, u16)> {
        match self.manifest.listener_with(transport, congestion) {
            Some(entry) => Ok((self.server_host.clone(), entry.port)),
            None => Err(eyre!(
                "server does not expose the {} test listener with {} congestion control \
                 (server too old, protocol not enabled, or algorithm not offered)",
                transport.label(),
                congestion
            )),
        }
    }
}

/// Fetch and validate the control manifest. Hard-errors on a protocol
/// version mismatch.
pub async fn perform_handshake(
    server: &str,
    control_port: u16,
    local: &LocalBind,
) -> Result<Handshake> {
    local.check()?;
    let url = format!("http://{}/manifest", host_port(server, control_port));

    let builder = reqwest::Client::builder()
        // A proxy would answer for the server, or refuse a private address.
        .no_proxy()
        .local_address(local.addr)
        .timeout(Duration::from_secs(5));
    #[cfg(target_os = "linux")]
    let builder = match &local.interface {
        Some(interface) => builder.interface(interface),
        None => builder,
    };
    let client = builder
        .build()
        .map_err(|e| eyre!("failed to build control HTTP client: {e}"))?;

    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| eyre!("control handshake to {url} failed: {}", root_cause(&e)))?;

    let status = resp.status();
    if !status.is_success() {
        let reason = resp.text().await.unwrap_or_default();
        return Err(eyre!(
            "control handshake to {url} returned HTTP {status}: {}",
            reason.trim()
        ));
    }

    let body = resp
        .bytes()
        .await
        .map_err(|e| eyre!("control handshake: reading manifest body failed: {e}"))?;

    let manifest: ServerManifest = serde_json::from_slice(&body)
        .map_err(|e| eyre!("control handshake: manifest is not valid JSON: {e}"))?;

    if manifest.protocol_version != PROTOCOL_VERSION {
        return Err(eyre!(
            "protocol version mismatch: server speaks v{}, this client speaks v{}. \
             Upgrade or downgrade one side so both match.",
            manifest.protocol_version,
            PROTOCOL_VERSION,
        ));
    }

    // Informational: surface who we're talking to and what is on offer.
    tracing::info!(
        "{}",
        format!(
            "Handshake OK — protocol v{} — server {}",
            manifest.protocol_version, manifest.server_identity
        )
        .green(),
    );
    let advertised: Vec<&str> = manifest
        .listeners
        .iter()
        .map(|l| l.transport.label())
        .collect();
    tracing::info!(
        "{}",
        format!("Server advertises: {}", advertised.join(", ")).bright_white()
    );

    Ok(Handshake {
        manifest,
        server_host: server.to_string(),
    })
}

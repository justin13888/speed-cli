//! `--allow` must hold on every listener, not only the control endpoint:
//! the test ports are just as reachable.

use std::time::Duration;

use eyre::Result;
use speed_cli::control::{
    ControlServerConfig, EnabledProtocols, PortOverrides, ServerManifest, ServerRuntime, bind_all,
    perform_handshake, run_control_server,
};
use speed_cli::performance::suite::{SuiteConfig, run_suite};
use speed_cli::report::SuiteReport;
use speed_cli::utils::allow::AllowList;
use speed_cli::utils::tls::TlsMaterial;
use tokio_util::sync::CancellationToken;

/// Run a short suite per protocol, all at once, against servers whose *test*
/// listeners allow only `allowed` while the control endpoint allows everyone.
async fn suites_against(allowed: &'static str) -> Result<Vec<SuiteReport>> {
    let suites = (0..6).map(|only| tokio::spawn(suite_against(allowed, only)));
    let mut reports = Vec::new();
    for suite in futures::future::join_all(suites).await {
        reports.push(suite??);
    }
    Ok(reports)
}

async fn suite_against(allowed: &str, only: usize) -> Result<SuiteReport> {
    let rt = ServerRuntime {
        bind: "127.0.0.1".parse()?,
        enable_cors: true,
        max_upload_size: 1 << 30,
        buffer_size: 65536,
        tls: TlsMaterial::self_signed()?,
        socket_buffer: None,
        allow: AllowList::from(vec![allowed.parse().map_err(|e| eyre::eyre!("{e}"))?]),
    };
    let protocols = EnabledProtocols {
        tcp: only == 0,
        udp: only == 1,
        http: only == 2,
        https: only == 3,
        http3: only == 4,
        quic: only == 5,
    };
    let bound = bind_all(&rt, protocols, PortOverrides::default()).await?;
    let manifest = ServerManifest::new(bound.entries.clone());
    let cancel = CancellationToken::new();
    let _listeners = bound.spawn(&rt, &cancel);
    let control_port = serve_control(manifest, AllowList::default(), &cancel).await?;

    let suite = run_suite(SuiteConfig {
        control_port,
        phase_duration: Duration::from_secs(1),
        warmup: Duration::ZERO,
        connections: 1,
        ..SuiteConfig::new("127.0.0.1".into())
    })
    .await?;
    cancel.cancel();
    Ok(suite)
}

async fn serve_control(
    manifest: ServerManifest,
    allow: AllowList,
    cancel: &CancellationToken,
) -> Result<u16> {
    // The server binds by itself, so the port found here can be taken before it
    // does. If so it exits, and another port is tried.
    for _ in 0..10 {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let config = ControlServerConfig {
            bind_addr: ([127, 0, 0, 1], port).into(),
            manifest: manifest.clone().into(),
            allow: allow.clone(),
        };
        let server = tokio::spawn(run_control_server(config, cancel.clone()));
        while !server.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let listening = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
            if listening.is_ok() && !server.is_finished() {
                return Ok(port);
            }
        }
    }
    Err(eyre::eyre!("no port for the control server"))
}

#[tokio::test(flavor = "multi_thread")]
async fn permitted_clients_can_use_every_listener() -> Result<()> {
    let suites = suites_against("127.0.0.0/8").await?;
    for suite in &suites {
        // Everything else is skipped as `proto/*`: not advertised.
        let failed: Vec<_> = suite
            .skipped
            .iter()
            .filter(|phase| !phase.label.ends_with("/*"))
            .collect();
        assert!(failed.is_empty(), "{failed:?}");
    }
    let ran: usize = suites.iter().map(|suite| suite.reports.len()).sum();
    assert_eq!(ran, 20, "every phase of every protocol");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn other_clients_can_use_none() -> Result<()> {
    for suite in suites_against("192.0.2.1").await? {
        let ran: Vec<_> = suite.reports.iter().map(|r| &r.label).collect();
        assert!(ran.is_empty(), "ran despite --allow: {ran:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_refused_handshake_says_why() -> Result<()> {
    let cancel = CancellationToken::new();
    let only_other = AllowList::from(vec!["192.0.2.1".parse().unwrap()]);
    let port = serve_control(ServerManifest::new(vec![]), only_other, &cancel).await?;
    let err = perform_handshake("127.0.0.1", port, &Default::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("403") && err.contains("--allow"), "{err}");
    cancel.cancel();
    Ok(())
}

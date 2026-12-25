//! Smoke test for the UDP blaster: latency, upload, and download
//! against a server bound on an ephemeral port.

use std::time::Duration;

use eyre::Result;
use speed_cli::TestType;
use speed_cli::performance::udp::client::run_udp_client;
use speed_cli::performance::udp::protocol::{BlasterPacket, Mode};
use speed_cli::performance::udp::server::run_udp_server;
use speed_cli::report::{MeasuredBy, NetworkProtocol, TestResult, UdpTestConfig};
use tokio_util::sync::CancellationToken;

async fn pick_port() -> Result<u16> {
    let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    Ok(s.local_addr()?.port())
}

#[tokio::test]
async fn upload_and_download_roundtrip() -> Result<()> {
    let port = pick_port().await?;
    let cancel = CancellationToken::new();
    let server_cancel = cancel.clone();
    let server =
        tokio::spawn(
            async move { run_udp_server(format!("127.0.0.1:{port}"), server_cancel).await },
        );
    tokio::time::sleep(Duration::from_millis(100)).await;

    let config = UdpTestConfig::new(
        "127.0.0.1".to_string(),
        Some(port),
        2, // 2-second test
        1,
        TestType::Bidirectional,
        vec![1024usize],
    )
    .with_warmup(Duration::from_millis(0))
    .with_target_rate_bps(10_000_000); // 10 Mbps - paceable on most boxes

    let report = run_udp_client(config).await?;

    let net = match &report.result {
        TestResult::Network(n) => {
            assert!(matches!(n.protocol, NetworkProtocol::Udp));
            n
        }
        _ => panic!("expected network result"),
    };

    let dl = net.download.values().next().expect("download");
    let ul = net.upload.values().next().expect("upload");
    assert!(
        dl.bytes_transferred() > 0,
        "download bytes must be > 0 (got {})",
        dl.bytes_transferred()
    );
    assert!(
        ul.bytes_transferred() > 0,
        "upload bytes must be > 0 (got {})",
        ul.bytes_transferred()
    );

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    Ok(())
}

#[tokio::test]
async fn latency_runs() -> Result<()> {
    let port = pick_port().await?;
    let cancel = CancellationToken::new();
    let server_cancel = cancel.clone();
    let server =
        tokio::spawn(
            async move { run_udp_server(format!("127.0.0.1:{port}"), server_cancel).await },
        );
    tokio::time::sleep(Duration::from_millis(100)).await;

    let config = UdpTestConfig::new(
        "127.0.0.1".to_string(),
        Some(port),
        2,
        1,
        TestType::LatencyOnly,
        Vec::<usize>::new(),
    )
    .with_warmup(Duration::from_millis(0));

    let report = run_udp_client(config).await?;
    let net = match &report.result {
        TestResult::Network(n) => n,
        _ => panic!("expected network result"),
    };
    let latency = net.latency.as_ref().expect("latency present");
    assert!(
        latency.successful_count() > 0,
        "got at least one RTT sample"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    Ok(())
}

/// Paced traffic on an idle loopback must arrive at the requested rate, with
/// nothing lost, in both directions. IPv6 because the client used to be
/// IPv4-only, and 8 KiB because the server used to truncate at 4 KiB.
#[tokio::test(flavor = "multi_thread")]
async fn paced_rate_is_delivered_and_measured_by_the_receiver() -> Result<()> {
    let Ok(socket) = tokio::net::UdpSocket::bind("[::1]:0").await else {
        eprintln!("skipped: no IPv6 loopback");
        return Ok(());
    };
    let port = socket.local_addr()?.port();
    drop(socket);
    let cancel = CancellationToken::new();
    let server = tokio::spawn(run_udp_server(format!("[::1]:{port}"), cancel.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let config = UdpTestConfig::new(
        "::1".to_string(),
        Some(port),
        3,
        2,
        TestType::Bidirectional,
        vec![8192usize],
    )
    .with_target_rate_bps(20_000_000);
    let report = run_udp_client(config).await?;
    let TestResult::Network(net) = &report.result else {
        panic!("expected network result");
    };
    for result in [&net.download[&8192], &net.upload[&8192]] {
        let mbps = result.avg_throughput() * 8.0 / 1e6;
        assert!((18.0..=21.0).contains(&mbps), "got {mbps:.2} Mbps");
        assert_eq!(result.measured_by, MeasuredBy::Receiver);
        assert_eq!(result.udp_stats.as_ref().unwrap().lost_packets, 0);
    }

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    Ok(())
}

/// A START without the server's token gets a small challenge and no data, so
/// a forged source address can't direct a flood at someone else.
#[tokio::test]
async fn unverified_start_gets_no_traffic() -> Result<()> {
    let port = pick_port().await?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(run_udp_server(format!("127.0.0.1:{port}"), cancel.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    socket.connect(("127.0.0.1", port)).await?;
    let start = BlasterPacket::Start {
        mode: Mode::Download,
        target_rate_bps: 0,
        payload_size: 1200,
        duration_ms: 1000,
        token: 12345,
    }
    .encode_to_vec(None);
    socket.send(&start).await?;

    let mut buf = [0u8; 2048];
    let mut received = 0;
    while let Ok(n) = tokio::time::timeout(Duration::from_millis(300), socket.recv(&mut buf)).await
    {
        let n = n?;
        assert!(matches!(
            BlasterPacket::decode(&buf[..n]),
            Some((BlasterPacket::Challenge { .. }, _))
        ));
        received += n;
    }
    assert!(received > 0 && received < start.len(), "{received} bytes");

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    Ok(())
}

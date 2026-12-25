use colored::*;
use eyre::{Result, WrapErr as _};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, trace, warn};

use clap::Parser;
use speed_cli::ClientMode;
use speed_cli::TestType;
use speed_cli::cli::{Cli, Commands, ExpectArgs};
use speed_cli::constants::{
    DEFAULT_UDP_PAYLOAD_SIZES, DEFAULT_UDP_RATE_MBPS, MAX_HTTP_UPLOAD_SIZE,
};
use speed_cli::control::{
    ControlServerConfig, EnabledProtocols, PortOverrides, ServerManifest, ServerRuntime,
    TestTransport, bind_all, perform_handshake, run_control_server,
};
use speed_cli::performance::http::HttpVersion;
use speed_cli::performance::http::client::run_http_test;
use speed_cli::performance::quic::client::run_quic_client;
use speed_cli::performance::suite::{SuiteConfig, default_connections, run_suite};
use speed_cli::performance::tcp::client::run_tcp_client;
use speed_cli::performance::udp::client::run_udp_client;
use speed_cli::report::{
    DEFAULT_TCP_READ_BUFFER, HttpTestConfig, QuicTestConfig, Spread, TcpTestConfig, TestReport,
    TestResult, UdpTestConfig, Verdict, VerdictOutcome,
};
use speed_cli::utils::allow::{AllowList, is_private};
use speed_cli::utils::export::{export_extension_supported, export_report, export_report_html};
use speed_cli::utils::file::can_write;
use speed_cli::utils::import::{LoadedReport, import_any_report_cbor};
use speed_cli::utils::net::LocalBind;
use speed_cli::utils::progress::with_progress_counter;
use speed_cli::utils::tls::TlsMaterial;

/// mimalloc as the global allocator (feature `mimalloc`, on by default).
/// Binary-only on purpose: the library must not impose an allocator on
/// embedders or integration tests. Opt out with `--no-default-features`
/// for allocator A/B runs (docs/PROFILING.md).
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<ExitCode> {
    // clap would exit with 2, which `--expect-*` uses for "too slow".
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            e.print()?;
            return Ok(ExitCode::from(u8::from(e.use_stderr())));
        }
    };
    speed_cli::utils::logging::init(cli.verbose, cli.quiet, cli.color);
    speed_cli::performance::engine::progress::set_enabled(!cli.quiet);
    trace!("Parsed CLI arguments: {cli:#?}");

    match cli.command {
        Commands::Client {
            local,
            expect,
            server,
            control_port,
            duration,
            warmup,
            protocol,
            export,
            connections,
            test_type,
            test_sizes,
            chunk_size,
            accounting,
            target_rate_mbps,
            congestion,
            socket_buffer,
        } => {
            if warmup >= duration {
                return Err(eyre::eyre!(
                    "--warmup ({warmup}s) must be less than --duration ({duration}s)"
                ));
            }
            let warmup = std::time::Duration::from_secs(warmup);
            let accounting = match accounting {
                speed_cli::cli::AccountingArg::Goodput => {
                    speed_cli::report::ThroughputAccounting::Goodput
                }
                speed_cli::cli::AccountingArg::Wire => {
                    speed_cli::report::ThroughputAccounting::Wire
                }
            };
            let target_rate_bps = target_rate_mbps
                .unwrap_or(match test_type {
                    TestType::LatencyUnderLoad => 0,
                    _ => DEFAULT_UDP_RATE_MBPS,
                })
                .saturating_mul(1_000_000);

            let mode = protocol;

            // Congestion control is a QUIC knob; rejecting it for TCP
            // protocols beats silently testing something else.
            if congestion == speed_cli::CongestionAlgorithm::Bbr
                && !matches!(mode, ClientMode::QUIC | ClientMode::HTTP3)
            {
                return Err(eyre::eyre!(
                    "--congestion bbr only applies to the QUIC-based protocols (-p quic, -p http3); \
                     TCP-based protocols use the OS congestion controller"
                ));
            }

            // Report rows are keyed by payload size in insertion order; sort the
            // user-supplied sizes ascending so the report is deterministic
            // regardless of the order given on the command line. Empty stays
            // empty — defaults are applied downstream and are already ascending.
            let mut test_sizes = test_sizes;
            test_sizes.sort_unstable();
            check_expectations(
                &expect,
                test_type,
                &test_sizes,
                matches!(mode, ClientMode::UDP).then_some(target_rate_bps),
            )?;
            let judged =
                expect.repeat > 1 || expect.expect_down.is_some() || expect.expect_up.is_some();
            if judged && test_sizes.is_empty() {
                test_sizes.push(link_payload_size(&mode));
            }

            // Verify export file path is writable.
            if let Some(export) = &export {
                if let Some(parent) = export.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                // Reject a typo'd extension now, not after the test.
                export_extension_supported(export)?;
                let first = export_path(export, 1, expect.repeat);
                if !can_write(&first)? {
                    return Err(eyre::eyre!(
                        "Export file is not writable: {}",
                        first.display()
                    ));
                }
            }

            let local = LocalBind::from(local);
            // Control handshake: discover ports + verify compatibility.
            let handshake = perform_handshake(&server, control_port, &local).await?;

            let transport = match mode {
                ClientMode::TCP => TestTransport::TcpRaw,
                ClientMode::UDP => TestTransport::UdpBlaster,
                ClientMode::QUIC => TestTransport::QuicRaw,
                ClientMode::HTTP1 => TestTransport::Http1,
                ClientMode::H2C => TestTransport::H2c,
                ClientMode::HTTP2 => TestTransport::Http2Tls,
                ClientMode::HTTP3 => TestTransport::Http3,
            };
            // QUIC transports resolve the listener matching the chosen
            // congestion controller; the rest use the first match.
            let (host, port) = match mode {
                ClientMode::QUIC | ClientMode::HTTP3 => {
                    handshake.endpoint_with(transport, congestion)?
                }
                _ => handshake.endpoint(transport)?,
            };

            let mut runs = Vec::new();
            for run in 1..=expect.repeat {
                let (host, test_sizes) = (host.clone(), test_sizes.clone());
                let report: TestReport = match mode {
                    ClientMode::TCP => {
                        let config = TcpTestConfig::new(
                            host,
                            Some(port),
                            duration,
                            connections,
                            test_type,
                            test_sizes,
                        )
                        .with_warmup(warmup)
                        .with_local(local.clone())
                        .with_accounting(accounting)
                        .with_socket_buffer(socket_buffer);
                        run_tcp_client(config).await?
                    }
                    ClientMode::UDP => {
                        let config = UdpTestConfig::new(
                            host,
                            Some(port),
                            duration,
                            connections,
                            test_type,
                            test_sizes,
                        )
                        .with_warmup(warmup)
                        .with_local(local.clone())
                        .with_accounting(accounting)
                        .with_target_rate_bps(target_rate_bps)
                        .with_socket_buffer(socket_buffer);
                        run_udp_client(config).await?
                    }
                    ClientMode::QUIC => {
                        let config = QuicTestConfig::new(
                            host,
                            Some(port),
                            duration,
                            connections,
                            test_type,
                            test_sizes,
                        )
                        .with_warmup(warmup)
                        .with_local(local.clone())
                        .with_accounting(accounting)
                        .with_congestion(congestion);
                        run_quic_client(config).await?
                    }
                    ClientMode::HTTP1 | ClientMode::HTTP2 | ClientMode::H2C | ClientMode::HTTP3 => {
                        let http_version = match mode {
                            ClientMode::HTTP1 => HttpVersion::HTTP1,
                            ClientMode::HTTP2 => HttpVersion::HTTP2,
                            ClientMode::H2C => HttpVersion::H2C,
                            ClientMode::HTTP3 => HttpVersion::HTTP3,
                            _ => unreachable!(),
                        };
                        let config = HttpTestConfig::new(
                            host,
                            Some(port),
                            duration,
                            connections,
                            test_type,
                            test_sizes,
                            chunk_size,
                            http_version,
                        )
                        .with_warmup(warmup)
                        .with_local(local.clone())
                        .with_accounting(accounting)
                        .with_congestion(congestion);
                        run_http_test(config).await?
                    }
                };

                let measured = goodput_mbps(&report);
                runs.push(measured);
                if expect.repeat == 1 {
                    println!("{}", "Client test completed.".green().bold());
                    println!("{report:#}");
                } else {
                    let shown: Vec<String> = ["download", "upload"]
                        .iter()
                        .zip(measured)
                        .filter_map(|(name, mbps)| Some(format!("{name} {:.1} Mbps", mbps?)))
                        .collect();
                    println!("Run {run}/{}: {}", expect.repeat, shown.join(", "));
                }

                if let Some(export) = &export {
                    let export = &export_path(export, run, expect.repeat);
                    with_progress_counter("Exporting test results", export_report(&report, export))
                        .await
                        .wrap_err_with(|| format!("exporting results to {}", export.display()))?;
                    println!(
                        "{}",
                        format!("Results exported to {}", export.to_string_lossy()).cyan()
                    );
                }
            }
            return Ok(summarize(&runs, &expect).exit_code().into());
        }

        Commands::Server {
            all,
            protocols,
            bind,
            allow,
            control_port,
            tcp_port,
            udp_port,
            http1_port,
            h2c_port,
            https_port,
            http3_port,
            quic_port,
            http3_bbr_port,
            quic_bbr_port,
            cert,
            key,
            socket_buffer,
        } => {
            use speed_cli::cli::ServerProtocol;
            let has = |p: ServerProtocol| all || protocols.contains(&p);
            let enabled = EnabledProtocols {
                tcp: has(ServerProtocol::Tcp),
                udp: has(ServerProtocol::Udp),
                http: has(ServerProtocol::Http),
                https: has(ServerProtocol::Https),
                http3: has(ServerProtocol::Http3),
                quic: has(ServerProtocol::Quic),
            };
            if !enabled.tcp
                && !enabled.udp
                && !enabled.http
                && !enabled.https
                && !enabled.http3
                && !enabled.quic
            {
                return Err(eyre::eyre!(
                    "At least one protocol must be enabled. Use --all or --protocol <p>."
                ));
            }

            println!("{}", "Starting server mode...".blue().bold());

            let allow = AllowList::from(allow);
            if allow.is_empty() && !is_private(bind) {
                warn!(
                    "anyone who can reach {bind} can run speed tests against this machine; \
                     restrict it with --allow <client IP>, or listen on a private address with --bind"
                );
            }

            // Resolve TLS material once; shared by HTTPS, HTTP/3, raw QUIC.
            let tls = match (cert, key) {
                (Some(cert), Some(key)) => {
                    if !cert.exists() || !key.exists() {
                        return Err(eyre::eyre!(
                            "Certificate and key files must exist: {} and {}",
                            cert.display(),
                            key.display()
                        ));
                    }
                    TlsMaterial::from_pem_files(&cert, &key)?
                }
                (None, None) => TlsMaterial::self_signed()?,
                _ => {
                    return Err(eyre::eyre!(
                        "Both --cert and --key must be specified together"
                    ));
                }
            };

            let cancel = CancellationToken::new();
            let rt = ServerRuntime {
                bind,
                enable_cors: true,
                max_upload_size: MAX_HTTP_UPLOAD_SIZE,
                buffer_size: DEFAULT_TCP_READ_BUFFER,
                tls,
                socket_buffer,
                allow: allow.clone(),
            };

            // Surface OS-level tuning hints once at startup; they also
            // travel inside every report's environment snapshot.
            if let Some(linux) = speed_cli::utils::env::Environment::capture().linux {
                for hint in linux.tuning_hints() {
                    info!("tuning hint: {hint}");
                }
            }
            let overrides = PortOverrides {
                tcp: tcp_port,
                udp: udp_port,
                http1: http1_port,
                h2c: h2c_port,
                https: https_port,
                http3: http3_port,
                quic: quic_port,
                http3_bbr: http3_bbr_port,
                quic_bbr: quic_bbr_port,
            };

            // Bind every test listener up front so the manifest carries
            // the real (often ephemeral) ports.
            let bound = bind_all(&rt, enabled, overrides).await?;
            let manifest = Arc::new(ServerManifest::new(bound.entries.clone()));

            println!(
                "{}",
                format!("Control endpoint: http://{bind}:{control_port}/manifest")
                    .green()
                    .bold()
            );
            for entry in &manifest.listeners {
                let label = match entry.congestion {
                    speed_cli::CongestionAlgorithm::Cubic => entry.transport.label().to_string(),
                    speed_cli::CongestionAlgorithm::Bbr => {
                        format!("{} (bbr)", entry.transport.label())
                    }
                };
                println!(
                    "  {:<12} -> {}:{}",
                    label.bright_white().bold(),
                    bind,
                    entry.port.to_string().yellow()
                );
            }

            let mut handles = bound.spawn(&rt, &cancel);

            // Control endpoint last, once the manifest is final.
            let control_addr = SocketAddr::new(bind, control_port);
            handles.push((
                "Control",
                tokio::spawn(run_control_server(
                    ControlServerConfig {
                        bind_addr: control_addr,
                        manifest,
                        allow,
                    },
                    cancel.clone(),
                )),
            ));

            // Signal handler: SIGINT (all platforms), SIGTERM on Unix.
            let cancel_for_signal = cancel.clone();
            tokio::spawn(async move {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{SignalKind, signal};
                    let mut sigterm = match signal(SignalKind::terminate()) {
                        Ok(s) => s,
                        Err(e) => {
                            error!("Failed to install SIGTERM handler: {e}");
                            return;
                        }
                    };
                    tokio::select! {
                        res = tokio::signal::ctrl_c() => {
                            if let Err(e) = res {
                                error!("ctrl_c handler error: {e}");
                                return;
                            }
                            println!("\n{}", "Received SIGINT, shutting down gracefully...".yellow().bold());
                        }
                        _ = sigterm.recv() => {
                            println!("\n{}", "Received SIGTERM, shutting down gracefully...".yellow().bold());
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    if let Err(e) = tokio::signal::ctrl_c().await {
                        error!("ctrl_c handler error: {e}");
                        return;
                    }
                    println!(
                        "\n{}",
                        "Received SIGINT, shutting down gracefully..."
                            .yellow()
                            .bold()
                    );
                }
                cancel_for_signal.cancel();
            });

            println!(
                "{}",
                format!(
                    "Started servers: {}",
                    handles
                        .iter()
                        .map(|(name, _)| *name)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
                .blue()
                .bold()
            );

            let results = futures::future::join_all(
                handles
                    .into_iter()
                    .map(|(name, handle)| async move { (name, handle.await) }),
            )
            .await;

            let mut any_failed = false;
            for (name, result) in results {
                match result {
                    Ok(Ok(())) => info!("{name} server completed successfully"),
                    Ok(Err(e)) => {
                        error!("{name} server failed: {e}");
                        any_failed = true;
                    }
                    Err(e) => {
                        error!("{name} server task panicked: {e}");
                        any_failed = true;
                    }
                }
            }
            if any_failed {
                return Err(eyre::eyre!("one or more server listeners failed"));
            }
        }

        Commands::Report { file, export_html } => {
            if !file.exists() {
                return Err(eyre::eyre!(
                    "Report file does not exist: {}",
                    file.display()
                ));
            }
            if !file.is_file() {
                return Err(eyre::eyre!("Report path is not a file: {}", file.display()));
            }
            let ext = file
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase());
            match ext.as_deref() {
                Some("html") => {
                    return Err(eyre::eyre!(
                        "HTML reports are for browsers, not re-import: {}",
                        file.display()
                    ));
                }
                Some("cbor") | None => {
                    // Single-test and suite CBOR files share the same
                    // extension; the importer detects which this is.
                    let loaded = with_progress_counter(
                        "Loading report from CBOR file",
                        import_any_report_cbor(&file),
                    )
                    .await?;
                    match export_html {
                        None => match &loaded {
                            LoadedReport::Single(report) => println!("{report:#}"),
                            LoadedReport::Suite(suite) => println!("{suite}"),
                        },
                        Some(html_file) => {
                            let export = async {
                                match &loaded {
                                    LoadedReport::Single(report) => {
                                        export_report_html(report.as_ref(), &html_file).await
                                    }
                                    LoadedReport::Suite(suite) => {
                                        export_report_html(suite.as_ref(), &html_file).await
                                    }
                                }
                            };
                            with_progress_counter("Exporting report to HTML", export)
                                .await
                                .wrap_err_with(|| {
                                    format!("exporting HTML report to {}", html_file.display())
                                })?;
                            println!(
                                "{}",
                                format!("HTML report exported to {}", html_file.display()).cyan()
                            );
                        }
                    }
                }
                Some(other) => {
                    return Err(eyre::eyre!(
                        "Unsupported report extension `.{other}`: only `.cbor` is accepted ({})",
                        file.display()
                    ));
                }
            }
        }

        Commands::Suite {
            local,
            server,
            control_port,
            duration,
            warmup,
            connections,
            udp_target_rate_mbps,
            no_tls,
            accounting,
            congestion,
            socket_buffer,
            export,
        } => {
            if warmup >= duration {
                return Err(eyre::eyre!(
                    "--warmup ({warmup}s) must be less than per-phase --duration ({duration}s)"
                ));
            }
            // Unset → auto-derive from the client's core count (capped).
            let connections = connections.unwrap_or_else(default_connections);
            let cfg = SuiteConfig {
                control_port,
                phase_duration: std::time::Duration::from_secs(duration),
                warmup: std::time::Duration::from_secs(warmup),
                connections,
                udp_target_rate_mbps,
                accounting: match accounting {
                    speed_cli::cli::AccountingArg::Goodput => {
                        speed_cli::report::ThroughputAccounting::Goodput
                    }
                    speed_cli::cli::AccountingArg::Wire => {
                        speed_cli::report::ThroughputAccounting::Wire
                    }
                },
                include_tls: !no_tls,
                congestion,
                socket_buffer,
                local: local.into(),
                // `server` plus the shared I/O-size defaults come from `new`.
                ..SuiteConfig::new(server)
            };

            if let Some(export) = &export {
                // Reject a typo'd extension now, not after a multi-minute run.
                export_extension_supported(export)?;
                if let Some(parent) = export.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if !can_write(export)? {
                    return Err(eyre::eyre!(
                        "Export file is not writable: {}",
                        export.display()
                    ));
                }
            }

            let suite = run_suite(cfg).await?;

            println!("{}", "Suite completed.".green().bold());
            println!("{suite}");

            if let Some(export) = &export {
                export_report(&suite, export)
                    .await
                    .wrap_err_with(|| format!("exporting suite report to {}", export.display()))?;
                println!(
                    "{}",
                    format!("Suite report exported to {}", export.display()).cyan()
                );
            }
        }

        Commands::Completions { shell } => {
            use clap::CommandFactory as _;
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "speed-cli",
                &mut std::io::stdout(),
            );
        }

        Commands::Man { out_dir } => {
            use clap::CommandFactory as _;
            std::fs::create_dir_all(&out_dir)?;
            clap_mangen::generate_to(Cli::command(), &out_dir)?;
        }
    }

    Ok(ExitCode::SUCCESS)
}

/// One payload size that suits measuring a link rather than comparing sizes.
fn link_payload_size(mode: &ClientMode) -> usize {
    match mode {
        ClientMode::TCP | ClientMode::QUIC => 64 * 1024,
        ClientMode::UDP => DEFAULT_UDP_PAYLOAD_SIZES[0],
        ClientMode::HTTP1 | ClientMode::H2C | ClientMode::HTTP2 | ClientMode::HTTP3 => {
            10 * 1024 * 1024
        }
    }
}

/// Reject `--expect-*` / `--repeat` combinations that have no clear answer.
fn check_expectations(
    expect: &ExpectArgs,
    test_type: TestType,
    sizes: &[usize],
    udp_rate_bps: Option<u64>,
) -> Result<()> {
    if expect.repeat == 1 && expect.expect_down.is_none() && expect.expect_up.is_none() {
        return Ok(());
    }
    if sizes.len() > 1 {
        eyre::bail!("--expect-* and --repeat judge one payload size; pass a single --sizes value");
    }
    let (down, up) = match test_type {
        TestType::Download => (true, false),
        TestType::Upload => (false, true),
        TestType::Bidirectional | TestType::Simultaneous | TestType::FullDuplex => (true, true),
        TestType::LatencyOnly | TestType::LatencyUnderLoad => {
            eyre::bail!("--expect-* and --repeat apply to throughput tests, not latency ones");
        }
    };
    for (flag, expected, tested) in [
        ("--expect-down", expect.expect_down, down),
        ("--expect-up", expect.expect_up, up),
    ] {
        let Some(expected) = expected else { continue };
        if !tested {
            eyre::bail!("{flag} was given, but this --type doesn't measure that direction");
        }
        if let Some(bps) = udp_rate_bps
            && bps > 0
            && expected > bps as f64 / 1e6
        {
            eyre::bail!(
                "{flag} {expected} can't be reached while sending {} Mbps; raise --target-rate-mbps",
                bps as f64 / 1e6
            );
        }
    }
    Ok(())
}

/// Goodput per direction in Mbps, in the order download, upload.
fn goodput_mbps(report: &TestReport) -> [Option<f64>; 2] {
    let TestResult::Network(result) = &report.result else {
        return [None, None];
    };
    [&result.download, &result.upload].map(|sizes| {
        sizes
            .values()
            .next()
            .map(|r| r.avg_throughput() * 8.0 / 1e6)
    })
}

/// Where to export run number `run`: `report.cbor` itself for a single run,
/// `report-run2.cbor` for one of several.
fn export_path(path: &Path, run: u16, repeat: u16) -> PathBuf {
    if repeat == 1 {
        return path.to_path_buf();
    }
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!("-run{run}"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// Print the spread of repeated runs and judge them. Returns the worst
/// outcome, or `Pass` when nothing was expected.
fn summarize(runs: &[[Option<f64>; 2]], expect: &ExpectArgs) -> VerdictOutcome {
    let mut worst = VerdictOutcome::Pass;
    for (i, (direction, expected)) in [
        ("Download", expect.expect_down),
        ("Upload", expect.expect_up),
    ]
    .into_iter()
    .enumerate()
    {
        let values: Vec<f64> = runs.iter().filter_map(|run| run[i]).collect();
        let Some(spread) = Spread::of(&values) else {
            continue;
        };
        if values.len() > 1 {
            println!(
                "{direction}: median {:.1} Mbps over {} runs (middle half {:.1} to {:.1}, range {:.1} to {:.1})",
                spread.median,
                values.len(),
                spread.q1,
                spread.q3,
                spread.min,
                spread.max,
            );
        }
        if let Some(expected) = expected {
            let verdict = Verdict::judge(direction, spread, expected, expect.tolerance);
            println!("{verdict}");
            worst = worst.max(verdict.outcome);
        }
    }
    worst
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect(down: Option<f64>, up: Option<f64>, repeat: u16) -> ExpectArgs {
        ExpectArgs {
            expect_down: down,
            expect_up: up,
            tolerance: 10.0,
            repeat,
        }
    }

    #[test]
    fn rejects_expectations_that_cannot_be_judged() {
        let bidi = TestType::Bidirectional;
        let ok = |e, t, sizes: &[usize], rate| check_expectations(&e, t, sizes, rate).is_ok();
        assert!(ok(
            expect(None, None, 1),
            TestType::LatencyOnly,
            &[1, 2],
            None
        ));
        assert!(ok(expect(Some(90.0), Some(9.0), 5), bidi, &[1], None));
        assert!(!ok(
            expect(Some(90.0), None, 1),
            TestType::Upload,
            &[],
            None
        ));
        assert!(!ok(expect(None, None, 3), TestType::LatencyOnly, &[], None));
        assert!(!ok(expect(None, None, 3), bidi, &[1, 2], None));
        // UDP can't deliver more than it offers; 0 means saturate.
        assert!(!ok(
            expect(Some(500.0), None, 1),
            bidi,
            &[],
            Some(100_000_000)
        ));
        assert!(ok(expect(Some(500.0), None, 1), bidi, &[], Some(0)));
    }

    #[test]
    fn worst_direction_decides() {
        let runs = [[Some(95.0), Some(50.0)]];
        assert_eq!(
            summarize(&runs, &expect(Some(100.0), None, 1)),
            VerdictOutcome::Pass
        );
        assert_eq!(
            summarize(&runs, &expect(Some(100.0), Some(100.0), 1)),
            VerdictOutcome::Fail
        );
    }

    #[test]
    fn run_exports_keep_their_extension() {
        assert_eq!(export_path(Path::new("b.html"), 1, 1), Path::new("b.html"));
        assert_eq!(
            export_path(Path::new("a/b.html"), 2, 3),
            Path::new("a/b-run2.html")
        );
        assert_eq!(export_path(Path::new("b"), 2, 3), Path::new("b-run2"));
    }
}

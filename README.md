# speed-cli

**Verify that the path between two machines you control delivers the speed you expect, for the protocols your applications use.**

Think iperf3 for the application layer. You run speed-cli on both ends, and one command measures raw TCP, UDP, raw QUIC, HTTP/1.1, h2c, HTTP/2 and HTTP/3 over the same path, so you can see not just what the link carries but what each protocol gets out of it.

## When to use it

| Question | Tool |
|---|---|
| Is the path between my two hosts (VPN, tunnel, cloud link) as fast as it should be, and for which protocols? | **speed-cli** |
| What is the raw TCP/UDP capacity of a link? | [iperf3](https://github.com/esnet/iperf) is the reference; speed-cli agrees with it within 5% ([how that is checked](docs/VALIDATION.md)) |
| How fast is my internet connection to someone else's server? | speedtest.net, fast.com |
| How many requests can my web server handle? | wrk, h2load, oha |

## Can I trust the numbers?

Every protocol and direction is tested in CI against links whose capacity is set by construction, and compared with iperf3. Throughput is counted **where data arrives**, not where it was handed to a socket. [docs/VALIDATION.md](docs/VALIDATION.md) has the method, the results, and how to check it on your own machine or path.

## Features

- **Seven protocols, one handshake**: TCP, UDP, raw QUIC, HTTP/1.1, h2c, HTTP/2, HTTP/3
- **A verdict**: `--expect-down 500 --repeat 5` says pass, fail or too noisy to tell, with an exit code for scripts
- **Choose the path**: `--interface wg0` or `--bind <ip>` picks the interface or source address
- **More than throughput**: latency percentiles, jitter, packet loss, and latency under load (bufferbloat)
- **Reports**: self-contained HTML, or CBOR you can re-open later
- **No root needed**: one binary, ports above 1024, on Linux, macOS and Windows

## Installation

### Prebuilt binary (no root, no toolchain)

One static file that runs on any Linux distribution. Install it on **both** machines (use `aarch64` for ARM):

```sh
mkdir -p ~/.local/bin && cd "$(mktemp -d)"
name=speed-cli-x86_64-unknown-linux-musl
base=https://github.com/justin13888/speed-cli/releases/latest/download
curl -fLO "$base/$name.tar.gz" -fLO "$base/$name.sha256"
sha256sum -c "$name.sha256" && tar xzf "$name.tar.gz" -C ~/.local/bin
~/.local/bin/speed-cli --version
```

If `/home` is mounted `noexec`, extract to any directory that isn't. To install on a host without internet access, download elsewhere and copy the file over with `scp`.

macOS tarballs and Windows zips are on the [latest release](https://github.com/justin13888/speed-cli/releases/latest) too.

### Homebrew (macOS / Linux)

```sh
brew install justin13888/tap/speed-cli
```

### Cargo

Needs a Rust toolchain ([rustup](https://rustup.rs/)) and CMake.

```sh
cargo install speed-cli
```

Builds use [mimalloc](https://github.com/microsoft/mimalloc) by default; add `--no-default-features` for the system allocator (see [docs/PROFILING.md](docs/PROFILING.md)).

### From source

```sh
git clone https://github.com/justin13888/speed-cli
cd speed-cli
cargo install --path .
```

### TLS

The HTTPS, HTTP/3 and QUIC listeners generate a self-signed certificate unless you pass `--cert` and `--key` (`./gen-cert.sh` makes a pair for testing). The client never validates certificates, so self-signed servers just work, and the numbers exclude the cost of chain validation.

## Verify a path

On the server, listen on the address of the network under test and admit only the other machine:

```sh
speed-cli server --all -b 10.8.0.1 --allow 10.8.0.2
```

On the client, say what you expect in Mbps (download is server to client):

```sh
speed-cli client -p tcp -s 10.8.0.1 -c 4 --repeat 5 --expect-down 500 --expect-up 100
speed-cli suite -s 10.8.0.1 -e path.html     # every protocol, one report
```

| Exit code | Meaning |
|---|---|
| 0 | At least three quarters of the runs reached the expectation, less `--tolerance` (default 10%) |
| 2 | At most a quarter did: the path is slower than expected |
| 3 | In between: too noisy to say, so repeat more or run longer |
| 1 | The test couldn't run, or the command line was wrong |

[docs/WIREGUARD.md](docs/WIREGUARD.md) walks through a WireGuard tunnel to a public server, firewalls included.

## Quick Start

The server publishes a single JSON **control endpoint** (default port
`9000`). Every enabled protocol binds its own OS-assigned ephemeral
port; clients discover those ports — and verify wire-protocol
compatibility — by handshaking against the control port. The control
port is the only port you normally choose.

```sh
# Start server (control endpoint on 9000; every test listener ephemeral)
speed-cli server --all                                 # all protocols
speed-cli server --protocol tcp --protocol udp         # selected protocols only
speed-cli server --all --control-port 9100             # pick a different control port
speed-cli server --all -b 192.168.1.100                # listen on one address only
speed-cli server --all --allow 10.0.0.0/8              # admit only these clients

# Run a single-protocol client test (only --server + --control-port needed)
speed-cli client --protocol tcp   -s <server-ip>       # raw TCP
speed-cli client --protocol udp   -s <server-ip>       # UDP blaster
speed-cli client --protocol quic  -s <server-ip>       # raw QUIC streams
speed-cli client --protocol http1 -s <server-ip>       # HTTP/1.1
speed-cli client --protocol http2 -s <server-ip>       # HTTP/2 (TLS)
speed-cli client --protocol h2c   -s <server-ip>       # HTTP/2 cleartext
speed-cli client --protocol http3 -s <server-ip>       # HTTP/3 (over QUIC)

# WiFi latency-under-load stress test (UDP): idle baseline + latency under saturation
speed-cli client --protocol udp --type latency-load -s <server-ip>

# Longer test, more connections, export to CBOR
speed-cli client --protocol http1 -s 192.168.1.100 -d 60 -c 4 -e results.cbor

# Run the full multi-protocol suite (drives every advertised protocol)
speed-cli suite -s <server-ip>
speed-cli suite -s <server-ip> --control-port 9100 -e suite.cbor
speed-cli suite -s <server-ip> -e suite.html           # rendered HTML report

# Choose which interface or source address the client uses
speed-cli client --protocol tcp -s <server-ip> --interface wg0   # Linux
speed-cli client --protocol tcp -s <server-ip> --bind 10.8.0.2

# QUIC/HTTP3 with BBR congestion control (both directions; default is CUBIC)
speed-cli client --protocol quic  -s <server-ip> --congestion bbr
speed-cli client --protocol http3 -s <server-ip> --congestion bbr
speed-cli suite -s <server-ip> --congestion bbr        # applies to QUIC phases only

# Pin SO_RCVBUF/SO_SNDBUF instead of kernel autotuning (TCP/UDP tests)
speed-cli client --protocol tcp -s <server-ip> --socket-buffer 8388608

# Print a previously saved result (single-test or suite CBOR, auto-detected)
speed-cli report -f results.cbor
speed-cli report -f suite.cbor --export-html suite.html
```

For more advanced usage, refer to help:

```sh
speed-cli -h
speed-cli client -h
speed-cli server -h

# Verbosity / color are global: -v (debug), -vv (trace), -q (quiet), --color never
# Shell completions and man pages:
speed-cli completions zsh > _speed-cli   # bash | zsh | fish | powershell | elvish
speed-cli man --out-dir ./man
```

### Exporting Results

Add a `-e` or `--export` flag to `client` or `suite` commands to save
results. The data format is CBOR — there is no JSON export. HTML is
available as a rendered single-file report (inline SVG charts, no
external assets) for visual inspection.

```bash
# Export raw data (re-importable)
speed-cli client --protocol <p> -s <server-ip> -e results.cbor

# Export rendered HTML report (works for `suite` too)
speed-cli client --protocol <p> -s <server-ip> -e results.html

# No extension implies CBOR
speed-cli client --protocol <p> -s <server-ip> -e results
```

Other extensions (`.json`, `.txt`, …) are rejected with a clear error.
`speed-cli report -f <file>` re-opens any CBOR export — single-test or
suite, auto-detected — and can render it with `--export-html`.

## WiFi / Latency-Under-Load Stress Test

WiFi cards and the AP on the other end produce their worst latency *under load* —
airtime contention, driver/AP queue buildup (bufferbloat), power-save wakeups,
background scans and rate adaptation all show up as latency spikes that an idle
ping never sees. The `latency-under-load` test (UDP only) exposes them:

```sh
# Captures a short idle baseline, then probes latency at ~200 Hz while
# saturating the link in both directions.
speed-cli client --protocol udp --type latency-load -s <server-ip>

# Aliases: --type wifi, --type latency-under-load
# Export an HTML report with the interactive-looking latency chart:
speed-cli client --protocol udp --type wifi -s <server-ip> -d 30 -e wifi.html
```

How to read the output:

- **Latency over time** — a time-vs-latency chart (Unicode sparkline in the
  terminal, an SVG in the HTML report) so spikes are visible at a glance. The
  HTML chart overlays the idle baseline against the under-load series.
- **Spikes** — a verdict (`Clean` / `Occasional` / `Frequent`) from adaptive
  spike detection: any probe exceeding `max(median × 3, median + 20 ms)` counts
  as a spike. Frequent or severe spikes point at a misbehaving card / AP.
- **Tail RTT (p95 / p99 / p99.9)** — the tail is where WiFi latency hides; the
  median can look healthy while the tail tells the real story.
- **Bufferbloat** — the median and p99 latency *inflation* from idle to under
  load. A large jump is the classic bufferbloat signature.

Loopback (`-s 127.0.0.1`) is useful for a smoke test but won't show real spikes —
point it across the actual WiFi link to a server on the wired side to see them.
Use `--target-rate-mbps <N>` to probe latency under a fixed load instead of full
saturation.

## Developer Notes

### HTTP Test Endpoints

When running server with HTTP, the following endpoints are available:

- `GET /download?size=<total_size>&chunk_size=<chunk_size>` - Download test data
- `POST /upload` - Upload test endpoint
- `GET /latency` - Minimal latency test
- `GET /info` - Server information
- `GET /health` - Server health check

### UDP Test Implementation

The UDP test uses a small, iperf3-u-style "blaster" protocol: a fixed-rate sender, no retransmissions, server-side counting of received / lost / out-of-order packets and RFC 3550 interarrival jitter. It sends 1200-byte payloads at 100 Mbps unless told otherwise with `--sizes` and `--target-rate-mbps <N>` (`0` saturates). It has no congestion control, so it will push other traffic aside on a busy link. Packets go out in bursts of about 1 ms. Payloads that don't fit the path MTU are refused with a suggested size rather than silently lost. A QUIC-based congestion-controlled UDP mode is on the roadmap.

### Congestion Control

TCP tests always use the OS congestion controller (recorded in every
report's environment snapshot) — there is no portable per-socket TCP knob.
The QUIC-based tests (`quic`, `http3`) accept `--congestion {cubic,bbr}`:
the server binds one listener per algorithm and the client dials the
matching one, so both directions use the chosen controller. See
[docs/PROTOCOL.md](docs/PROTOCOL.md) and [ROADMAP.md](ROADMAP.md) for the
design rationale.

## Roadmap

Planned work and deliberately-deferred decisions (io_uring, kTLS,
TCP BBR, …) live in [ROADMAP.md](ROADMAP.md), with rationale.

## Development

This repo uses [mise](https://mise.jdx.dev) for tooling/tasks and [hk](https://hk.jdx.dev)
for git hooks. See [CONTRIBUTING.md](CONTRIBUTING.md) for details.

```bash
mise install && mise run setup   # install pinned tools + git hooks
mise run check                   # fmt, clippy -D warnings, typos, unused-deps
mise run test                    # nextest + doctests
mise run bench                   # criterion benchmarks
mise run bench-loopback          # sustained loopback suite run (A/B harness)
mise run validate                # check accuracy on shaped links (Linux, needs tc)
```

For profiling (flamegraphs) and benchmarking methodology, see
[docs/PROFILING.md](docs/PROFILING.md).

## Contributing

Contributions are welcome. The most useful ones make a result more trustworthy: a path where speed-cli and iperf3 disagree, or a case for `scripts/validate_shaped.py` that it gets wrong.

## License

This project is licensed under the [Apache License 2.0](LICENSE).

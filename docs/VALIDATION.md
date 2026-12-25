# Validating the numbers

A speed test that runs is not the same as a speed test that is right. There is
no way to tell from a report alone, so speed-cli is checked against two things
that don't depend on it: links whose capacity is known, and iperf3.

## 1. Links of known capacity

`scripts/validate-shaped.sh` joins network namespaces into
client - router - server and shapes the router with `tc netem`. The right
answer then follows from arithmetic: a 100 Mbit/s link with a 1500-byte MTU
carries at most 100 x 1448 / 1514 = 95.6 Mbps of TCP payload, because each
1514-byte frame holds 1448 bytes of data.

The shaped rates are far below what a CPU can push, so this stays valid on a
busy machine. It touches nothing outside its own namespaces and needs no root.

```sh
cargo build --release
./scripts/validate-shaped.sh                     # everything, about a minute
./scripts/validate-shaped.sh http2 udp-loss      # selected cases
```

It needs Linux with `tc` (Fedora: `iproute-tc`; Debian: `iproute2`) and the
`sch_netem` module. With `iperf3` installed it also compares against that.
CI runs it on every pull request.

Results for one direction or both, in Mbps unless noted. "Before" is the
code just before these checks existed, kept as a reminder of what an
unvalidated tool can report.

| Link | Test | Correct | Before | Now |
|---|---|---|---|---|
| 100 Mbit | TCP down / up | 95.6 | 95.5 / 94.9 | 96.0 / 95.9 |
| 100 Mbit | HTTP/1.1 down / up | 95.6 | 107.8 / 107.9 | 95.6 / 95.6 |
| 100 Mbit | HTTP/2 down / up | 95.6 | 105.9 / 109.1 | 95.6 / 95.3 |
| 100 Mbit | HTTP/3 down / up | below 95.6 | 107.7 / 109.1 | 94.9 / 93.9 |
| 10 Mbit, 40 ms RTT | TCP up, 4 connections | 8.95 (iperf3) | 10.6 | 8.84 |
| 300 Mbit, 100 ms RTT | one QUIC stream, down / up | below 287 | 85 / 85 | 285 / 282 |
| 300 Mbit, 100 ms RTT | one HTTP/3 stream, down | below 287 | 129 | 271 |
| 100 Mbit | UDP sent at 50, down / up | 50 | 7.3 / 43.9 | 50.0 / 50.0 |
| 100 Mbit | UDP sent at 200, up | 94.8, 53% lost | 135, 30% lost | 94.8, 52% lost |
| 1% loss | UDP loss, down / up | 1% | 0.9% / 1.0% | 1.1% / 1.2% |
| 1420 MTU | 1400-byte UDP payload | refused | a number | refused |
| 40 ms RTT | TCP / UDP / QUIC latency | 40 ms | 40.1 to 40.3 ms | 40.1 to 40.2 ms |

A case may read up to 1% above the ceiling, because the server times arrivals
in 100 ms steps. The slow uplink is judged against iperf3 because four flows
overflowing its long queue really do lose some goodput.

## 2. iperf3 on your own path

A shaped link can't reproduce your NIC, your VPN's CPU cost or your provider.
On a real path compare with iperf3, and expect both to move around:

1. Alternate the tools, `iperf3, speed-cli, iperf3, speed-cli, ...`, so a slow
   patch hits both.
2. Compare medians of five or more runs, not single runs.
3. Match the settings: same direction, stream count and duration, and compare
   with iperf3's *receiver* line.

```sh
iperf3 -c <server> -P 4 -t 10 -O 1          # upload; add -R for download
speed-cli client -p tcp -s <server> -c 4 -d 11 --type upload
```

Medians within 10% agree. If they don't, please open an issue with both outputs.

## What is measured

- **Goodput**: application payload per second. A link's advertised rate counts
  headers too, so even a perfect TCP test shows about 94 to 96% of it.
  `--accounting wire` adds an *estimate* of IP and transport headers for a
  1500-byte MTU; it doesn't include VPN or link-layer overhead.
- **Window**: from the end of `--warmup` to `--duration`, the same for every
  protocol. Bytes are apportioned to it by when they arrived.
- **Uploads** are timed by the server and reported back. If that report is
  lost, the result says `Measured By: sender` and may read high.

## Noise

Real systems are noisy, and one run tells you little. Use `--repeat`: the
verdict looks at where most runs landed, so one bad run neither fails a good
path nor passes a bad one. If it answers "inconclusive", the noise is as large
as the difference you are asking about.

# Testing a WireGuard tunnel

The setup: **A** sits on a private network and reaches **B**, which has a public
IP, through a WireGuard tunnel. Is the tunnel as fast as it should be?

Nothing here needs root. The examples use `10.8.0.2` for A and `10.8.0.1` for B
*inside the tunnel*; `ip addr show wg0` prints yours.

## 1. Start the server on B

```sh
speed-cli server --all -b 10.8.0.1 --allow 10.8.0.2
```

Because it listens on the tunnel address, nothing is exposed to the internet.

The client only needs port 9000/tcp to be told the rest, but the tests
themselves use random ports. If B's firewall filters the tunnel interface, pin
them and ask for exactly these to be opened:

```sh
speed-cli server --all -b 10.8.0.1 --allow 10.8.0.2 \
  --tcp-port 9001 --http1-port 9002 --h2c-port 9003 --https-port 9004 \
  --udp-port 9001 --quic-port 9002 --http3-port 9003 \
  --quic-bbr-port 9004 --http3-bbr-port 9005
# TCP 9000-9004 and UDP 9001-9005
```

## 2. Measure from A

```sh
# Everything once, as a report to look at (about 4 minutes)
speed-cli suite -s 10.8.0.1 --interface wg0 -e tunnel.html

# A verdict: is it at least 500 down and 100 up, less 10%?
speed-cli client -p tcp -s 10.8.0.1 --interface wg0 -c 4 \
  --repeat 5 --expect-down 500 --expect-up 100
echo $?     # 0 yes, 2 no, 3 too noisy, 1 couldn't run
```

Download is B to A, upload is A to B. `--interface` guarantees the test uses the
tunnel, or fails. Without root it needs Linux 5.7 or later; on older kernels
leave it out, since the route to `10.8.0.1` already goes through the tunnel.

## 3. Is the tunnel the bottleneck?

Measure the same path without it. This does expose the server, so allow only
A's public address and stop it afterwards. B's firewall must admit the ports.

```sh
# B, with the --*-port flags from above if its firewall filters
speed-cli server --all --allow <A's public IP>
# A
speed-cli client -p tcp -s <B's public IP> -c 4 --repeat 5
speed-cli client -p udp -s <B's public IP> --target-rate-mbps 500 --repeat 5
```

WireGuard's headers cost about 4% of TCP goodput. A bigger gap means something:

| Symptom | Likely cause |
|---|---|
| Tunnel much slower than direct TCP, one core busy on A or B | WireGuard's encryption is CPU-bound |
| Direct **UDP** is as slow or lossy as the tunnel, direct TCP is fine | The network throttles UDP, which is what WireGuard is made of |
| `--sizes 1300` over UDP is refused with a smaller MTU suggested | The tunnel MTU is too large for the path; lower `MTU` in the WireGuard config |
| One connection is slow but `-c 8` is fast | Per-connection limits: loss, or socket buffers too small for the latency |
| Throughput fine, `-p udp --type latency-load` shows large inflation | Bufferbloat on the slower side's uplink |

UDP tests have no congestion control. Start at a rate the link should carry and
raise it, rather than saturating a production uplink.

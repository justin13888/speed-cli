#!/usr/bin/env python3
"""Check speed-cli's numbers against links whose real capacity is known.

Each case builds client -- router -- server out of three network namespaces and
shapes the router with `tc netem`, so the correct answer is set by construction
rather than by another tool. The shaped rates are far below what any CPU can
push, which keeps the result valid on a busy machine.

Usage (via scripts/validate-shaped.sh, which provides the privileges):
    validate_shaped.py --bin target/release/speed-cli [--report-only] [case ...]

Exits non-zero if any measurement falls outside its expected range. Cases run
six at a time; the whole table takes about a minute. See docs/VALIDATION.md.
"""

import argparse
import concurrent.futures
import dataclasses
import json
import os
import re
import shutil
import subprocess
import sys
import time

ETH = 14  # netem charges the Ethernet header against the rate
CLIENT, SERVER = "10.77.1.2", "10.77.2.2"


def tcp_goodput(rate, mtu=1500):
    """Best TCP goodput in Mbps: 20 B IP + 32 B TCP with timestamps."""
    return rate * (mtu - 52) / (mtu + ETH)


def udp_goodput(rate, payload=1200):
    """Best UDP goodput in Mbps: 24 B blaster + 28 B UDP/IP headers."""
    return rate * payload / (payload + 24 + 28 + ETH)


@dataclasses.dataclass
class Case:
    name: str
    args: str
    # metric -> (low, high). Metrics: down, up, down_loss, up_loss, rtt, error.
    expect: dict
    rate: int = 100  # Mbit/s, each direction
    delay: float = 0  # ms, one way
    loss: float = 0  # percent
    mtu: int = 1500
    limit: int = 400  # netem queue, packets
    env: dict = dataclasses.field(default_factory=dict)
    iperf: bool = False
    # Mbit/s of a second, non-default client uplink "alt0", if any.
    alt_rate: int = 0


def near(value, pct_low, pct_high):
    return (value * (1 - pct_low / 100), value * (1 + pct_high / 100))


BASE = tcp_goodput(100)
TUNNEL = tcp_goodput(100, 1420)
HTTP = "--sizes 10485760 -c 4 -d 7"

CASES = [
    Case("tcp", "-p tcp --sizes 65536 -d 7", {"down": near(BASE, 3, 1), "up": near(BASE, 3, 1)}, iperf=True),
    Case("tcp-parallel", "-p tcp --sizes 65536 -c 8 -d 7", {"down": near(BASE, 3, 1), "up": near(BASE, 3, 1)}),
    # Long sends into a slow uplink: anything counted before it is delivered shows up here.
    # Four flows overflowing a 480 ms queue lose some goodput for real (iperf3 agrees), hence
    # the lower floor; the iperf3 comparison is the tight check.
    Case("tcp-slow-uplink", "-p tcp --sizes 65536 -c 4 -d 7 --type upload",
         {"up": near(tcp_goodput(10), 10, 2)}, rate=10, delay=20, iperf=True),
    Case("tcp-tunnel-mtu", "-p tcp --sizes 65536 -d 7",
         {"down": near(TUNNEL, 3, 1), "up": near(TUNNEL, 3, 1)}, mtu=1420),
    Case("http1", f"-p http1 {HTTP}", {"down": near(BASE, 3, 1), "up": near(BASE, 4, 1)}),
    Case("h2c", f"-p h2c {HTTP}", {"down": near(BASE, 3, 1), "up": near(BASE, 5, 1)}),
    Case("http2", f"-p http2 {HTTP}", {"down": near(BASE, 4, 1), "up": near(BASE, 6, 1)}),
    Case("http3", f"-p http3 {HTTP}", {"down": near(BASE, 6, 1), "up": near(BASE, 7, 1)}),
    # 4 x 10 MB at 20 Mbit takes 17 s per round: every request crosses a window edge.
    Case("http1-slow", f"-p http1 {HTTP}",
         {"down": near(tcp_goodput(20), 4, 2), "up": near(tcp_goodput(20), 6, 2)}, rate=20),
    Case("http1-behind-proxy-env", "-p http1 --sizes 1048576 -d 3 --type download",
         {"down": near(BASE, 5, 1)}, env={"HTTP_PROXY": "http://127.0.0.1:1", "http_proxy": "http://127.0.0.1:1"}),
    Case("quic", "-p quic --sizes 65536 -d 7", {"down": near(BASE, 6, 1), "up": near(BASE, 6, 1)}),
    # BDP is 3.75 MB. quinn's stock 1.25 MB stream window caps this at ~100 Mbps.
    Case("quic-high-bdp", "-p quic --sizes 65536 -d 10 --warmup 4",
         {"down": (220, 300), "up": (220, 300)}, rate=300, delay=50, limit=8000),
    Case("http3-high-bdp", "-p http3 --sizes 104857600 -d 10 --warmup 4 --type download",
         {"down": (200, 300)}, rate=300, delay=50, limit=8000),
    # The default route has 100 Mbit; --interface must take the 20 Mbit one instead.
    *(Case(f"interface-{proto}", f"-p {proto} --interface alt0 -d 6 {args}",
           {"down": near(best, 7, 2), "up": near(best, 8, 2)}, alt_rate=20)
      for proto, args, best in (("tcp", "--sizes 65536", tcp_goodput(20)),
                                ("udp", "--sizes 1200 --target-rate-mbps 40", udp_goodput(20)),
                                ("http1", "--sizes 1048576 -c 2", tcp_goodput(20)),
                                ("http3", "--sizes 1048576 -c 2", tcp_goodput(20)))),
    Case("rtt-tcp", "-p tcp --type latency -d 4", {"rtt": (40, 42)}, delay=20),
    Case("rtt-udp", "-p udp --type latency -d 4", {"rtt": (40, 42)}, delay=20),
    Case("rtt-quic", "-p quic --type latency -d 4", {"rtt": (40, 42.5)}, delay=20),
    Case("udp-paced", "-p udp --sizes 1200 --target-rate-mbps 50 -d 5",
         {"down": near(50, 3, 2), "up": near(50, 3, 2), "down_loss": (0, 0.1), "up_loss": (0, 0.1)}),
    # ~21k packets per direction: one sigma of the observed loss is 0.07 points.
    Case("udp-loss", "-p udp --sizes 1200 --target-rate-mbps 20 -d 10",
         {"down_loss": (0.7, 1.3), "up_loss": (0.7, 1.3)}, loss=1),
    # Offer twice what fits: the answer is what arrives, not what was sent.
    Case("udp-overload", "-p udp --sizes 1200 --target-rate-mbps 200 -d 6",
         {"down": near(udp_goodput(100), 3, 2), "up": near(udp_goodput(100), 3, 2),
          "down_loss": (48, 58), "up_loss": (48, 58)}),
    # 1400 B payload is a 1452 B packet: it fits Ethernet but not the tunnel.
    Case("udp-too-big-for-tunnel", "-p udp --sizes 1400 --target-rate-mbps 20 -d 3",
         {"error": "MTU"}, mtu=1420),
]


def run(*cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, capture_output=True, text=True, **kw)


class Link:
    """client -- router -- server, shaped on both router egresses."""

    def __init__(self, idx, case):
        self.ns = {role: f"sc{os.getpid()}x{idx}{role}" for role in "crs"}
        self.case = case

    def sh(self, role, cmd, **kw):
        return run("ip", "netns", "exec", self.ns[role], *cmd.split(), **kw)

    def __enter__(self):
        c, ns = self.case, self.ns
        for name in ns.values():
            run("ip", "netns", "add", name)
        for role, net in (("c", "10.77.1"), ("s", "10.77.2")):
            run("ip", "link", "add", "e0", "netns", ns[role], "type", "veth",
                "peer", "name", f"to{role}", "netns", ns["r"])
            for where, dev, addr in ((role, "e0", 2), ("r", f"to{role}", 1)):
                self.sh(where, f"ip addr add {net}.{addr}/24 dev {dev}")
                # One packet per skb past the endpoint, so netem drops and
                # delays packets rather than 64 KB offload bundles.
                self.sh(where, f"ip link set {dev} mtu {c.mtu} gso_max_segs 1 up")
            self.sh(role, "ip link set lo up")
            self.sh(role, f"ip route add default via {net}.1")
            spec = f"tc qdisc add dev to{role} root netem limit {c.limit} rate {c.rate}mbit"
            if c.delay:
                spec += f" delay {c.delay}ms"
            if c.loss:
                spec += f" loss {c.loss}%"
            self.sh("r", spec)
        self.sh("r", "sysctl -qw net.ipv4.ip_forward=1")
        if c.alt_rate:
            run("ip", "link", "add", "alt0", "netns", ns["c"], "type", "veth",
                "peer", "name", "toalt", "netns", ns["r"])
            for where, dev, addr in (("c", "alt0", 2), ("r", "toalt", 1)):
                self.sh(where, f"ip addr add 10.77.3.{addr}/24 dev {dev}")
                self.sh(where, f"ip link set {dev} mtu {c.mtu} gso_max_segs 1 up")
                self.sh(where, f"tc qdisc add dev {dev} root netem limit {c.limit} rate {c.alt_rate}mbit")
            self.sh("c", "ip route add default via 10.77.3.1 dev alt0 metric 500")
        return self

    def __exit__(self, *_):
        for name in self.ns.values():
            run("ip", "netns", "del", name, check=False)


UNITS = {"": 1e-6, "k": 1e-3, "M": 1, "G": 1e3}


def parse(text):
    """Pull the headline numbers out of a printed report."""
    out, direction = {}, None
    for line in text.splitlines():
        if re.search(r"\bDownload\b.*:\s*$", line):
            direction = "down"
        elif re.search(r"\bUpload\b.*:\s*$", line):
            direction = "up"
        if m := re.search(r"Average Throughput: ([\d.]+) (k|M|G)?bit", line):
            out[direction] = float(m[1]) * UNITS[m[2] or ""]
        elif m := re.search(r"Lost: .*\(([\d.]+)%\)", line):
            out[f"{direction}_loss"] = float(m[1])
        elif m := re.search(r"(?:Median|p50)[^:]*: ([\d.]+) ?ms", line):
            out.setdefault("rtt", float(m[1]))
    return out


def iperf_reference(link, streams):
    """(down, up) medians from iperf3 on the same link, or None without it."""
    if not shutil.which("iperf3"):
        return None
    srv = subprocess.Popen(["ip", "netns", "exec", link.ns["s"], "iperf3", "-s"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        time.sleep(0.5)
        result = []
        for flag in ("-R", ""):
            r = link.sh("c", f"iperf3 -J -c {SERVER} -P {streams} -t 6 -O 1 {flag}", check=False)
            result.append(json.loads(r.stdout)["end"]["sum_received"]["bits_per_second"] / 1e6)
        return result
    finally:
        srv.kill()
        srv.wait()


def run_case(idx, case, binary):
    with Link(idx, case) as link:
        env = dict(os.environ, NO_COLOR="1", **case.env)
        srv = subprocess.Popen(["ip", "netns", "exec", link.ns["s"], binary, "-q", "server", "--all"],
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            for _ in range(50):
                if ":9000 " in link.sh("s", "ss -Hltn").stdout:
                    break
                time.sleep(0.1)
            try:
                r = link.sh("c", f"{binary} --color never client -s {SERVER} {case.args}",
                            check=False, env=env, timeout=90)
                text, code = r.stdout + r.stderr, r.returncode
            except subprocess.TimeoutExpired:
                text, code = "timed out after 90 s", 124
        finally:
            srv.kill()
            srv.wait()
        got = parse(text)
        rows = []
        for metric, want in case.expect.items():
            if metric == "error":
                ok = code != 0 and want in text
                rows.append((case.name, "error", f"mentions {want}", "yes" if ok else f"exit {code}, {got}", ok))
                continue
            value = got.get(metric)
            ok = value is not None and want[0] <= value <= want[1]
            shown = "missing" if value is None else f"{value:.2f}"
            rows.append((case.name, metric, f"{want[0]:.1f} - {want[1]:.1f}", shown, ok))
        streams = int((re.search(r"-c (\d+)", case.args) or [0, 1])[1])
        if case.iperf and (ref := iperf_reference(link, streams)):
            for metric, value in zip(("down", "up"), ref):
                if metric not in case.expect:
                    continue
                ok = metric in got and abs(got[metric] - value) <= 0.05 * value
                rows.append((case.name, f"{metric} vs iperf3", f"{value:.2f} +/-5%", f"{got.get(metric, 0):.2f}", ok))
        return rows, text


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", default="target/release/speed-cli")
    ap.add_argument("--report-only", action="store_true", help="print results but always exit 0")
    ap.add_argument("--jobs", type=int, default=6)
    ap.add_argument("--show-output", action="store_true", help="print the client output of failed cases")
    ap.add_argument("cases", nargs="*", help="case names to run (default: all)")
    opts = ap.parse_args()
    binary = os.path.abspath(opts.bin)
    known = {c.name for c in CASES}
    if unknown := set(opts.cases) - known:
        ap.error(f"unknown case(s) {sorted(unknown)}; choose from {sorted(known)}")
    chosen = [c for c in CASES if not opts.cases or c.name in opts.cases]

    started, failed = time.monotonic(), 0
    print(f"{'case':<24}{'metric':<18}{'expected':<20}{'measured':<24}")
    with concurrent.futures.ThreadPoolExecutor(opts.jobs) as pool:
        futures = [pool.submit(run_case, i, c, binary) for i, c in enumerate(chosen)]
        for future in futures:
            rows, text = future.result()
            for name, metric, want, got, ok in rows:
                print(f"{name:<24}{metric:<18}{want:<20}{got:<24}{'ok' if ok else 'FAIL'}", flush=True)
            bad = sum(not row[-1] for row in rows)
            failed += bad
            if bad and opts.show_output:
                print(text)
    print(f"\n{failed} failed, {time.monotonic() - started:.0f} s")
    return 0 if opts.report_only or not failed else 1


if __name__ == "__main__":
    sys.exit(main())

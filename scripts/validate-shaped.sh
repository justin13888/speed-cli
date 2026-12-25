#!/usr/bin/env bash
# Run scripts/validate_shaped.py with the privileges it needs: directly when
# already root (CI, via sudo), otherwise inside throwaway user, network and
# mount namespaces, so nothing on the host is touched and no sudo is needed.
#
# Needs iproute2 with `tc` (Fedora: iproute-tc) and the sch_netem kernel module.
# iperf3 is optional and adds a cross-check. See docs/VALIDATION.md.
set -euo pipefail
cd "$(dirname "$0")/.."

for tool in ip tc ss python3; do
  command -v "$tool" >/dev/null || { echo "error: '$tool' is required" >&2; exit 1; }
done

if [ "$(id -u)" -eq 0 ]; then
  exec python3 scripts/validate_shaped.py "$@"
fi
# `ip netns` keeps its handles in /run/netns; give it a private /run.
exec unshare --user --map-root-user --net --mount sh -c \
  'mount -t tmpfs tmpfs /run && exec python3 scripts/validate_shaped.py "$@"' sh "$@"

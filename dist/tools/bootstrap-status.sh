#!/usr/bin/env bash
# What the node is doing. Read-only, and it parses no logs.
#
# The first version of this grepped a hardcoded /tmp/boot3.log for "RC=0" and
# polled pgrep. That log went stale within the hour and this command then
# reported a superseded run's exit code as current. It now composes three real
# interfaces -- follower-up's state file, systemd, and the store itself --
# none of which can go stale independently of the thing they describe.
set -u
CONFIG=${1:-/data/solana/config.json}
BIN=/data/solana/bin/follower-up

echo "=== flow ==="
if [ -x "$BIN" ]; then
  "$BIN" "$CONFIG" --status | sed "s/^/  /"
else
  echo "  follower-up not installed at $BIN"
fi

echo
echo "=== services ==="
echo "  solana:          $(systemctl is-active solana || true) / $(systemctl is-enabled solana || true)"
echo "  fastboot timer:  $(systemctl is-active solana-fastboot.timer || true)"
if systemctl is-active --quiet solana; then
  echo "  --- the seam, from the validator's own log ---"
  grep -E "state-store source|generate_index:" /data/solana/log/validator.log 2>/dev/null \
    | tail -6 | sed "s/^/  /"
fi

echo
echo "=== disk and memory ==="
du -sh /data/solana/state-store 2>/dev/null | sed "s/^/  store  /"
du -sh /data/solana/extracted   2>/dev/null | sed "s/^/  extract /"
df -h /data/solana | tail -1 | sed "s/^/  /"
free -g | sed -n 2p | sed "s/^/  /"
echo "  neighbours: erigon $(pgrep -c erigon || true), tron-java $(pgrep -c java || true)"

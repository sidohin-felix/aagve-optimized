#!/usr/bin/env bash
# Captures the ZMQ transfer stream to a file, live and bounded.
#
# Writes straight to the file rather than through `head -c`: head buffers, so
# the first version left the file empty and was useless for watching a stream
# that had not started yet. The size bound is enforced by the loop instead.
#
# Bounded on purpose: once this node replays mainnet, SOL plus USDC plus USDT
# transfers are hundreds of messages a second, and an uncapped capture on a box
# that also runs two other chains is a slow disk leak.
#
# A ZMQ SUB socket reconnects on its own, so this survives the validator
# restarting without any supervision.
set -u
BIN=${BIN:-/data/solana/bin/zmq-xfer-sub}
CONFIG=${CONFIG:-/data/solana/config.json}
OUT=${OUT:-/data/solana/log/zmq-stream.log}
LIMIT=${LIMIT:-$((100 * 1024 * 1024))}

stdbuf -oL "$BIN" "$CONFIG" > "$OUT" 2>&1 &
SUB=$!

# Reap the subscriber if the capture grows past the cap. Checked every 10s,
# which is frequent enough that the overshoot is irrelevant.
while kill -0 "$SUB" 2>/dev/null; do
  sz=$(stat -c%s "$OUT" 2>/dev/null || echo 0)
  if [ "$sz" -gt "$LIMIT" ]; then
    echo "--- capture reached $LIMIT bytes, stopping ---" >> "$OUT"
    kill "$SUB" 2>/dev/null
    break
  fi
  sleep 10
done
wait "$SUB" 2>/dev/null || true

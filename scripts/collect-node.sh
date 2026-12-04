#!/bin/bash
# Overnight data collection for the cache-temperature question.
#
# Runs ON the node, not from a laptop: every monitor driven from outside has
# died tonight (a kill loop that matched its own replacement, and `declare -A`
# on a bash 3.2 that failed silently). This one survives the session that
# started it.
#
# What it is for: if replay rate tracks ARC hit rate, the 400 ms budget story
# holds and the fix is to warm the cache. If the rate climbs while the hit rate
# does not, it does not hold. Raw ARC counters are logged rather than a
# computed rate, so the deltas can be taken any way later.
#
# CSV, one row per sample. Everything bounded: no read touches more than 40 MB
# of an 8.7 GB log, and nothing uses `pgrep -f`, which matches this script.
set -u
OUT=${OUT:-/data/solana/log/collect.csv}
PIDF=/run/collect-node.pid
INTERVAL=${INTERVAL:-60}
LOG=/data/solana/log/validator.log
W=40000000

echo $$ > "$PIDF"

if [ ! -s "$OUT" ]; then
  echo "ts,phase,root,frozen,cluster,checkpoint,arc_size_b,arc_hits,arc_misses,mem_avail_kb,swap_free_kb,val_rss_kb,skips,stale,lost,idxfull,replaystage" > "$OUT"
fi

num() { awk -v k="$1" '$1==k{print $3; f=1} END{if(!f)print 0}' /proc/spl/kstat/zfs/arcstats 2>/dev/null; }
mem() { awk -v k="$1:" '$1==k{print $2; f=1} END{if(!f)print 0}' /proc/meminfo 2>/dev/null; }

while :; do
  TS=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  PHASE=$(sed -n 's/^phase=//p' /data/solana/state-store/follower-up.state 2>/dev/null)
  [ -n "$PHASE" ] || PHASE=none
  if pgrep -x follower-up >/dev/null 2>&1; then PHASE="bootstrapping"; fi

  TAIL=$(tail -c $W "$LOG" 2>/dev/null)
  ROOT=$(printf '%s' "$TAIL" | grep -aoE 'new root [0-9]+' | tail -1 | grep -oE '[0-9]+')
  FROZEN=$(printf '%s' "$TAIL" | grep -aoE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+')
  SKIPS=$(printf '%s' "$TAIL" | grep -ac 'Voting skip')
  STALE=$(printf '%s' "$TAIL" | grep -ac 'got stale, returning scheduler')
  LOST=$(printf '%s' "$TAIL" | grep -ac 'lost a write')
  IDX=$(printf '%s' "$TAIL" | grep -ac 'index full at slot')
  RS=$(printf '%s' "$TAIL" | grep -ac 'ReplayStage has started')

  CL=$(curl -s -m 8 -X POST -H 'Content-Type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"getSlot"}' \
    https://api.mainnet-beta.solana.com 2>/dev/null | grep -oE '[0-9]{9}')
  CP=$(/data/solana/bin/store-meta --store /data/solana/state-store 2>/dev/null \
    | awk '/checkpoint_slot/{if ($2 ~ /^[0-9]+$/) print $2}')

  VPID=$(pgrep -x agave-validator | head -1)
  RSS=0
  [ -n "$VPID" ] && RSS=$(awk '/VmRSS/{print $2}' /proc/"$VPID"/status 2>/dev/null)

  printf '%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s\n' \
    "$TS" "$PHASE" "${ROOT:-}" "${FROZEN:-}" "${CL:-}" "${CP:-}" \
    "$(num size)" "$(num demand_data_hits)" "$(num demand_data_misses)" \
    "$(mem MemAvailable)" "$(mem SwapFree)" "${RSS:-0}" \
    "${SKIPS:-0}" "${STALE:-0}" "${LOST:-0}" "${IDX:-0}" "${RS:-0}" >> "$OUT"

  sleep "$INTERVAL"
done

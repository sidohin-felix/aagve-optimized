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

# Event columns are PER-INTERVAL counts, not run totals, and that is deliberate.
# The log is append-only across restarts and the newest `Starting validator
# with` line sits 585-733 MB from the end, so no affordable tail window
# contains it: there is no cheap anchor for "this run". A 40 MB tail of
# blockchain3's log still holds the refusal that killed it at 23:25, and
# counting it every minute would report a dead run's death forever -- the same
# mistake as reading a five-day-old `hash matches` as current. Comparing each
# line's own timestamp against the previous sample's instead needs no anchor:
# a row's value is what happened in that minute, and the column sums to the
# run total. Levels (the settle figures) carry their timestamp instead, so a
# stale one is visible rather than silently wrong.
SINCE=$(date -u +%Y-%m-%dT%H:%M:%S)

# Lines of $TAIL matching $1 whose own timestamp is newer than $SINCE.
since_count() {
  printf '%s' "$NEWT" | grep -ac "$1" || true
}

if [ ! -s "$OUT" ]; then
  echo "ts,phase,root,frozen,cluster,checkpoint,arc_size_b,arc_hits,arc_misses,arc_c_max,mem_avail_kb,swap_free_kb,pswpin,pswpout,val_rss_kb,val_swap_kb,excess_roots,skips,stale,lost,idxfull,replaystage,refuse,absstop,settle_ts,settle_slot,settle_recs,settle_secs" > "$OUT"
fi

num() { awk -v k="$1" '$1==k{print $3; f=1} END{if(!f)print 0}' /proc/spl/kstat/zfs/arcstats 2>/dev/null; }
mem() { awk -v k="$1:" '$1==k{print $2; f=1} END{if(!f)print 0}' /proc/meminfo 2>/dev/null; }

while :; do
  TS=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  TS_PLAIN=${TS%Z}
  PHASE=$(sed -n 's/^phase=//p' /data/solana/state-store/follower-up.state 2>/dev/null)
  [ -n "$PHASE" ] || PHASE=none
  if pgrep -x follower-up >/dev/null 2>&1; then PHASE="bootstrapping"; fi

  TAIL=$(tail -c $W "$LOG" 2>/dev/null)

  # Progress levels are read from THIS interval only, and are blank when the
  # interval has none. Taking the last match in the whole window instead makes
  # a level that has stopped being written look current forever: a node
  # catching up from the blockstore logs no `new root` line at all -- just
  # `bank frozen` and set_root datapoints -- so blockchain3 was freezing 8
  # slots/s at 01:01 while the newest `new root` in its log belonged to the run
  # that died at 23:25. A blank says "not written this minute", which is the
  # truth and is what makes `frozen` the column to trust during catch-up.
  NEWT=$(printf '%s' "$TAIL" | awk -v t="$SINCE" 'substr($0,2,19) > t')
  ROOT=$(printf '%s' "$NEWT" | grep -aoE 'new root [0-9]+' | tail -1 | grep -oE '[0-9]+')
  FROZEN=$(printf '%s' "$NEWT" | grep -aoE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+')
  SKIPS=$(since_count 'Voting skip')
  STALE=$(since_count 'got stale, returning scheduler')
  LOST=$(since_count 'lost a write')
  IDX=$(since_count 'index full at slot')
  RS=$(since_count 'ReplayStage has started')

  # The settle-overrun death (docs/a-slow-settle-kills-the-node.md). REFUSE is
  # the warning that killed blockchain3 on 2026-12-04 and ABSSTOP is ABS acting
  # on it; both were unwatched because neither had ever fired. The three settle
  # fields are the terms of the inequality that decides it: a settle whose
  # duration times the replay rate exceeds the 3000-slot snapshot interval is
  # a dead node, so the duration is the number to watch climb.
  REFUSE=$(since_count 'refusing to commit a checkpoint')
  ABSSTOP=$(since_count 'Stopping AccountsBackgroundService')
  SET=$(printf '%s' "$TAIL" \
    | grep -aE 'flushed [0-9]+ records through slot [0-9]+ in [0-9.]+s' | tail -1)
  STS=$(printf '%s' "$SET" | cut -c2-20)
  SET=$(printf '%s' "$SET" | grep -oE 'flushed [0-9]+ records through slot [0-9]+ in [0-9.]+s')
  SSLOT=$(printf '%s' "$SET" | grep -oE 'slot [0-9]+' | grep -oE '[0-9]+')
  SRECS=$(printf '%s' "$SET" | grep -oE 'flushed [0-9]+' | grep -oE '[0-9]+')
  SSECS=$(printf '%s' "$SET" | grep -oE 'in [0-9.]+s' | grep -oE '[0-9.]+')

  CL=$(curl -s -m 8 -X POST -H 'Content-Type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"getSlot"}' \
    https://api.mainnet-beta.solana.com 2>/dev/null | grep -oE '[0-9]{9}')
  CP=$(/data/solana/bin/store-meta --store /data/solana/state-store 2>/dev/null \
    | awk '/checkpoint_slot/{if ($2 ~ /^[0-9]+$/) print $2}')

  VPID=$(pgrep -x agave-validator | head -1)
  RSS=0; VSWAP=0
  if [ -n "$VPID" ]; then
    RSS=$(awk '/VmRSS/{print $2}' /proc/"$VPID"/status 2>/dev/null)
    VSWAP=$(awk '/VmSwap/{print $2}' /proc/"$VPID"/status 2>/dev/null)
  fi

  # Anon forensics: name the mapping, once it is worth naming.
  #
  # On 2026-12-05 blockchain2's validator grew to ~81 GB of anonymous memory
  # (RssAnon 8.9 + VmSwap 72.2) and replay collapsed from 4.67 slot/s to 1.26,
  # below the cluster rate, so the gap could only grow. Two candidates were
  # measured and cleared -- Agave's accounts cache at 0.74 GB over 83 slots,
  # and RocksDB at 1.23 GB summed over all 23 column families -- and then the
  # restart that the node needed took the evidence with it. A fresh process
  # reads Anonymous 2.7 GB and Swap 0.0, and there is nothing left to dissect.
  #
  # The mistake that made it unnameable was ranking mappings by `Anonymous:`,
  # which counts RESIDENT anon. With 89% of it swapped out the guilty mapping
  # looked nearly empty; the top three came to 6.8 GB of 81. `Swap:` per
  # mapping is the measure that finds it.
  #
  # Gated rather than continuous, for two reasons. Reading `smaps` walks the
  # page tables of a process whose VmSize is 2,252 GB and takes mmap_lock for
  # read while it does, so doing it every minute would be a self-inflicted
  # stall on the thing being measured. And it is only interesting above the
  # normal range: VmSwap sawtooths between 5 and 13 GB in healthy operation
  # and the runaway became monotonic around 16 GB, so 20 GB is clear of normal
  # and far below the 72 GB where the node was already unusable.
  SMAPS_TRIGGER_GB=${SMAPS_TRIGGER_GB:-20}
  SMAPS_EVERY=${SMAPS_EVERY:-900}
  SMAPS_DIR=${SMAPS_DIR:-/data/solana/log}
  STAMP=/run/collect-node.smaps-stamp
  if [ -n "${VPID:-}" ] && [ "${VSWAP:-0}" -gt $((SMAPS_TRIGGER_GB * 1048576)) ]; then
    LAST=$(cat "$STAMP" 2>/dev/null || echo 0)
    NOW_S=$(date +%s)
    if [ $((NOW_S - LAST)) -ge "$SMAPS_EVERY" ]; then
      echo "$NOW_S" > "$STAMP"
      F="$SMAPS_DIR/smaps-$(date -u +%Y%m%dT%H%M%SZ).txt"
      {
        echo "# pid $VPID  VmSwap $((VSWAP / 1048576)) GB  RSS $((RSS / 1048576)) GB"
        echo "# ranked by Swap per mapping, which is the measure that finds a"
        echo "# mapping whose pages have all been evicted."
        awk '/^VmRSS|^RssAnon|^RssFile|^RssShmem|^VmSwap|^VmPTE|^VmSize/' \
          /proc/"$VPID"/status 2>/dev/null
        echo "--- top mappings by swap ---"
        awk '
          /^[0-9a-f]+-[0-9a-f]+ /{perm=$2; path=(NF<6 ? "[anon]" : $6); sz=0}
          /^Size:/{sz=$2}
          /^Swap:/{if ($2>0) printf "%12d %12d %s %s\n", $2, sz, perm, path}
        ' /proc/"$VPID"/smaps 2>/dev/null \
          | sort -rn | head -40 \
          | awk '{printf "  swap %8.2f GB  size %8.2f GB  %s %s\n", $1/1048576, $2/1048576, $3, $4}'
        echo "--- totals ---"
        awk '
          /^[0-9a-f]+-[0-9a-f]+ /{isanon=(NF<6)}
          /^Swap:/{n++; s+=$2; if (isanon){an++; as+=$2}}
          END{printf "  %d mappings with swap, %.1f GB total; of those %d anonymous holding %.1f GB\n", n, s/1048576, an, as/1048576}
        ' /proc/"$VPID"/smaps 2>/dev/null
      } > "$F" 2>&1
      echo "collect-node: captured $F (VmSwap $((VSWAP / 1048576)) GB)" >&2
    fi
  fi

  # Swap RATE, not just free space, and the validator's own swapped-out size.
  #
  # This is the variable the settle-tail question actually needs. The ARC
  # hypothesis is dead: measured 2026-12-05, the demand-data hit rate is 98.8%
  # on blockchain3 and 98.5% on blockchain2, so ARC misses cannot be what makes
  # a settle take 618 s instead of 221 s. What does differ is anon thrash --
  # blockchain3 was reading 49 MB/s back OUT of swap while settling, against
  # 2.7 MB/s on blockchain2, and its lifetime pswpin is 66x higher (98.9 TiB
  # against 1.5 TiB). Free space cannot see that: a box can sit at a steady
  # SwapFree while moving 50 MB/s in both directions.
  #
  # Cumulative page counts, like the ARC counters, so the deltas can be taken
  # any way later. 4 KiB pages.
  PSWPIN=$(awk '/^pswpin/{print $2}' /proc/vmstat 2>/dev/null)
  PSWPOUT=$(awk '/^pswpout/{print $2}' /proc/vmstat 2>/dev/null)
  CMAX=$(awk '/^c_max/{print $3}' /proc/spl/kstat/zfs/arcstats 2>/dev/null)

  # 0050's proof. Non-zero means Agave flushed rooted slots PAST the snapshot
  # root, which is what the patch exists to prevent; every fatal settle
  # refusal tonight had 624-857 of these and the 5,263 healthy flushes had none.
  EXCESS=$(printf '%s' "$NEWT" \
    | grep -aoE 'num_excess_roots_flushed=[0-9]+i' | grep -vc '=0i' || true)

  printf '%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s\n' \
    "$TS" "$PHASE" "${ROOT:-}" "${FROZEN:-}" "${CL:-}" "${CP:-}" \
    "$(num size)" "$(num demand_data_hits)" "$(num demand_data_misses)" \
    "${CMAX:-0}" "$(mem MemAvailable)" "$(mem SwapFree)" \
    "${PSWPIN:-0}" "${PSWPOUT:-0}" "${RSS:-0}" "${VSWAP:-0}" "${EXCESS:-0}" \
    "${SKIPS:-0}" "${STALE:-0}" "${LOST:-0}" "${IDX:-0}" "${RS:-0}" \
    "${REFUSE:-0}" "${ABSSTOP:-0}" "${STS:-}" "${SSLOT:-}" "${SRECS:-}" "${SSECS:-}" >> "$OUT"

  SINCE=$TS_PLAIN
  sleep "$INTERVAL"
done

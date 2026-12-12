#!/usr/bin/env bash
#
# arc.sh over hours instead of one interval, as a TSV you can read later.
#
# arc.sh answers "what is happening now", in one 120s sample. That is the wrong
# shape for the question ARC actually poses on these hosts, which is a slow
# tug-of-war: ARC fills, evicts the validator's heap to swap, replay suffers,
# memory pressure claws ARC back, and round again. A single sample lands
# somewhere in that cycle and tells you about the cycle, not the setting.
#
# Measured 2026-12-11, one host, one evening, the cap changed five times:
#
#   cap      ARC actual   demand-data   validator VmSwap   replay
#    8 GiB   1.5-8.6 G       94.8%        15.7-32.5 G      oscillating
#   12 GiB   12.3-12.9 G     95.8%           36.9 G        oscillating
#   16 GiB   16.80 G         96.1%           39.25 G       degrading
#   10 GiB   9.99 G          97.55%          26.6 G        unmeasured
#
# THE CAP IS A CEILING, NOT A FLOOR: at the 8 GiB cap ARC was found holding
# 1.50 GB, because the validator's heap had grown to 31.8 GB resident and
# evicted it. Three-minute A/Bs across those caps produced a NON-MONOTONIC hit
# rate -- 95.9%, 94.9%, 96.2% as the cache grew -- which is impossible and is
# the tell that the windows were measuring workload phase, not cache size.
# Hence this: one setting, left alone, for hours.
#
# Usage:
#   ./arcwatch.sh                 # 2-minute rows to $OUT until killed
#   OUT=/path/f.tsv ./arcwatch.sh
#   EVERY=300 ./arcwatch.sh
#
# NOT /tmp by default. On 2026-12-12 a host rebooted and took an evening of
# rows with it, because /tmp is cleared on boot and the one thing this tool
# exists to survive is time.
set -u

OUT=${OUT:-/data/solana/log/arcwatch.tsv}
EVERY=${EVERY:-120}
A=/proc/spl/kstat/zfs/arcstats
VLOG=${VLOG:-/data/solana/log/validator.log}
CSV=${CSV:-/data/solana/log/collect.csv}

rd() { awk -v k="$1" '$1==k{print $3; exit}' "$A"; }
vm() { awk -v k="$1" '$1==k{print $2; exit}' /proc/vmstat; }
slot() {
  curl -s -m 5 http://127.0.0.1:8899 -X POST -H 'Content-Type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"getSlot","params":[{"commitment":"processed"}]}' \
    | grep -o '[0-9]\{9\}'
}
tip() { awk -F, 'END{print $5}' "$CSV" 2>/dev/null; }

if [ ! -s "$OUT" ]; then
  printf 'ts\tarc_gb\tcap_gb\tdd_hit\tswapin_mb\tswapout_mb\trss_gb\tvswap_gb\tavail_gb\tgap\treplay\n' \
    > "$OUT" || { echo "cannot write $OUT -- set OUT= to a writable path" >&2; exit 1; }
fi

while :; do
  PID=$(pgrep -f 'bin/agave-validator' | head -1)
  dh0=$(rd demand_data_hits); dm0=$(rd demand_data_misses)
  pi0=$(vm pswpin); po0=$(vm pswpout); s0=$(slot)
  sleep "$EVERY"
  dh1=$(rd demand_data_hits); dm1=$(rd demand_data_misses)
  pi1=$(vm pswpin); po1=$(vm pswpout); s1=$(slot)
  arc=$(rd size); cap=$(rd c_max)
  rss=$(awk '/^VmRSS/{print $2}' "/proc/${PID:-0}/status" 2>/dev/null)
  vsw=$(awk '/^VmSwap/{print $2}' "/proc/${PID:-0}/status" 2>/dev/null)
  av=$(awk '/^MemAvailable/{print $2}' /proc/meminfo)
  awk -v every="$EVERY" -v arc="$arc" -v cap="$cap" \
      -v dh="$((dh1-dh0))" -v dm="$((dm1-dm0))" \
      -v pin="$((pi1-pi0))" -v pout="$((po1-po0))" \
      -v rss="${rss:-0}" -v vsw="${vsw:-0}" -v av="${av:-0}" \
      -v s0="${s0:-0}" -v s1="${s1:-0}" -v tip="$(tip)" \
      'BEGIN{
         ddh = (dh+dm > 0) ? sprintf("%.2f", 100*dh/(dh+dm)) : "-";
         gap = (tip > 0 && s1 > 0) ? tip - s1 : "-";
         rep = (s0 > 0 && s1 >= s0) ? sprintf("%.2f", (s1-s0)/every) : "-";
         printf "%s\t%.2f\t%.2f\t%s\t%.0f\t%.0f\t%.1f\t%.1f\t%.1f\t%s\t%s\n",
                strftime("%H:%M:%S", systime(), 1), arc/1e9, cap/1e9, ddh,
                pin*4096/every/1e6, pout*4096/every/1e6,
                rss/1e6, vsw/1e6, av/1e6, gap, rep }' >> "$OUT"
done

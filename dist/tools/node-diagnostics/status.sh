#!/usr/bin/env bash
# One status report. A file rather than an inlined ssh string, because `&&`
# inside awk inside a quoted ssh argument has broken three reports today and
# each time it failed silently enough to look like missing data.
set -u
L=/data/solana/log/validator.log
# Only this run: the log is append-only across restarts and a window that
# reaches back past one has produced nonsense twice.
RUN_START=$(systemctl show solana -p ActiveEnterTimestampMonotonic --value)
SINCE=$(systemctl show solana -p ActiveEnterTimestamp --value | sed -E 's/^[A-Za-z]+ //')
echo "=== $(date -u '+%F %H:%M:%S UTC') | service $(systemctl is-active solana) since $SINCE ==="

echo "--- sampler ---"
sudo -n cat /data/solana/log/sampler.tsv 2>/dev/null | column -t

echo "--- replay rate, this run ---"
sudo -n grep -h 'bank frozen: ' "$L" \
 | sed -nE 's/^\[([0-9]{4}-[0-9]{2}-[0-9]{2})T([0-9]{2}):([0-9]{2}):([0-9.]+)Z.*bank frozen: ([0-9]+).*/\1 \2 \3 \4 \5/p' \
 | awk -v today="$(date -u +%F)" '
     $1 != today { next }
     { s = $2*3600 + $3*60 + $4
       if (n > 0 && (s < a[n-1] || $5 < v[n-1])) next    # restart or fork, skip
       a[n] = s; v[n] = $5; n++ }
     END {
       if (n < 2) { print "  not enough samples"; exit }
       split("180 300 600 1800", w, " ")
       for (i = 1; i <= 4; i++) {
         t = w[i] + 0; tgt = a[n-1] - t; j = -1
         for (k = 0; k < n; k++) if (a[k] <= tgt) j = k
         if (j >= 0 && a[n-1] > a[j])
           printf "  last %4ds: %6.2f slots/s   net %+6.2f\n", t,
                  (v[n-1]-v[j])/(a[n-1]-a[j]), (v[n-1]-v[j])/(a[n-1]-a[j]) - 4.66
       }
     }'

FR=$(sudo -n tail -n 40000 "$L" | grep -oE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+')
TIP=$(sudo -n tail -n 20000 "$L" | grep -oE 'retransmit-first-shred slot=[0-9]+' | grep -oE '[0-9]+' | sort -n | tail -1)
echo "  frozen=$FR  tip=$TIP  gap=$((TIP-FR))"

echo "--- settles, last 5 of this run ---"
sudo -n grep 'state-store source: flushed' "$L" \
 | grep "^\[$(date -u +%F)" | tail -5 \
 | sed -E 's/^\[[0-9-]+T([0-9:]+).*flushed ([0-9]+) records.* in ([0-9.]+)s \(([0-9.]+) us.*/  \1  \2 recs  \3s  \4 us\/rec/'

echo "--- faults ---"
printf '  overlaps=%s  lost(today)=%s  index_grown=%s  prefetch_failed=%s\n' \
  "$(sudo -n grep -c 'arrived while' "$L")" \
  "$(sudo -n grep 'lost a write' "$L" | grep -c "^\[$(date -u +%F)")" \
  "$(sudo -n grep -c 'grew to' "$L")" \
  "$(sudo -n grep -c 'could not open a read' "$L")"

echo "--- is the RAM tier being bounded, or just growing? ---"
printf '  bound_residency fired=%s   evictions logged=%s\n' \
  "$(sudo -n grep -c 'bounded the RAM tier' "$L")" \
  "$(sudo -n grep -c 'evicting' "$L")"
printf '  ACTIVE_ACCOUNTS=%s  (eviction threshold is 75%% of it)\n' \
  "$(grep -oE 'ACTIVE_ACCOUNTS=[0-9]+' /data/solana/state-store.env | cut -d= -f2)"

echo "--- memory ---"
P=$(pgrep -x agave-validator | head -1)
sudo -n awk '/^VmRSS|^VmSwap/{printf "  agave %-8s %.2f GB\n", $1, $2/1048576}' /proc/"$P"/status
awk '/^size /{printf "  arc        %.2f GB\n", $3/1073741824}' /proc/spl/kstat/zfs/arcstats
free -g | awk '/^Mem:/{printf "  mem avail  %s GB", $7} /^Swap:/{printf "   swap free %s GB\n", $4}'

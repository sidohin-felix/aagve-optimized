set -u
L=/data/solana/log/validator.log
echo "=== device behaviour DURING a settle: saturated, or waiting? ==="
n1=$(sudo -n grep -c 'state-store source: flushed' "$L")
echo "waiting for a settle to start..."
for i in $(seq 1 120); do
  if sudo -n tail -n 300 "$L" | grep -q 'settled through'; then :; fi
  # a settle is running when the newest 'flushed' count is unchanged but the
  # store's bg thread is busy; simplest reliable trigger: sample until the
  # flushed count increments, then the window just before it was the settle.
  n=$(sudo -n grep -c 'state-store source: flushed' "$L")
  if [ "$n" -gt "$n1" ]; then echo "settle completed; sampling the next one"; n1=$n; break; fi
  sleep 5
done
# now a fresh settle should begin within the interval; sample continuously
echo "--- iostat through the next settle (5s buckets) ---"
iostat -x 5 14 2>/dev/null | awk '/nvme2n1/{printf "  r/s %6.0f  w/s %6.0f  rMB/s %5.0f  wMB/s %5.0f  aqu %5.2f  r_await %5.2f  util %5.1f%%\n", $2, $8, $3/1024, $9/1024, $(NF-1), $6, $NF}'
echo "--- what the pool can do, for reference (measured earlier) ---"
echo "    140,000 IOPS at queue depth 32;  8,477 at queue depth 1"
echo "--- the settle that just ran ---"
sudo -n grep 'state-store source: flushed' "$L" | tail -1 | sed -E 's/.*flushed ([0-9]+) records.* in ([0-9.]+)s \(([0-9.]+) us.*/  \1 records, \2s, \3 us\/record/'

set -u
L=/data/solana/log/validator.log
n1=$(sudo wc -l < $L); sleep 100; n2=$(sudo wc -l < $L)
sudo tail -n $((n2-n1+300)) $L > /tmp/g.log
echo "=== $(date -u +%H:%M:%S) ==="
echo "--- time between consecutive frozen banks (ms) ---"
grep -oE '^\[2026-12-03T[0-9:.]+Z INFO  solana_runtime::bank\] bank frozen: [0-9]+' /tmp/g.log \
 | sed -E 's/^.2026-12-03T([0-9]{2}):([0-9]{2}):([0-9.]+)Z.*bank frozen: ([0-9]+)/\1 \2 \3 \4/' \
 | awk '{t=$1*3600+$2*60+$3; s=$4; if(p){d=(t-p)*1000; ds=s-ps; printf "%.0f %d\n", d, ds} p=t; ps=s}' > /tmp/gaps.txt
awk '{d[n++]=$1; s+=$1; if($2>1) skip++} END{
  asort=0; n2=n
  printf "slots: %d   mean gap %.0f ms   (implies %.2f slots/s)\n", n, s/n, 1000/(s/n)
  printf "non-consecutive slot steps: %d\n", skip+0 }' /tmp/gaps.txt
sort -n /tmp/gaps.txt | awk '{a[n++]=$1} END{
  printf "  p10 %4d  p50 %4d  p90 %5d  p99 %6d  max %6d ms\n", a[int(n*0.1)], a[int(n*0.5)], a[int(n*0.9)], a[int(n*0.99)], a[n-1] }'
echo "  gaps over 1s:"
awk '$1>1000{c++; s+=$1} END{printf "    %d of them, %.1f s total\n", c+0, s/1000}' /tmp/gaps.txt
echo "  share of wall clock in gaps >500ms:"
awk '{tot+=$1} $1>500{big+=$1} END{printf "    %.0f%% (%.1fs of %.1fs)\n", 100*big/tot, big/1000, tot/1000}' /tmp/gaps.txt

echo "--- the ten longest gaps, and what the log says there ---"
sort -rn /tmp/gaps.txt | head -5 | awk '{print $1}'
echo "--- does the log complain about missing shreds / incomplete slots? ---"
grep -icE "incomplete|dead slot|missing|waiting for|not found in blockstore" /tmp/g.log
grep -oE "(dead slot|incomplete slot|slot [0-9]+ is not full)[^]]{0,60}" /tmp/g.log | head -3
echo "--- replay stage's own view ---"
grep -oE "datapoint: replay-loop-timing[^]]{0,400}" /tmp/g.log | tail -1
grep -oE "datapoint: replay_stage-[a-z_-]+[^]]{0,200}" /tmp/g.log | tail -3

set -u
L=/data/solana/log/validator.log
IF=$(ip route get 1.1.1.1 2>/dev/null | grep -oE 'dev [a-z0-9]+' | awk '{print $2}')
echo "=== $(date -u +%H:%M:%S UTC)  iface=$IF ==="

rx1=$(awk -v i="$IF:" '$1==i{print $2}' /proc/net/dev)
tx1=$(awk -v i="$IF:" '$1==i{print $10}' /proc/net/dev)
n1=$(sudo wc -l < $L)
t1=$(date +%s)
sleep 90
rx2=$(awk -v i="$IF:" '$1==i{print $2}' /proc/net/dev)
tx2=$(awk -v i="$IF:" '$1==i{print $10}' /proc/net/dev)
n2=$(sudo wc -l < $L)
t2=$(date +%s)
dt=$((t2-t1))

awk -v a="$rx1" -v b="$rx2" -v c="$tx1" -v d="$tx2" -v t="$dt" 'BEGIN{
  printf "NIC rx %.1f MB/s (%.0f Mbit/s)   tx %.1f MB/s (%.0f Mbit/s)\n",
    (b-a)/t/1048576, (b-a)*8/t/1e6, (d-c)/t/1048576, (d-c)*8/t/1e6 }'

# shred arrival over the same window, from the datapoints the window produced
sudo tail -n $((n2-n1+200)) $L > /tmp/win.log
echo "--- shred supply over ${dt}s ---"
for k in shred_fetch shred_fetch_repair; do
  awk -v k="$k" -v t="$dt" '
    $0 ~ ("datapoint: " k " ") {
      match($0, /shred_count=[0-9]+/); c=substr($0,RSTART+12,RLENGTH-12); s+=c; n++ }
    END{ if(n) printf "%-20s %9d shreds in %ds = %8.0f shreds/s  (%d datapoints)\n", k, s, t, s/t, n }' /tmp/win.log
done
echo "--- shreds per slot, recent replayed slots ---"
grep -oE 'replay-slot-stats slot=[0-9]+i.*total_shreds=[0-9]+' /tmp/win.log | grep -oE 'total_shreds=[0-9]+' | grep -oE '[0-9]+' | awk '{s+=$1;n++; if($1>mx)mx=$1} END{if(n) printf "mean %.0f shreds/slot over %d slots (max %d)\n", s/n, n, mx}'
echo "--- repair queue health ---"
grep -oE 'datapoint: repair_service-repair_[a-z_]+ [^]]*' /tmp/win.log | tail -2
grep -oE 'repair-service[^]]{0,160}' /tmp/win.log | tail -2
echo "--- is the blockstore ahead of replay? ---"
echo "replay head:   $(grep -oE 'bank frozen: [0-9]+' /tmp/win.log | tail -1)"
echo "shreds seen for slots up to: $(grep -oE 'retransmit-first-shred slot=[0-9]+' /tmp/win.log | grep -oE '[0-9]+' | sort -n | tail -1)"
echo "insert_shreds max slot:      $(grep -oE 'blockstore-insert-shreds[^]]*' /tmp/win.log | tail -1 | cut -c1-120)"

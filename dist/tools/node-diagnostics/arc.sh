set -u
A=/proc/spl/kstat/zfs/arcstats
rd() { awk -v k="$1" '$1==k{print $3}' $A; }
h1=$(rd demand_data_hits); m1=$(rd demand_data_misses); s1=$(rd size)
f1=$(awk '/^bank frozen: /{n=$3} END{print n}' /dev/null); 
L=/data/solana/log/validator.log
b1=$(sudo tail -n 40000 $L | grep -oE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+')
c1=$(sudo tail -n 20000 $L | grep -oE 'retransmit-first-shred slot=[0-9]+' | tail -1 | grep -oE '[0-9]+')
t1=$(date +%s)
sleep 120
h2=$(rd demand_data_hits); m2=$(rd demand_data_misses); s2=$(rd size)
b2=$(sudo tail -n 40000 $L | grep -oE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+')
c2=$(sudo tail -n 20000 $L | grep -oE 'retransmit-first-shred slot=[0-9]+' | tail -1 | grep -oE '[0-9]+')
t2=$(date +%s)
dt=$((t2-t1))
echo "interval: ${dt}s"
awk -v h="$((h2-h1))" -v m="$((m2-m1))" 'BEGIN{ if(h+m>0) printf "ARC demand-data THIS INTERVAL: hits=%d misses=%d hit=%.2f%%\n", h, m, 100*h/(h+m); else print "no demand-data IO"}'
awk -v a="$s1" -v b="$s2" 'BEGIN{printf "arc size: %.2fG -> %.2fG\n", a/1073741824, b/1073741824}'
echo "frozen: $b1 -> $b2  (+$((b2-b1)) in ${dt}s = $(awk -v d=$((b2-b1)) -v t=$dt 'BEGIN{printf "%.2f", d/t}') slots/s)"
echo "tip:    $c1 -> $c2  (+$((c2-c1)) in ${dt}s = $(awk -v d=$((c2-c1)) -v t=$dt 'BEGIN{printf "%.2f", d/t}') slots/s)"
echo "gap:    $((c1-b1)) -> $((c2-b2))"
echo "--- swap io over interval ---"
vmstat 60 2 | tail -1 | awk '{printf "si=%s KB/s  so=%s KB/s\n", $7, $8}'

set -u
L=/data/solana/log/validator.log
echo "=== MDBX write amplification: device bytes per record committed ==="
echo "page_size configured: $(grep -oE 'page_size=[0-9]+' /data/solana/state-store.env 2>/dev/null || echo '(default from StoreConfig)')"
zfs get -o name,property,value recordsize data/solana/state-store

n0=$(sudo -n grep -c 'state-session\|state-store source: flushed' "$L")
W1=$(awk '/nvme2n1 /{print $10}' /proc/diskstats)   # sectors written
R1=$(awk '/nvme2n1 /{print $6}'  /proc/diskstats)
echo "waiting for one settle to begin and end..."
for i in $(seq 1 90); do
  n=$(sudo -n grep -c 'state-store source: flushed' "$L")
  [ "$n" -gt "${n1:-$n}" ] && break
  n1=$n
  sleep 5
done
W2=$(awk '/nvme2n1 /{print $10}' /proc/diskstats)
R2=$(awk '/nvme2n1 /{print $6}'  /proc/diskstats)
LAST=$(sudo -n grep 'state-store source: flushed' "$L" | tail -1)
RECS=$(echo "$LAST" | grep -oE 'flushed [0-9]+' | grep -oE '[0-9]+')
BYTES=$(echo "$LAST" | grep -oE '[0-9]+ value bytes' | grep -oE '[0-9]+')
SECS=$(echo "$LAST" | sed -E 's/.* in ([0-9.]+)s .*/\1/')
awk -v w="$((W2-W1))" -v r="$((R2-R1))" -v recs="${RECS:-0}" -v vb="${BYTES:-0}" -v s="${SECS:-1}" 'BEGIN{
  wb = w*512; rb = r*512
  printf "  settle: %d records, %.1f MB of encoded values, %.1fs\n", recs, vb/1048576, s
  printf "  device: %.2f GB written, %.2f GB read during it\n", wb/1073741824, rb/1073741824
  if (recs>0) printf "  per record: %.1f KB written, %.1f KB read   (logical value %.0f bytes)\n", wb/recs/1024, rb/recs/1024, vb/recs
  if (vb>0)   printf "  WRITE AMPLIFICATION: %.1fx against the encoded values\n", wb/vb
  printf "  sustained: %.0f MB/s write, %.0f MB/s read over the settle\n", wb/s/1048576, rb/s/1048576
}'

set -u
SRC=/data/solana/ledger-old/rocksdb
# Three datasets, identical but for recordsize. primarycache=metadata so every
# data read must reach the device -- that is what makes amplification visible.
for r in 4K 8K 16K 32K; do
  sudo zfs destroy -r data/solana/rs$r 2>/dev/null
  sudo zfs create -o recordsize=$r -o primarycache=metadata -o compression=lz4 data/solana/rs$r
done
FILES=$(sudo ls -1 $SRC/*.sst 2>/dev/null | head -3)
echo "corpus: $(echo "$FILES" | wc -l) sst files"
for r in 4K 8K 16K 32K; do
  for f in $FILES; do sudo cp "$f" /data/solana/rs$r/; done
done
sync; sudo zpool sync data 2>/dev/null || true
echo
echo "=== space: what each recordsize costs ==="
zfs list -o name,recordsize,logicalused,used,compressratio data/solana/rs4K data/solana/rs8K data/solana/rs16K data/solana/rs32K
echo
echo "=== random 4 KiB reads, cold (primarycache=metadata) ==="
sudo python3 -I - <<'PY'
import os, random, time
N = 6000
BS = 4096
for rs in ("4K","8K","16K","32K"):
    d = f"/data/solana/rs{rs}"
    fs = [os.path.join(d,x) for x in sorted(os.listdir(d)) if x.endswith(".sst")]
    sizes = [os.path.getsize(f) for f in fs]
    random.seed(1234)                      # same offsets for every recordsize
    picks = [(random.randrange(len(fs)), None) for _ in range(N)]
    picks = [(i, random.randrange(0, (sizes[i]-BS)//BS)*BS) for i,_ in picks]
    handles = [os.open(f, os.O_RDONLY) for f in fs]
    t = time.perf_counter()
    for i, off in picks:
        os.pread(handles[i], BS, off)
    el = time.perf_counter() - t
    for h in handles: os.close(h)
    print(f"  recordsize {rs:>4}: {N} random {BS}B reads in {el:7.3f}s "
          f"= {N/el:8.0f} IOPS, {el/N*1e6:7.1f} us/read")
PY
echo
echo "=== device read volume per read, same workload ==="
for rs in 4K 8K 16K 32K; do
  r1=$(awk '/nvme2n1 /{print $6}' /proc/diskstats)
  sudo python3 -I -c "
import os,random,time
d='/data/solana/rs$rs'
fs=[os.path.join(d,x) for x in sorted(os.listdir(d)) if x.endswith('.sst')]
sizes=[os.path.getsize(f) for f in fs]
random.seed(99)
h=[os.open(f,os.O_RDONLY) for f in fs]
for _ in range(3000):
    i=random.randrange(len(fs)); off=random.randrange(0,(sizes[i]-4096)//4096)*4096
    os.pread(h[i],4096,off)
"
  r2=$(awk '/nvme2n1 /{print $6}' /proc/diskstats)
  awk -v a="$r1" -v b="$r2" -v rs="$rs" 'BEGIN{printf "  recordsize %4s: %8.0f KB read from device for 3000 x 4KB = %.1f KB per read (ideal 4.0)\n", rs, (b-a)/2, (b-a)/2/3000}'
done
echo
echo "=== cleanup ==="
for r in 4K 8K 16K 32K; do sudo zfs destroy -r data/solana/rs$r 2>/dev/null; done
echo done

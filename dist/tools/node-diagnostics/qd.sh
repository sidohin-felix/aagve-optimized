set -u
SRC=/data/solana/ledger-old/rocksdb
sudo zfs destroy -r data/solana/qd 2>/dev/null
sudo zfs create -o recordsize=16K -o primarycache=metadata -o compression=lz4 data/solana/qd
for f in $(sudo ls -1 $SRC/*.sst | head -4); do sudo cp "$f" /data/solana/qd/; done
sync
echo "=== does the device scale with queue depth? same bytes, more threads ==="
sudo python3 -I - <<'PY'
import os, random, time, threading
D="/data/solana/qd"; BS=4096; TOTAL=12000
fs=[os.path.join(D,x) for x in sorted(os.listdir(D)) if x.endswith(".sst")]
sizes=[os.path.getsize(f) for f in fs]
def run(nthreads):
    per = TOTAL//nthreads
    def worker(seed):
        random.seed(seed)
        h=[os.open(f,os.O_RDONLY) for f in fs]
        for _ in range(per):
            i=random.randrange(len(fs))
            off=random.randrange(0,(sizes[i]-BS)//BS)*BS
            os.pread(h[i],BS,off)
        for x in h: os.close(x)
    ts=[threading.Thread(target=worker,args=(1000+k,)) for k in range(nthreads)]
    t=time.perf_counter()
    for x in ts: x.start()
    for x in ts: x.join()
    return time.perf_counter()-t
base=None
for n in (1,2,4,8,16,32):
    el=run(n)
    iops=TOTAL/el
    if base is None: base=iops
    print(f"  {n:2d} thread(s): {iops:8.0f} IOPS  {el/ (TOTAL/n) *1e6:7.1f} us/read per thread  speedup {iops/base:5.2f}x")
PY
sudo zfs destroy -r data/solana/qd 2>/dev/null
echo cleaned

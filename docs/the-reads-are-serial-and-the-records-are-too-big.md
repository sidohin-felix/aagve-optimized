# The reads are serial and the records are too big

Written 3 December 2026, after `0034`/`0035` removed the settle stall and the
node still would not converge. The question that started it was narrow — is the
blockstore above the replay head sparse or contiguous? — and the answer turned
out to invalidate three successive diagnoses, including the one in the patch
notes written an hour earlier.

## The blockstore is contiguous, and replay is idle anyway

```
replay head                    476,869,193
repair requesting slots        476,898,813 .. 476,899,180      29,965 ahead
```

Repair prioritises slots nearest the root, so everything between the replay
head and ~476,898,800 is complete. There are **~30,000 slots of ready work on
disk**. Replay is consuming them at 3.66 slots/s.

```
replay-slot-stats, 321 slots over 98 s
  replay_total_elapsed sum   34.0 s of 98 s wall   =>  duty cycle 35%
  per slot: total 106 ms | fetch_entries 4.2 ms | poh 3.9 ms | txverify 15.3 ms
  thread-summed: load 91 ms/slot | execute 175 ms/slot | store 2.8 ms/slot
```

So replay is **idle 65% of the time with 30,000 slots of work available**, on a
box that is 57% idle across 16 cores. It is not short of shreds and it is not
short of CPU. Both of the obvious explanations are dead.

## Where the replay loop actually goes

```
replay-loop-timing-stats   loop_count=4   total_elapsed_us=1,078,000
  replay_active_banks_elapsed_us          275,366   (26%)
  process_switch_bank_events_elapsed_us   799,698   (74%)
  wait_receive_elapsed_us                       0
```

`wait_receive_elapsed_us=0` is the one that kills the supply hypothesis
outright: replay never waits to receive.

`process_switch_bank_events` at 74% looked like the answer, and the shape was
inviting — it walks every ancestor of a switch target backwards, one
`get_slot_meta_for_block_id` per step, and a node 116,000 slots behind should
have a very long walk. It is not that, and the profile says so:

```
solReplayStage, 1,549 samples
  get_slot_meta_for_block_id      0.72% inclusive      <- the ancestor walk
  process_switch_bank_events      0.23% inclusive
```

895 ms of wall time at 0.23% CPU. It is **blocking**, not computing. And the
16,697 switches it has performed all clear nothing:

```
Ancestor in slot 476870806 found in bank forks, time to switch
Clearing banks for switching: {}
```

So the fourth diagnosis was wrong too. What the profile does say:

```
solReplayStage                        solRepairSvc
  50.2%  syscalls                       58.8%  rocksdb pread
  23.0%  rocksdb pread -> zfs_read      52.1%  zfs_read
  16.6%  schedule                       14.6%  rocksdb_get_pinned_cf_into
  14.0%  __sched_yield
  11.9%  futex
```

Both threads are in the same place: **blockstore reads against ZFS**, plus lock
contention between them. `get_best_shreds` taking 1,955 ms of every 1,900 ms
repair cycle is 1,955 ms of *reads*, not computation — which is why a thread
that has burned 2,337 s of CPU, more than twice ReplayStage's 1,107 s, shows no
hot function at all.

## The two storage facts

```
pool data = single nvme2n1          60.8% util   5,955 r/s   146 MB/s
                                    rareq-sz 24.56 KB        aqu-sz 1.35
data/solana   recordsize 32K   compression lz4
  /data/solana/ledger/rocksdb   69 GB      <- rocksdb, 4-16 KB blocks
  /data/solana/state-store     244 GB      <- MDBX, 32 KB pages
md0 = RAID1 swap, 31 GB         51.3% util   9,422 r/s   6,108 w/s   all 4 KB
```

**One: the recordsize is right for MDBX and wrong for rocksdb.** `32K` was
chosen to match MDBX's page size, and the blockstore inherited it from the
parent dataset. RocksDB reads 4-16 KB blocks, so every one of them costs a full
32 KB record read, decompress and checksum. The measured 24.56 KB average read
size is that amplification, visible at the device.

**Two: the reads are serial.** `aqu-sz 1.35` with `r_await 0.17 ms`. The device
is not saturated — 60% util at queue depth ~1 means it is waiting to be asked.
This is the same sentence `the-settle-is-the-constraint.md` wrote about the
settle's pre-image reads in a different context:

> Utilisation stays at 35% because the reads are issued serially at queue depth
> ~1 — an NVMe that serves 4,800 serial reads/s serves far more in parallel.

Three separate code paths — the settle's pre-image reads, `get_best_shreds`,
and replay's blockstore walk — all issue dependent random reads one at a time
and all are latency-bound at a device with idle parallelism. That is the
unifying fault, and `prefetch_pre_images` was one attempt at it in one place.

**Three, and not a storage fact:** swap is doing **15,500 IOPS**. The box is
genuinely oversubscribed — agave 13.6 GB RSS, erigon 15.5, the JVM 7.4, ARC
15.6, inside 61 GB. Swap lives on a different device than the pool, so it does
not contend for the pool's queue, but it stalls threads and it is the reason the
ARC cannot grow to cover a 313 GB working set.

## What to do, in order of evidence

1. **Give the ledger its own dataset at `recordsize=16K`.** This is the only
   change with a measured multiple behind it. `recordsize` applies to newly
   written data, so the effect arrives as the blockstore churns, or immediately
   via `zfs send | zfs recv` into a new dataset while the node is stopped.
2. **Nothing about the settle.** It is 0.078% of wall clock now. Done.
3. **Then re-measure before touching Agave.** Two of the four diagnoses in this
   document were CPU hypotheses refuted by a 20-second `perf record`, and the
   cost of taking that sample first is twenty seconds.

## What this says about the three-chain question

All three run. The contention is not CPU (57% idle) and not the link (NIC at
10%). It is one NVMe serving three chains' random reads at queue depth 1, with a
recordsize tuned for one of them, and 61 GB of RAM against a working set that
wants more. That is a tuning problem and a RAM problem, not an architecture
problem — which is the answer to the question, with the caveat that the tuning
has not been done yet.

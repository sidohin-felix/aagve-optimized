# The reads are serial and the records are too big

Written 3 December 2026, after `0034`/`0035` removed the settle stall and the
node still would not converge. The question that started it was narrow — is the
blockstore above the replay head sparse or contiguous? — and the answer
invalidated three successive diagnoses, including the one in the patch notes
written an hour earlier.

It is the day's whole findings record: what the deployed change was actually
worth, four wrong diagnoses and the cheap measurement that would have ended
each, three bugs found while looking for something else, and — the part most
likely to be useful somewhere else — **the sizes**, four of which meet in this
node and none of which announces a disagreement.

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

## The sizes, which is the part worth carrying to the next project

Four different block sizes meet in this node, and the storage cost measured
today is one of them disagreeing with another. None of the disagreements
produced an error, a warning, or a log line. What they produced was a day of
diagnosing, and an amplification visible only at the device.

How much throughput that amplification was costing is **not measured yet** --
the 16K dataset went in with the node stopped and has not replayed a slot. The
honest claim is the one the numbers support: every 4 KB read cost ~24.5 KB, and
both hot threads spent their time inside `zfs_read`. Whether halving the first
moves replay is the open question, and stating it as settled would be the same
error this document catalogues four times below.

```
consumer          its unit        the dataset it sat on      amplification
---------------------------------------------------------------------------
MDBX              32 KB page      data/solana  recordsize 32K      1x   right
rocksdb           4 KB block      data/solana  recordsize 32K      8x   wrong
rocksdb           4 KB block      data/solana/ledger       16K     4x   better
ZFS default       128K            data, data/eth                   --
```

**The mechanism.** ZFS reads, decompresses and checksums a whole record to serve
any byte in it. A 4 KB rocksdb block living in a 32 KB record costs a 32 KB
read. Not 32 KB of bandwidth you can spare -- 32 KB of *latency*, because the
read is synchronous and the next one depends on it.

**How it happened, which is the instructive bit.** `recordsize=32K` was set on
`data/solana` deliberately and correctly, to match MDBX's page size for the
244 GB state-store. The blockstore was then created as a *directory inside that
dataset*, `/data/solana/ledger/rocksdb`, and silently inherited the property.
Nobody chose 32K for rocksdb. ZFS inheritance chose it, and inheritance has no
idea what is going to be written into the directory.

**The measurement that makes it visible,** and the only one that does, because
nothing above the filesystem reports it:

```
iostat -x:  nvme2n1  rareq-sz 24.56 KB
```

That is the device's average read size. Against a consumer whose block size is
4 KB, it is the amplification, in one number, including lz4's effect. It is also
the number that will confirm the fix: it should fall to roughly half.

**What the fix cost.** Smaller records compress worse, because lz4 has less to
work with per block:

```
122 GB apparent    70 GB on disk at 32K    84 GB on disk at 16K    +20%
978 files, 951 SSTs, every one verified present at the same size
```

20% more disk for half the read latency on the node's hottest path. On a 6 TB
pool with 5.5 TB free that is not a trade, it is a rounding error.

**Why 16K and not 4K — measured, after being asked to justify it.** The first
version of this section argued from principle: 4K kills compression, and ARC
metadata goes 1.5 GB to 6 GB. The first claim is right and the second was
derived over the whole dataset rather than the cached set, which is wrong by
about 7x. So it was measured instead — four datasets differing only in
recordsize, three real SST files copied into each, `primarycache=metadata` so
every data read must reach the device, and the same seeded random offsets for
all four:

```
recordsize   device KB per 4 KiB read   random 4 KiB read   compressratio
     4K            4.4   (1.1x)             110.4 us            1.00x
     8K            7.2   (1.8x)             103.1 us            1.11x
    16K           12.7   (3.2x)             113.0 us            1.17x
    32K           22.4   (5.6x)             122.7 us            1.34x
```

The 32K row reproduces the 24.56 KB this document measured in production,
which is the check that the method is sound.

Three things fall out, and two of them are uncomfortable.

**4K is not the optimum; 8K is.** 4K has the least amplification and is *slower*
than 8K (110.4 vs 103.1 us), because the metadata it adds has to be traversed
too. And it genuinely does kill compression: 1.00x, with the dataset landing
slightly *larger* than its logical size. That follows from `ashift=12` — 4 KB
allocation granularity means a block compressed to 3 KB still occupies a 4 KB
sector, so the saving is unrepresentable. It is not an lz4 weakness, it is
arithmetic. Compression is load-bearing here because **rocksdb disables its own
by default** (`blockstore_db.rs:1167`, "Explicitly disable compression on all
columns by default"), so ZFS lz4 is doing all of it — 1.47x on the real
blockstore.

**The whole recordsize change buys far less than the amplification suggests.**
32K to 16K cuts bytes-per-read by 43% and latency by **8%** (122.7 to 113.0 us).
At queue depth ~1 on NVMe the cost is dominated by per-I/O latency, not by bytes
transferred, so halving the bytes does not halve anything that matters. The
amplification arithmetic in this document predicted a 2x and there is no 2x.
That is the second claim here to be cut down by its own measurement.

**16K was a reasonable pick and not the measured best one.** It was chosen before
this test existed, by the reasoning above, one third of which was wrong. 8K wins
on latency and costs 6% of compression ratio. The difference is 10 us on a
contended pool and that is inside the noise of a benchmark run while a 130 MB/s
download was in flight — which cuts the other way too: on an idle pool the
per-I/O latency floor is lower, so the byte-transfer term is a *larger* share and
smaller records should look *better*, not worse. So this wants re-running when
the pool is quiet before anything is moved again.

**A second, quieter benefit.** The ARC is 16 GB against a 328 GB working set
(244 GB store + 84 GB blockstore), so 5%. At 32K, caching one hot 4 KB block
costs 32 KB of ARC -- 28 KB of it data nobody asked for. At 16K that waste
halves, so the *effective* coverage of hot blocks roughly doubles without
changing the cache size at all. Cache sizing and recordsize are not independent
knobs, and tuning the first while ignoring the second is how an ARC at a
measured 99.6% demand-data hit rate can still sit above a node that is
read-starved.

### The measurement that reorders this whole document

Asked to justify 16K, I benchmarked recordsize on a quiet pool. The right answer
turned out to be a question I had not asked: what does the device do if you ask
it for more than one thing at a time?

Same dataset, same 16K records, same random 4 KiB reads, `primarycache=metadata`
so every read reaches the device. Only the thread count changes:

```
 1 thread:     8,477 IOPS   118.0 us/read    1.00x
 2 threads:   17,974 IOPS   111.3 us/read    2.12x
 4 threads:   39,171 IOPS   102.1 us/read    4.62x
 8 threads:   82,185 IOPS    97.3 us/read    9.70x
16 threads:  125,075 IOPS   127.9 us/read   14.75x
32 threads:  140,231 IOPS   228.2 us/read   16.54x
```

Nearly linear to 8 threads, and **per-read latency improves** on the way --
118 us at one thread, 97 us at eight -- because a single thread cannot keep the
device busy enough to benefit from its own readahead and queueing.

The pool does **140,000 IOPS**. Every serial reader in this node gets **8,477**.
Six percent.

Set the two levers side by side:

```
recordsize  32K -> 16K        130.1 -> 113.3 us/read        13%
queue depth   1 -> 8        8,477 -> 82,185 IOPS           870%
```

**Parallelism is worth roughly 70x more than recordsize here**, and the
recordsize migration that this document was named for is the smaller of the two
by a wide margin. The "serial reads" half of the title was the real finding; the
"records are too big" half was worth 13%.

It also explains why recordsize moves so little. At 2.6% device utilisation a
4 KiB read costs ~118 us, which is three to five times what the NVMe itself
needs. That time is the ZFS read path -- checksum, decompress, ARC bookkeeping --
and it is **per read, not per byte**. Halving the bytes cannot halve a cost that
does not scale with bytes. Only overlapping the reads can hide it.

### What that means for the three serial readers

All three issue dependent random reads one at a time, and all three are
therefore running at ~6% of what the hardware offers:

* **`get_best_shreds`** -- 1,955 ms of every ~1,900 ms repair cycle, which this
  document already established is reads rather than computation (58.8% of
  `solRepairSvc` in `pread`). Eight-way would be ~200 ms, and the repair service
  would stop being a bottleneck at all.
* **replay's blockstore walk** -- 23% of `solReplayStage` in `zfs_read`, serial.
* **the settle's pre-image reads** -- 650 us/record against 42 us warm.
  `prefetch_pre_images` already spawns 8 threads for exactly this reason, and the
  650 us says it is not delivering. That is now a sharper question than it was:
  the hardware demonstrably gives 9.7x for 8 threads, so if the prefetch is not
  getting it, the prefetch is wrong rather than the idea being wrong.

This is the first measurement today that points at a fix worth more than a
fraction. It is also, notably, the one that came from being asked to justify a
decision rather than from investigating a symptom.

### The other sizes, for completeness

They were all set deliberately and they are all worth writing down, because
three of them are load-bearing and one of them is invisible until it is not.

```
AGAVE_STATE_STORE_ACTIVE_ACCOUNTS   16,777,216
  -> ColoredIndex::slots_for()      33,554,432 slots x 8 B  =  268 MB
  -> grew to (0032, 11:58:47)       67,108,864 slots x 8 B  =  537 MB
AGAVE_STATE_STORE_RECORD_CAPACITY   33,554,432
  -> RecordSlab, Option<AccountRecord> ~104 B  =  ~3.5 GB
zfs_arc_max                         16 GB           vs 328 GB on disk
swap                                46 GB, and in use
```

**The index** is 8 bytes per slot and the table is sized at twice
`active_accounts` for a 50% target load. It doubled itself today at 37% load,
which is `0032` working: an insert is refused on *probe length*, not occupancy,
so `needs_growth` at 55% never fires for the failure that actually happens. Cost
of the doubling: 269 MB. Cost of not having `0032`: the node drops out of
authoritative mode and stops serving, which it did three times on 2 December.

**The slab** is the invisible one. `RecordSlab::with_capacity` builds
`(0..len).map(|_| UnsafeCell::new(None)).collect()`, which *writes* every slot,
so all ~3.5 GB is touched at startup and resident from then on whether or not
the node ever holds 33M accounts. It is a floor on RSS set by a configuration
number, not by load, and nothing reports it as such. Halving
`RECORD_CAPACITY` would hand back ~1.7 GB on a box that is swapping -- and is
now safe to try precisely because `0032` grows the index on demand, so starting
smaller no longer risks the failure that used to follow.

**The ARC against the working set** is the ratio that explains the settle's
650 us/record and both hot threads' time in `zfs_read`. 16 GB over 328 GB cannot
hold a random-access working set, and no recordsize fixes that — the measured 8%
is what recordsize is worth here. ARC header overhead, correctly derived, is per
*cached* block rather than per dataset block: a 16 GB ARC holds ~1M records at
16K and ~4M at 4K, so ~200 MB against ~800 MB of headers. The larger term is
on-disk indirect blocks, 128 bytes per pointer, which must be read to traverse
the tree: ~950 MB at 16K against ~3.8 GB at 4K for this 122 GB dataset. That is
why 4K measures slower than 8K.

**Swap in use at all** is the finding, not its size. 15,530 IOPS of 4 KB paging
means the sum of the three chains plus the ARC exceeds 61 GB of RAM, and every
one of those IOPS is a thread stopped. This is the one number on the page that
says *buy more RAM* rather than *tune something*.

### The rule

A ZFS dataset is a tuning unit, so **two consumers with different block sizes
need two datasets**, and a directory is not a dataset. Check it rather than
assume it:

```bash
zfs get -r recordsize data           # what each dataset actually inherited
iostat -x 5 2                        # rareq-sz, against the consumer's block size
```

If `rareq-sz` is much larger than the consumer's block size, the records are too
big, and nothing else in the stack will tell you.

## Three bugs found on the way, none of them the one being looked for

### `0036`: the write lock was also serialising the shutdown

`0034` took the settle off the store's write lock, and the settle numbers are
unambiguous -- six settles, 669.4 s of settling, **1.232 s** of exclusion where
the old code would have held the lock for all 669 s. 42% of wall clock to
0.078%, a 540x reduction.

The catch-up rate did not move: 4.46 slots/s before with 39-49% blocked,
4.16-4.41 after with 0.078% blocked. The settle had been occupying *slack*, and
the claim that it was "the entire convergence margin" was an error of framing --
stall share computed correctly as a fraction of wall clock, then used as a
fraction of throughput, which assumes replay was supply-saturated. One look at
the shred arrival rate would have refuted it. That withdrawal is recorded in
`the-settle-is-the-constraint.md`.

What the change *is* worth is read availability: a store built to serve reads
answered nothing for 60-180 s at a stretch, every five minutes. That fault was
named two sections into the old doc and then dropped in favour of the throughput
story. It was always the more serious of the two.

Removing the exclusion then exposed what else the exclusion had been providing:

* **`0035`** -- two settles could not overlap, because the second waited for the
  first. Each computes its lattice-hash delta against the total it read at the
  start, and MDBX serialises the transactions, so the second would commit a
  total derived from a base the first had moved. Not reachable today (all
  settles arrive on the single `solBgAccounts` thread), but that was a property
  of a caller two crates away being relied on silently. Now a mutex, and a log
  line if it ever stops being true.
* **`0036`** -- `0027` made the exit path wait 240 s for its fastboot snapshot,
  and that works. What it never did is stop the accounts background service
  handling a request *already queued behind it*. Measured on a graceful stop:

  ```
  13:39:36  wrote fastboot bank snapshot for slot 476872707
  13:39:36  ReplayStage has stopped
  13:40:01  settled through 476872992 ... committed
  13:40:01  Handled snapshot request ... slot: 476872992
            <- no "wrote fastboot bank snapshot"; the process exited first
  ```

  Checkpoint 285 slots above the newest bank. A store cannot be rolled back to
  meet a bank, so the pair is unbootable and costs a re-bootstrap -- the exact
  cost `0027` exists to prevent, through a different door, while `0027`'s own
  comment in the file asserts the ordering is safe. This is very likely the
  cause of the unexplained 2 December capitalization mismatches too.

  Fixed with a seal rather than more ordering: once the exit snapshot is
  written, nothing further can ever be matched by a bank, so the store refuses
  to settle. That works because the caller already declines to take a snapshot
  it cannot vouch for. The slots above the last bank are re-replayed from the
  blockstore next start.

One part behaved exactly as designed and deserves saying: **`follower-up`
detected the unbootable pair by itself**, dropped the store and its 12 bank
snapshots, and began rebuilding, with no prompting.

### The binary can lie about which commit it is

`cargo build --release` does not re-run `solana-version`'s build script when the
change is in another crate. Building `0036`: the code was in the binary (sha256
`19bb0ba4` against `0035`'s `190c8e13`) while `--version` still reported
`src:66d444a3`, the previous commit. Earlier builds were stamped correctly only
because their changes happened to touch something the version crate depended on.

Every measurement in `docs/` is attributed to a binary by that stamp, so a stale
one assigns a result to the wrong patch. A release build must force it:

```bash
cargo clean -p solana-version && cargo build --release --bin agave-validator
./target/release/agave-validator --version     # src: must match HEAD
```

### Two documents in this repo disagreed, and the older one would have cost an hour

`dist/DEPLOY.md` instructed deleting the incremental archive before
bootstrapping. `scripts/fetch-stopper.sh` has waited *for* the incremental since
its first version. Both could not be right.

`follower-up` loads it (`main.rs:618`, pairing on Agave's own rule
`full.slot() == incremental.base_slot()`) and the store lands at the
incremental's slot. The doc was written when `parse_archive` stripped the prefix
`snapshot-`, which `incremental-snapshot-` does not have, so incrementals were
ignored -- a real hazard then, measured at 42,408 slots on the 2026-11-30
re-bootstrap. The code was fixed; the instruction was not. Following it today
would have discarded tens of thousands of slots of replay on a chain this node
only just keeps pace with.

The contradiction is the only reason it was checked before the procedure ran.

## Four diagnoses, and what the cheap measurement would have been

Written out because the pattern is more useful than any one of them:

| diagnosis | refuted by | cost of the right measurement |
| --- | --- | --- |
| the settle stall is the convergence margin | replay rate unchanged after a 540x reduction in exclusion | one shred-arrival sample, 60 s |
| shred acquisition is the constraint | repair working 29,965 slots *ahead* of replay | one `repair_service-my_requests` line |
| `process_switch_bank_events` walks the ancestry | `perf`: 0.23% inclusive, 895 ms wall | `perf record -t`, 20 s |
| `get_best_shreds` is CPU-bound | `perf`: 58.8% in `pread` | the same 20 s sample |

Each was plausible, each had arithmetic behind it, and each took longer to
believe than to disprove. Three were about CPU and the answer was always
storage. The discipline that pays here is not "think harder", it is **profile
the thread before theorising about the function**, and it costs twenty seconds.

## What to do, in order of evidence

This list was reordered once the queue-depth benchmark existed. It had
recordsize first, on an amplification argument, and recordsize is worth 13%.

1. **Parallelise the serial readers.** 9.7x measured for 8 threads, on this
   pool, with this data. `get_best_shreds` first, because it is a whole thread
   pinned on reads and it is 1,955 ms of a 1,900 ms cycle. Then find out why
   `prefetch_pre_images` is not already collecting this for the settle, since it
   spawns the 8 threads and the settle is still at 650 us/record.
2. **RAM, and it is a purchase rather than a setting.** 15,530 IOPS of 4 KB
   paging. Short of buying it, halving `RECORD_CAPACITY` returns ~1.7 GB of the
   slab's eagerly-touched skeleton, which `0032` made safe to try.
3. **DONE, and worth 13% -- the ledger on its own `recordsize=16K` dataset.**
   Copied file by file with the node stopped and verified: 978 files, 951 SSTs,
   every one present at the same size. Confirmed at 113.3 us/read against 32K's
   130.1 on a quiet pool. Not worth moving again: 8K measured 111.3, which is
   inside the noise.
4. **Nothing about the settle's exclusion.** It is 0.078% of wall clock. Done.
5. **Profile before theorising, and benchmark before choosing.** Three of the
   four diagnoses below were about CPU and the answer was always storage; a
   20-second `perf record -t` would have ended each. And the recordsize was
   picked by argument when a two-minute benchmark was available, which is how
   the bigger lever stayed invisible for a day.

## What this says about the three-chain question

All three run, simultaneously, and the Solana node is the *smallest* resident of
the three:

```
erigon   15.5 GB      java   7.4 GB      agave-validator  13.6 GB
ARC      15.6 GB      of 61 GB total, and swapping
```

Agave carries no accounts index at all, which is what the whole seam exists to
achieve. The contention is not CPU (57% idle across 16 cores) and not the
network (NIC at 10% of the link). It is one NVMe serving three chains' random
reads at queue depth ~1, with a recordsize that was right for one consumer and
inherited by another, and 61 GB of RAM against a 328 GB working set.

So the answer is **yes, with two caveats that are both about sizes**: the
recordsize had to be split per consumer, which is done, and the RAM is
genuinely short -- 15,530 IOPS of paging is not a tuning artefact. Neither is an
architecture problem, which is what was actually being asked.

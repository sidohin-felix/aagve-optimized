# The settle is the constraint, and the cache cap was hiding it

2026-12-02, after the re-bootstrap. The node runs, serves, settles and
converges. What limits it is the settle, and not in the way the cadence
suggests.

## What was done

The store had run 330,000 slots behind the cluster, which `deploying-the-node.md`
already warns is unrecoverable — "at ~111,000 slots behind, repair asked for
shreds and got nothing for 15 minutes". So: purge and re-bootstrap from a fresh
archive, by the documented three steps.

```
fetch      snapshot-476488455, 126.8 GB        45 min at ~47 MB/s
bootstrap  follower-up --no-exec                76 min
verify     store_hash == archive_checksum       phase=verified
```

`store-meta` afterwards: `fast path: SATISFIED`, `owner_index` 1,371,874
entries, `indexed_owners` Stake and Vote, 1,239,368,850 records. The node
started with no blockstore at all, so no startup replay — which is what makes
`0028` and `0029` moot on a fresh bootstrap and is the cheapest way to avoid
both.

One trap worth repeating because it is invisible when it goes wrong:
`follower-up` reads `AGAVE_STATE_STORE_ACTIVE_ACCOUNTS` and
`_RECORD_CAPACITY` from the environment, and a manual run has neither set.
That is the `StoreConfig::default()` path, and its signature is `owner_index 0`
with a 40-minute rescan on every later start. Pass the env file explicitly;
systemd is not involved at bootstrap time.

## The index filled, and `evict` cannot help

Before the re-bootstrap, catching up on the old store died differently from the
morning's OOM:

```
put failed at slot 476169911: the index is full: TableFull
  -> lose_track -> no longer serving and no longer reporting verdicts
```

`ACTIVE_ACCOUNTS` was 8,388,608. `evict` drops only **clean** residents — a
dirty record is not a candidate, because it is not in MDBX yet — so between
settles the dirty set can only grow. Catch-up replay writes at ~20 slots/s
while a settle takes ~180 s, so one 5,000-root interval produced ~7.5M dirty
records against an 8.4M index. It filled at 90% of the way to the wall.

Doubled to 16,777,216 / 33,554,432, which costs ~2.5 GB of RAM tier and moves
the wall to ~15M. It moves it; it does not remove it. The on-disk store was
never damaged — `store-meta` read clean afterwards, checkpoint intact, and the
failure was purely the in-memory index.

## The cache cap was the throughput limit, and it was ours

The node ran below cluster pace and the gap grew ~1.7 slots/s. The cause was
not erigon or the JVM. It was `zfs_arc_max=8G`, set at 02:00 during the OOM
firefight when ARC was uncapped at ~29 GB, persisted in `modprobe.d`, and never
revisited once the memory picture changed. 12+ GB of the box sat idle behind it.

| `zfs_arc_max` | demand-data hit rate | result |
| --- | --- | --- |
| 8 GiB | 75% | gap growing ~1.7 slots/s |
| 16 GiB | **99%** | gap closing +2.17 slots/s |
| 20 GiB | 97.6% | worse: anonymous pages pushed to swap, no gain |

16 GiB is the knee, not a number to raise later. 20 GiB measurably regressed
both the hit rate and swap pressure, because ARC was evicting the validator's
own heap to cache file pages.

Note the distinction that hid this: the deploy doc's "96.9% ARC hit rate" is
*overall* hits, including metadata. The figure that governs replay is
`demand_data_hits` against `demand_data_misses`, and at 8 GiB that was 75% —
one read in four going to disk.

## The settle holds the write lock

This is the finding that matters, and nothing in the repo said it.

```
flush_through()   self.store.write()     exclusive, for the whole flush
serve()           self.store.read()      lib.rs:556
store()           self.store.read()      lib.rs:810
```

A settle takes the store's write lock and holds it for its entire duration —
43 to 261 seconds measured. Served reads and writes both take a read lock, so
**while a settle runs the store answers nothing**. Replay stopping is the
visible symptom; the invisible one is that a node whose purpose is serving
reads is unavailable for one to four minutes at a time.

Measured over a 30-minute fit, 10 samples, while catching up:

```
gap 56,548 -> 52,694      net +2.165 slots/s (converging)
6 settles, 940s of 1780s inside settles   = 53% stall share
```

Between settles it replays at ~14.9 slots/s, about 3x cluster pace. It
converges while working a little under half the time.

## Why the cadence is the wrong lever

The obvious reaction is to lower `FASTBOOT_REQUEST_EVERY_ROOTS` from the 5,000
`0029` picked. That is the wrong variable. The stall *fraction* is:

```
dirty records/s to settle  x  per-record settle cost
   4.87 slots/s x ~96 recs     ~600 us/record          ~ 28% at steady state
```

Smaller, more frequent settles cut the length of each stall and leave the total
unchanged. Worth doing for latency, useless for availability.

The only term that moves the fraction is the per-record cost: 600 µs now
against 42.4 µs warm. At 42 µs this stops being a problem — ~2%.

## The leading hypothesis does not survive its own test

`flush_through`'s comment states the suspicion and, unusually, the test: that
`write_batch` reads the old value of every dirty record for the lattice-hash
delta, each a random lookup in a 190 GB tree, and that if `written` divided by
the device's ~4,800 random reads/s lands near the elapsed time then retaining
pre-images at `put` time removes the stall.

| records | predicted | actual | ratio |
| --- | --- | --- | --- |
| 358,334 | 74.7 s | 260.8 s | 3.5x |
| 191,743 | 40.0 s | 102.4 s | 2.6x |
| 71,676 | 14.9 s | 43.6 s | 2.9x |

It fails consistently, 2.5–3.5x. On the author's own criterion the cost is
"somewhere else and the fix is different". The caveat: 4,800 IOPS was measured
idle, and a settle now competes with replay's own reads, so this is confounded
rather than decisive.

**So the next step is a measurement, not a patch**: instrument a settle to count
actual device reads per record, which separates pre-image reads from ZFS read
amplification on a 32K recordsize from something else. Three diagnoses were
written and withdrawn today for want of exactly that discipline.

## How to measure the node's progress, and how not to

Short-window `slots/s` is worthless here, and this was learned three times over:
2.95, 5.15 and 17.30 slots/s were all quoted as trends within an hour, and all
three were sampling artefacts. Two things poison a short window:

- a settle stalls replay for 43–261 s, so whether one landed in the sample
  changes the answer threefold;
- repair runs far ahead of replay — observed fetching slot 476523361 while
  replay was at 476494107, ~29,000 slots ahead — so replay alternates between
  bursting through locally-held blockstore slots at 17–28 slots/s and waiting.

The gap against the cluster, sampled on a fixed cadence over 30 minutes and
fitted, is the only metric that held up. `scripts/`-style one-liners that print
`slots/s` over 60 seconds will mislead whoever reads them.

And the cluster moves **4.87 slots/s**, which this repo already recorded. A
figure of 2.5 was carried into two separate estimates before being checked;
both were wrong by roughly 2x in the direction of optimism.

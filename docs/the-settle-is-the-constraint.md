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

## There was a third lever, and it was the write lock itself

The section above concludes that "the only term that moves the fraction is the
per-record cost". That is wrong, and the error is worth keeping because it is a
particular kind: the arithmetic was right and the framing was not. Stall share
is settle duration over wall clock *only while the settle is a stall*. Nothing
required it to be one.

`StateStore::flush` takes `&mut self`, which is why the seam held
`store.write()` across the transaction. Reading what it actually does with that
exclusivity:

```
take_dirty          &self
records.get         &self
prefetch_pre_images &self
write_batch         &self
insert_absent       &self
restore_dirty       &self
self.lt_hash = ...  &mut self   <- the only one
```

One field assignment. Everything expensive was already `&self`.

What makes a shared borrow sound here is a rule the arena states in
`RecordSlab::get`'s own safety note, and the rule was written for exactly this:

> a slot cannot become unreferenced-and-reused without passing through
> `reclaim`, which requires `&mut self` and therefore cannot run while this
> `&self` borrow is alive.

So while the flush holds a read guard, no slot in its batch can be reused or
dropped, and `records.get` in the write phase still sees what the prepare phase
saw. A concurrent `put` to a key in the batch allocates its own slot, retires
the old one, and marks the new one dirty — so the settle commits the value as of
its own cut and the newer value goes out next time. That is a consistent cut,
which is what a checkpoint has to be. The borrow checker is the proof; there is
no epoch counter and nothing to get wrong at runtime.

`0034` splits `flush` into `flush_prepare` / `flush_write` / `flush_install` and
takes the first two under a read guard. `flush` remains as the wrapper, so every
existing caller is unchanged.

### The one hazard it introduces

An account closed at the settled slot can be created again before the
transaction commits. The post-commit `insert_absent` would then label the *new*
entry a negative-cache entry, and the index would answer "no such account" for
an account that exists, until some later flush happened to clear it — a wrong
answer, not a slow path, which is the same distinction `insert_absent`'s own
doc comment draws about fingerprints.

`ColoredIndex::insert_absent_if_at` makes the flushed arena slot a precondition,
checked inside the compare-and-swap that installs the entry, and declines when a
newer write owns the key. This was confirmed to be real rather than theoretical
by restoring the unconditional call and watching
`an_account_reopened_during_a_settle_is_not_left_marked_absent` fail on the
first reopened account. A concurrency test that cannot fail proves nothing, and
this one was checked both ways.

### The second hazard: the write lock had a second job

Worth recording separately because it was found by asking what else the
exclusion had been providing, not by anything failing.

Two settles could not overlap before, because the second waited for the
first's write lock. Under a read guard they can, and the result is not benign:
each computes its lattice-hash delta against the total it read at the start,
and MDBX serialises the two transactions — so the second commits a total
derived from a base the first had already moved. The stored hash would then
describe no state at all, and the next restart would be refused with a bare
"capitalization mismatch", which is how this node spent its first day.

It is not reachable today. Every settle arrives through
`handle_snapshot_requests` on the single `solBgAccounts` thread, and the
fastboot requests `0029` and `solana-fastboot.timer` add go into that same
queue. `0034` was relying on that without saying so, two crates away from
where it is true. `0035` makes it local — an uncontended mutex per settle,
and a log line rather than a silent corruption if Agave ever stops
serialising them.

The general lesson, which is the reusable part: when you remove exclusion,
enumerate what the exclusion was providing, not just what it was costing. The
arena safety and the consistent cut both fell out of rules already written
down. This one did not, and nothing would have failed in testing.

### What this does not fix

The per-record cost is untouched: still ~650 µs against 42.4 µs warm. The
measurement the previous section asks for is still the next step there. But the
settle is no longer a stall, so that cost no longer decides whether the node
converges — it decides how long a background transaction takes, which is a
different and much less interesting question.

Also unchanged, and noted so it is not mistaken for part of this: the residency
policy inside `flush_through` still pre-ages before evicting, where `shrink`
argues at length against doing that. The two drifted when `0031` added
`shrink` and left the inline block alone. Worth fixing on its own.

One secondary effect worth predicting, so it can be checked: `0031`'s
`bound_residency` uses `try_write` and was documented as losing "essentially
every time" because a settle holds the write lock for 43–261 s. That is the lock
this change removes, so `try_write` should start succeeding, and residency
should be bounded by the mechanism `0031` built for it rather than by the 95%
hard-blocking fallback.

## Deployed, and the title of this document is wrong

`0034`/`0035` went onto the node at 12:42 UTC on 3 December. The change does
exactly what it was built to do, and it does not do what it was billed as
doing. Both halves are worth stating precisely.

Six settles in the 26 minutes from 12:48 to 13:14:

```
12:48:16  141,527 recs   73.6s  520 us/rec   blocked  165 ms
12:53:56  181,372 recs  113.2s  624 us/rec   blocked  221 ms
12:58:27  154,522 recs   77.4s  501 us/rec   blocked   87 ms
13:05:24  290,733 recs  183.2s  630 us/rec   blocked  507 ms
13:09:05  189,164 recs   96.8s  512 us/rec   blocked   95 ms
13:14:34  219,758 recs  125.2s  570 us/rec   blocked  156 ms
            total       669.4s              total   1.232 s
```

669 s of settle inside 1,578 s of wall clock — 42%, which is what the old
code would have spent holding the write lock. It held it for **1.232 s**, or
0.078%. That is a 540x reduction in exclusion and it is not in doubt.

**And the catch-up rate did not move.** Before: 4.46 slots/s (11:54→12:33,
with 39–49% of the time blocked). After: 4.16–4.41 slots/s over 300/600/1200 s
windows, with 0.078% blocked. The same, within noise.

So the claim this document is named for is false. The settle was not the
constraint. It was occupying *slack*: replay can do 8+ slots/s when it has
work, it only ever had ~4.2 slots/s of work, and the settle fitted inside the
half of each interval replay spent idle. Blocking a thread that was going to
wait anyway costs nothing.

The reasoning that produced the error is worth keeping, because the
measurement that would have caught it was cheap and nobody took it. Stall
share was computed, correctly, as a fraction of wall clock — and then treated
as a fraction of *throughput*, which assumes replay was supply-saturated.
Nothing established that. One look at the shred arrival rate would have.

### What the change is actually worth

The read-availability defect, which this document named two sections above
and then dropped: "a node whose purpose is serving reads is unavailable for
one to four minutes at a time." That is fixed, and it was never a secondary
benefit — for a node built to serve reads out of an authoritative store it is
the more serious of the two faults. 1.2 s of unavailability per 26 minutes
instead of 669 s.

### What the constraint actually is

Shred acquisition, and not bandwidth:

```
NIC            rx 12.5 MB/s (105 Mbit/s)   tx 4.3 MB/s    ~10% of the link
shred_fetch         5,571 shreds/s = 10.1 slots/s   live turbine, slots 30k-117k ahead
shred_fetch_repair  2,333 shreds/s =  4.2 slots/s   the only supply that closes the gap
mean                  550 shreds/slot over 451 replayed slots
cluster              4.669 slots/s  (~214 ms slots, an Alpenglow phase)
replay               4.16-4.41 slots/s
```

Repair delivers 4.2 slots/s against a cluster producing 4.669. The deficit is
~0.3-0.5 slots/s, which is the gap's observed drift almost exactly, and it
means the node does not converge by repair at any settle cadence.

Within repair the cost is one function on one thread:

```
repair loop: 32 cycles in 60s  (~1.9 s/cycle)
  get-best-shreds-us            1,955.5 ms/cycle     <- the entire cycle
  build-batch-us                  130.3 ms/cycle
  send-batch-us                    19.0 ms/cycle
  purge-outstanding-repairs-us      2.0 ms/cycle
  everything else                  <2 ms/cycle
serve_repair-best-repairs: best-shreds-slots=64..85,
  weighted-shreds-cache hits=0..4  misses=8
```

The box is 57% idle across 16 cores, so this is single-thread-bound, not a
machine limit. The weighted-shreds cache exists to make `get_best_shreds`
cheap and is missing twice as often as it hits.

### The open question, before anyone fixes anything

Whether the blockstore ahead of the replay head is sparse or contiguous.
Turbine is storing slots 30k-117k ahead, so some of the future is already on
disk and replay will not have to repair it. If the region immediately above
the replay head is contiguous, replay is not supply-bound after all and the
~4.2 slots/s match with repair is a coincidence. If it is sparse, repair is
the constraint and `get_best_shreds` is where to look.

That is one measurement and it decides between two different fixes. Three
diagnoses were written and withdrawn on day one for want of exactly this
discipline, and this document just added a fourth.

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

## It reached the tip, and what the tip actually looks like

2026-12-04, with 0039 (the bounded switch walk) running. The gap crossed 600
slots at **23:05:37** and was still there 1 h 24 min later. That is the first
time this node has tracked mainnet, and it settles the question the whole of
the previous section was arguing about: the constraint was the switch walk, not
the settle. The settle was expensive and the settle is still expensive, but it
was never what kept the node 2.5 hours behind.

Steady state is not a flat line, and it is worth knowing the shape before
someone samples it for sixty seconds and reports a regression:

```
00:21:15  replay 6.57  gap    2
00:22:28  replay 4.70  gap    4
00:23:40  replay 3.67  gap   60
00:24:52  replay 2.72  gap  202
00:26:04  replay 3.87  gap  269
00:27:20  replay 7.43  gap   77
00:28:33  replay 5.75  gap    2
```

A sawtooth with a period of about six minutes: the gap opens to 200-270 slots
while a settle runs, then replay bursts at 6-7 slots/s and closes it to 2. Net
is zero. Instantaneous `slots/s` ranges over 2.7-7.4 depending only on where in
that cycle the sample lands, which is the same sampling trap recorded above,
now visible in the healthy case rather than the sick one. **The gap, not the
rate, is the metric** — and at the tip even the gap needs a full period.

Settles at the tip: 77-145 s each, 385k-530k records, one every ~6.4 min. So
roughly a quarter of wall-clock time is spent settling, and the node still
keeps up, because the 4-6 slots/s it manages between settles is above the
cluster's ~3.8-4.9. The headroom is real but it is not large.

`lost 0`, `overlaps 0` across the whole run.

### The pre-image carry rate is a memory gauge, not a settle statistic

The pre-image carry (0038) was built to stop the settle reading what it had
just written, and at the tip it mostly reports what it was built to report:

```
530008 carried /      0 read  (100.0%)
384780 carried /   7017 read  ( 98.2%)
358711 carried / 104461 read  ( 77.4%)
299970 carried / 188960 read  ( 61.4%)
```

The reads are not a defect in the carry. A read happens exactly when the
pre-image is `PreImage::Unknown`, and the only way a dirty record reaches the
settle as `Unknown` is if CLOCK evicted its predecessor from the arena between
the two writes. So the read count **is** the arena eviction count, and the
carry rate is a direct readout of memory pressure on the record slab. It fell
from 100% to 61% over the hour the node spent at the tip with `mem avail`
between 3 and 14 GB, which is the same pressure the ARC experiments were
fighting.

That makes it the cheapest memory-pressure gauge in the system: it is already
logged every settle, it costs nothing to read, and unlike RSS or `swapin` it
reports pressure on the structure that actually matters. Watch it. A carry rate
sliding toward zero means the arena is being evicted faster than it is reused,
and the settle's disk-read cost comes back whatever else has been fixed.

# What is left open

Written 2026-12-07, at the point where the work was deliberately stopped. Two
investigations and one change worth making. The nodes are stable and
self-healing; none of this is urgent, and it is recorded so that picking it up
later starts from the evidence rather than from scratch.

Read `docs/a-slow-settle-kills-the-node.md` and
`docs/nothing-leaked-the-allocator-kept-it.md` first. This file is only what
remains unanswered.

## Where things stand

A node runs for hours, then the gap watchdog restarts it in about ten minutes
with no rebuild and no data loss. Everything that used to be expensive is
fixed: `0047` and `0048` for lost writes, `0049` so an orderly exit cannot
poison its own restart, `0050` for the settle-overrun deaths, the
`boot-follower` staleness check so a rebuild fetches a current archive,
`restart-when-coherent` so a restart cannot land in ABS's bank-write window,
and `gap-watchdog` to do it unattended. On 2026-12-06 that machinery restarted
both hosts overnight without anyone awake.

So what follows is about elegance and headroom, not about keeping the nodes up.

---

## Investigation 1: what stalls a settle

**The symptom.** On 2026-12-06 blockchain3 ran 17 hours and then the watchdog
restarted it at a 4,322-slot gap, losing 2.62 slot/s. In the 45 minutes before
that restart, **zero settles completed**. Memory was healthy throughout: 82 GB
of swap free, the validator holding 14.7 GB swapped and 9.5-16.2 GB resident,
jemalloc `allocated` ~28 GB. So this is not the memory problem and
`retain:false` does not touch it.

**What is already known.** The settle's cost is almost entirely one phase. From
its own instrumentation, a 599 s settle was 560.3 s of prefetch, with `store
blocked` only 9.7 s -- so replay is not serialised behind it, and the ~39 s
remainder matches the 38.9 s fixed cost found by fitting 352 settles.

Prefetch warms one MDBX key per record. At `recordsize=32K` each key moves
32 KB through ARC, so a prefetch of N keys moves `N x 32 KB`. With
`zfs_arc_max` at 10 GiB the knee is at about 330,000 keys, and the measured
per-key cost steps 4-7x across it:

| prefetch keys | time | us/key | deciles |
|---|---|---|---|
| 232,740 | 53.8 s | 231 | flat ~185, last two 769/756 |
| 266,765 | 60.3 s | 226 | flat ~130, last three ~640 |
| 554,085 | 396.0 s | 715 | climbs from decile 4 |
| 955,392 | 560.3 s | 586 | climbs from decile 3 |

In every case the climb begins at **200,000-290,000 cumulative keys**, which is
`10 GiB / 32 KB`. The prefetch is evicting its own earlier pages. The source
predicted this before it was measured: *"A prefetch overtaken by eviction
reports eight good readers and a per-record cost that climbs across the
deciles, because the batch is walked in key order and the keys warmed first are
the ones waited on longest."* Eight readers report ok and the deciles climb.

**What is NOT the answer**, each measured and discarded:

* A slot leak, as of the first 62 settles. That was true when written -- the
  gap held at 12-72 -- and is no longer: it reached 299 and was climbing
  monotonically on 2026-12-07. See the section below; it is a consequence of
  eviction stalling, not an independent defect.
* ARC misses in aggregate. The demand-data hit rate is 98.8% on blockchain3 and
  98.5% on blockchain2 -- but that is dominated by other traffic. Prefetch's own
  miss rate is what matters and the aggregate figure hides it. Do not repeat
  the mistake of quoting the global hit rate at this question.
* `recordsize=4K` to match `StoreConfig::page_size`. Measured and worse in four
  dimensions: store 2.06x larger, lz4 from 2.32x to 1.06x, first-start scan
  2.82x slower, bootstrap 13% slower, replay unchanged. See
  `docs/zfs-store-tuning.md`.
* A bigger ARC. 24 GiB is what `dist/zfs.conf` wants and it is conditional on
  the JVM being stopped; both hosts run Erigon and a JVM, which is why ARC sits
  at 10 GiB. The file's own failure-mode note is the rule: if the validator's
  `VmSwap` climbs or swap-in returns to MB/s, ARC is being fed from the
  validator's pages and must come down.
* A smaller snapshot interval. The fixed 39 s per settle stops being amortised,
  so the margin gets worse, not better. The asymptote is ~2.2x however large
  the interval, against a per-record cost whose tail is 3.5x its median.

**The open question is narrower than "why are settles slow".** The mean is
understood and linear: 57 ms per slot replayed from the 352-settle fit, against
~65 ms recorded independently in `FLUSH_EVERY_ROOTS`'s doc comment, two
measurements 12% apart. What is unexplained is the **tail** -- what occasionally
multiplies the per-record cost, and specifically what makes a settle stop
completing altogether for 45 minutes.

## What `0052` then showed, which changes the question

On 2026-12-07 blockchain3 lost ground again after 15 hours, and this time the
instrumentation caught it. Memory was not involved: `retained` 0, `allocated`
35.6 GB, 84 GB of swap free. The `ram tier` line was:

```text
07:15  resident 11,887,076  gap 114  70.9%  reclaimed 518,035
07:47  resident 12,503,811  gap 116  74.5%  reclaimed 543,603
08:19  resident 12,393,238  gap 144  74.0%  reclaimed  50,015
08:29  resident 12,196,165  gap 172  72.7%  reclaimed       0
08:55  resident 12,428,622  gap 299  74.1%  reclaimed       0
```

Resident equilibrates at 72-74.5%, just under the 75%-of-`active_accounts`
eviction trigger (12,582,912). When it does cross, eviction asks to free down
to `active/2` -- 4.1M records -- and frees **350K**. `reclaimed` then falls to
zero, because nothing evicted means nothing retired. A saturated tier makes
every settle pay maximum cost: 905 us/record against a 613 median, prefetch
deciles reaching 1281 us/key, replay down to 2.40 slot/s against the cluster's
4.70.

### It is not a bug in eviction

`ColoredIndex::evict` says so itself: "Two passes over the table at most: one
to clear referenced bits, one to evict what is still unreferenced. Beyond
that, everything left is dirty or pinned and no amount of sweeping will help."

And the numbers say which. The settle flushed **246,888 records** -- that *is*
the dirty set -- against **12,428,622** resident, so dirty is **~2%**.
Saturation is not dirty records, and settling more often would not touch it.

What it is: `lookup()` sets the referenced bit on every hit, and at ~7,100
account lookups per slot and ~4.5 slots/s, a ten-minute settle cycle issues
roughly **19 million lookups against 12.4 million residents**. Every resident
is touched more than once per cycle, so CLOCK's clear-then-evict pass finds
almost nothing unreferenced. **Eviction is correctly refusing to evict a
working set that is the whole tier.**

So the question is not "why is eviction failing" but **"is `active_accounts`
simply too large for this host"**. At 16,777,216 the tier saturates at 12.58M
residents on a 61 GB box that also runs Erigon and a JVM. The same shape as
the ARC finding, and the same kind of lever: a smaller tier costs more MDBX
reads but never saturates, and more RAM is not available.

That is answerable from data already on disk -- the `ram tier` series against
`collect.csv`'s memory columns -- and needs nothing built.

### Two directions this document previously sent people in, both wrong

Recorded so they are not retried:

* *"Log when a settle starts."* Written when the 17-hour stall looked like a
  settle that never ran. Settles are completing; they are merely expensive.
* *"Log the clean/dirty/pinned split."* Unnecessary: the settle's own record
  count bounds the dirty set at ~2%, which is the part that mattered.

### On doing it concurrently, ZGC-style

Asked and answered: it addresses pause time, which is not the cost here.
`store blocked` was 9.7 s of a 599 s settle, so batching reclamation at the
quiesce point costs almost nothing, and concurrency cannot change the *size* of
the reclaimable set -- a background sweeper finds the same nothing, more often.
The price would be real: `reclaim()` takes `&mut self` as the compiler's proof
that no reader holds a borrow, which is what keeps the read path a lock-free
lookup and dereference. ZGC buys concurrency with a load barrier on every
reference load; here that is an atomic on the hottest path in the system.

The ZGC idea that *does* map onto a real problem is concurrent relocation, and
`compact_index` is that -- with the fragmentation hazard already recorded above
`STRIDE`: repeated evict-and-compact cycles drove the longest unusable probe
run from 15 to 91 at the same occupancy, failing inserts with the table 72%
empty.

---

## Investigation 2: allocate less, rather than returning more

**What was fixed and what was not.** `MALLOC_CONF=retain:false` cut the growth
of jemalloc `allocated` from ~9 GB/hour to ~0.2 GB/hour, a 45x reduction, with
`retained` flat at zero and no measurable cost: 113,502 mappings against the
control's 760, `VmPTE` 1.06 GB against 1.11 GB, and settles, prefetch and
replay indistinguishable between the hosts.

But that makes the allocator hand memory back. It does not make the seam ask
for less, and the asking is ours.

**The pattern.** A settle moves 900K-1.4M records and ~730 MB of value bytes as
individual `Arc<Vec<u8>>` buffers, one per account, across every size class.
And `PreImage::Was(Box::new(old.clone()))` in
`crates/state-store/src/lib.rs:978` keeps the **old** buffer alive for the whole
settle as well. That is cheap in copies -- `data` is an `Arc`, so the clone
bumps a refcount and copies nothing -- but it means two generations are live
simultaneously for every dirty account: roughly 780 MB of old buffers beside
730 MB of new, in a million separate fragments.

A million variable-sized allocations per cycle with two generations live is
close to a worst case for any allocator. `retain:false` makes the consequences
cheap; it does not remove them.

**What a fix would look like**, in increasing cost:

1. *Pool the value buffers.* A per-settle arena that the buffers are carved
   from and that is released whole, instead of a million independent
   allocations. The shape of the data suits it: the batch is known before the
   write begins, and `flush_prepare` already materialises it.
2. *Avoid the second generation.* The old record is still resident in the slab
   when the pre-image is taken -- `Some(old) if !dirty` proves it. Holding a
   reference instead of a clone would halve the live set, but it needs the slot
   kept from reclamation for the settle's duration, which is exactly the
   lifetime problem `retire`/`reclaim` exists to manage. This is the invasive
   one.
3. *Nothing.* Entirely defensible. The measured cost after `retain:false` is
   0.2 GB/hour, which is not what limits a node's uptime.

**Do not start here without a reason.** Option 3 is the honest default until the
settle question above is answered, because the settle is what actually stops a
node. If pooling the buffers turns out to also reduce prefetch's ARC footprint
-- fewer, larger allocations touching fewer 32 KB records -- then the two
investigations are one, and that would be the reason to do it.

### Since written: the join was tested and it is not there, and option 1 landed anyway

Two things happened after this file was written, in this order.

**2026-12-07, `research/allocate-less`.** The reason above was tested directly
and is false. Prefetch warms the pages the serial write cursor is about to
read-modify-write, bounded to `WINDOW = 16,384` keys -- 512 MB at
`recordsize=32K` -- so it cannot evict its own pages and its ARC footprint is
not a function of how our heap is shaped. What displaces the warming is the
read load around it, 156 to 227 MB/s of ARC fill at every tier occupancy. The
two investigations *are* one, but they join at the RAM tier's hit rate, not at
the heap. That branch also killed the `active_accounts` lever and should not be
merged as a change; read `docs/research-the-two-problems-are-one.md` on it
before touching either investigation.

So **pooling cannot help investigation 1**, and nothing below should be read as
claiming otherwise.

**2026-12-11, `perf/pool-the-settle-buffers`.** Option 1 implemented on its own
merits, which are narrower than this file hoped: a settle went from 2.00
allocations per record to 0.01, and a store read from 4.60 to 3.60 with half
the bytes requested, measured by a counting allocator in
`crates/state-store/tests/allocation.rs`. It is cheap, bounded and
behaviour-preserving, and it is *not* known to make any node faster -- no
production number is claimed. See
`docs/the-seam-asked-the-allocator-once-per-record.md`, which states the limits
before the results.

**2026-12-11, later: option 2 was started and should not be built.** Its
premise does not hold, and the measurement is one line.

A pre-image costs **144 bytes and one allocation per dirty record** -- a
120-byte `AccountRecord` plus an `Arc` header, rounded to a size class. The
account body is *not* copied, because `data` is an `Arc` and the clone bumps a
refcount. Measured over 2,000 records carrying a 4 KiB body each: 144 B/record
against the 4,096 B a copy would cost, and it is now asserted in
`crates/state-store/tests/allocation.rs` so a future change to `AccountRecord`
cannot quietly invalidate the argument.

So "holding a reference instead of a clone would halve the live set" is wrong,
and this file says why four paragraphs above its own proposal: the clone is
"cheap in copies -- `data` is an `Arc`, so the clone bumps a refcount and
copies nothing". The ~780 MB of old buffers is the inherent cost of *having* a
pre-image, not of cloning one, and a slab reference keeps exactly those buffers
alive for exactly as long.

A reference is in fact **more** expensive than the clone it replaces. Today the
displaced slot is retired and reclaimable, and only the data buffer is held, by
the `Arc`. Pinning the slot instead keeps a 120-byte arena record out of
circulation *and* holds the same buffer, to save one 144-byte transient
allocation -- and it grows the arena-versus-index gap by the dirty count,
900,000 to 1,400,000 slots, spending arena headroom that `put` needs. `RamFull`
is treated as a lost write, which is not a failure to court for 144 bytes.

What would release the old buffers is not needing the old *bytes* at the
settle, which means hashing eagerly in `put`. That is worse, not better: an
`LtHash` is `[u16; 1024]`, 2,048 bytes per record, against the ~660-byte
average buffer it would replace. Accumulating into a running delta instead of
storing one per record would avoid that cost, but it breaks the consistent cut
-- `flush_write` restores the dirty marks on failure with the hash untouched,
which works only because the hash moves once, in `flush_install`.

**So option 3 stands for the pre-image.** The pooled buffers removed the
transient fragments; the generational overlap is not removable at a price worth
paying, and the lever remains the one `research/allocate-less` named.

---

## The instruments that already exist

Whoever picks either of these up starts with these rather than building
anything:

| what | where |
|---|---|
| `jemalloc_stats`: allocated, active, resident, retained, dirty | validator log, every ~5 s |
| settle timing: pre-images carried/read, prefetch keys, readers ok, per-decile us/record | validator log, per settle |
| `ram tier`: resident, arena records, gap, reclaimed, index grew/compacted | validator log, per settle (`0052`) |
| per-minute: root, frozen, cluster, checkpoint, ARC counters and c_max, mem, swap free, pswpin/pswpout, validator RSS and VmSwap, excess roots, settle slot/records/seconds | `/data/solana/log/collect.csv` |
| mapping-level swap breakdown, ranked by `Swap:` | `/data/solana/log/smaps-*.txt`, auto above 20 GB VmSwap |
| ARC hit rate, replay rate and swap io over a 120 s window | `dist/tools/node-diagnostics/arc.sh` |
| read amplification per recordsize, on scratch datasets | `dist/tools/node-diagnostics/rstest.sh` |

And two habits that cost real time to learn:

* **Anchor every log read to the unit's activation**, from systemd, not from a
  log line. The log is append-only across restarts, and "no start line in the
  window" must mean "no data", never "all the data". Treating it as the latter
  reported a wiped node as having a healthy 154,834-slot gap.
* **Never conclude from a mid-run snapshot.** Two conclusions in this work were
  wrong for exactly that reason: "no leak" from samples taken after a restart,
  and "`retain:false` did not help" from a 5-hour reading of a run that lasted
  17.


---

## Change worth making: stagger the restarts

Not an investigation -- a design gap, and the cheapest remaining improvement.

**Availability currently rests on the pair, not on either node.** Each node
saturates its RAM tier over roughly fifteen hours, loses ground, and is
restarted by `gap-watchdog` in about ten minutes. Neither node is continuously
available; the *pair* is. On 2026-12-07 at 09:32 that looked like:

| | uptime | gap | state |
|---|---|---|---|
| blockchain2 | 4h08m | -11 | at the tip |
| blockchain3 | 15h45m | 4,782 | resident 75.4%, slot gap 940, reclaimed 0 |

One covering while the other slides, which is the arrangement working.

**But it is not a guarantee, for three reasons.**

*The failures are correlated through the chain, and that has already cost a
day.* On 2026-12-05 both nodes died within ninety minutes of each other from
the same cause: mainnet wrote ~2.3x the usual number of accounts in slots
477518000-477525000, both nodes' settles slowed past their walls, and both then
rebuilt simultaneously. The pair gave no coverage at all. Two followers of the
same chain see the same traffic at the same slots; that is duplication, not
independence.

*Nothing staggers them.* The offset above is an accident of restart history.
Each watchdog acts on its own node with no knowledge of the other, so nothing
prevents both striking in the same window -- and now that both hosts run the
same `MALLOC_CONF`, their lifetimes are similar, which makes their cycles
*more* likely to converge over time rather than less.

*The whole scheme rests on a restart staying cheap.* It has, twice unattended,
because `0049` keeps the checkpoint coherent with its bank and
`restart-when-coherent` refuses to restart inside ABS's bank-write window. A
restart that landed wrong still costs eighty minutes, and `boot-follower`'s
staleness check is what stops that becoming a 200,000-slot wedge.

### The proposal

**Restart each node proactively at about eight hours, offset eight hours from
the other.** A timer, not code.

The cycle is ~15 hours, so eight hours is comfortably inside the healthy
window: resident is around 6-7M rather than 12.5M, the gap is zero, and
`restart-when-coherent` finds coherence immediately rather than waiting. Each
node then restarts *while healthy*, which turns an uncontrolled degradation
into a scheduled maintenance window, and two nodes eight hours apart cannot
coincide.

It also helps the correlated case, which is the non-obvious part. The 5
December failure was event-driven -- a traffic burst, not uptime -- so
staggering does not prevent it directly. What it prevents is both nodes
*meeting* that burst while saturated. A node four hours into a cycle has ~3M
residents and absorbs a 2.3x burst; a node fifteen hours in has 12.6M, cannot
evict, and dies. Keeping both nodes away from saturation is what makes a burst
survivable, and staggering is how.

The cost is more restarts: roughly three per node per day against the current
one or two, each about ten minutes, so ~2% unavailability per node -- but never
simultaneous, which is the number that matters.

### The weaker alternative

Make the watchdogs peer-aware: do not restart unless the other node is at the
tip. One condition, and it closes the easy case of both striking together. It
would have changed nothing on 5 December, because by then both were already
down. Worth having alongside staggering, not instead of it.

### Since written: this landed, and a restart proved the premise the hard way

Built 2026-12-11 as `prod-install/rolling-restart.py` plus
`solana-rolling-restart.timer`: eight-hour period, two-hour offset between the
hosts, pinned to UTC so a DST transition cannot narrow the separation. It
reuses `gap-watchdog`'s `busy_reason` rather than writing a second health
model, shares its restart stamp so the reactive and scheduled paths cannot
collide, and refuses to act at all unless a peer check is configured. Full
write-up in `docs/the-rolling-restart.md`.

The proposal above argued the eight hours on tier occupancy. The stronger
argument turned out to be the stop timeout. On 2026-12-11 blockchain3 was
restarted by hand at thirteen hours, with resident at 12.4M and settles moving
491,272 records in 322 s. `systemctl stop` sent its exit request; the validator
was still flushing the accounts write cache when `TimeoutStopSec=300` expired;
systemd killed it; and a settle completing inside those 301 seconds carried the
checkpoint to 480152244 while the newest loadable bank stayed at 480149827. An
outran checkpoint has one recovery, which is to rebuild the store — 527 GB, on
the only node then serving, while its pair was already four hours into a
re-bootstrap of its own.

Settles on that node run 322 s and 220-670 s apart against a 300 s stop
timeout, so those windows overlap: a settle landing inside a stop is the common
case at that cadence, not bad luck. At eight hours resident is 6-7M, the flush
is correspondingly shorter, and the same command is a different operation.

### What to verify first

That the cycle really is uptime-proportional rather than traffic-proportional.
The `ram tier` series gives this directly: if resident climbs at a consistent
~1.2M accounts/hour regardless of what the chain is doing, a timer is the right
instrument. If the climb tracks write volume instead, the schedule needs to be
driven by resident occupancy -- restart when resident passes, say, 60% -- which
is the same timer with a better trigger and is equally cheap.

# Two investigations left open

Written 2026-12-07, at the point where the work was deliberately stopped. The
nodes are stable and self-healing; neither of these is urgent, and both are
recorded here so that picking them up later starts from the evidence rather
than from scratch.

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

**The next measurement.** Two candidates, and they are distinguishable:

1. *A settle that is slow.* `0052` now logs resident, arena records, their gap
   and the reclaim count per settle, and the decile timings were already there.
   A settle in progress but crawling will show deciles climbing from an early
   decile.
2. *A settle that never started, or started and blocked.* Nothing currently
   logs a settle's **beginning**. Forty-five minutes with no completion line is
   consistent with one 45-minute settle or with no settle at all, and those have
   different causes. A log line at the start of `flush_through` with the slot
   and the dirty-set size would separate them, and is a few lines.

That is where to begin: make the start of a settle visible, then wait for the
next stall. A node produces one every several hours.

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

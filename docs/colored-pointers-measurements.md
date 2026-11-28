# Measured: the numbers behind the colored-pointer / MDBX design

As of 28 Nov 2026. Measurements against mainnet at slots 475,052,397–475,052,546
(150 consecutive finalized slots, no skips) and against libmdbx 0.14 via the
`libmdbx` 0.9.0 crate.

Companion to [colored-pointers-mdbx-design.md](colored-pointers-mdbx-design.md),
which lists five things to measure first. Three of them are now measured. The
headline is that **the design's central risk was overstated by about 150×**, for
a reason worth understanding rather than just correcting.

## 1. Distinct accounts written per slot

Reproduce with:

```bash
python3 scripts/measure_account_churn.py   # churn.blocks = 150 in config.json
```

Raw data: [../measurements/churn-mainnet.json](../measurements/churn-mainnet.json).

RPC cannot see writes that changed only account data, so the true figure is
bracketed rather than exact:

| Metric | p50 | mean | p90 | p99 | max |
| --- | --- | --- | --- | --- | --- |
| Writable declared (hard upper bound) | 1,329 | 1,360 | 1,743 | 2,141 | 2,321 |
| **Writable effective** (tight upper bound) | **1,082** | **1,086** | **1,307** | **1,746** | **1,839** |
| Lamports changed (lower bound) | 336 | 349 | 435 | 615 | 860 |

"Writable effective" counts accounts declared writable by a transaction that
succeeded, plus the fee payer of each transaction that failed — a failed
transaction is rolled back but still pays, so its payer is still written.
Mean transactions per slot over the sample: 354.

**The design assumed 50,000 distinct accounts per slot. The measured figure is
about 1,100 — roughly 46× lower.**

## 2. How much a longer flush interval buys

Union of the effective-write sets over windows of consecutive slots, in
non-overlapping windows:

| Window (slots) | Distinct accounts | Sum if nothing repeated | Dedup ratio | Amortized per slot |
| --- | --- | --- | --- | --- |
| 1 | 1,086 | 1,086 | 1.000 | 1,086 |
| 2 | 1,794 | 2,171 | 0.826 | 897 |
| 5 | 3,478 | 5,428 | 0.641 | 696 |
| 10 | 5,840 | 10,856 | 0.538 | 584 |
| 20 | 10,113 | 21,712 | 0.466 | 506 |
| 50 | 20,738 | 54,280 | 0.382 | 415 |
| 100 | 38,161 | 108,560 | 0.352 | 382 |
| **150** | **50,235** | 162,840 | **0.308** | **335** |

The design's claim that "a hot account changed 1,000 times in the interval is
written once" is true, but it is not where the volume is. Dedup flattens out
around 0.3: a 150-slot interval writes a third of the naive sum, not a tenth.
Most accounts mainnet touches in a minute are touched once or twice. The
proposed ~150-slot flush interval is worth about **3.2×**, which is real but
much less than the hot-account framing suggests.

## 3. What MDBX actually costs per changed account

Reproduce with:

```bash
# config.json: mdbx_bench.accounts = 3000000, flush_batch = 50235, value_bytes = 200
cargo run --release -p mdbx-bench
```

Measuring "bytes written" needed care. Two obvious methods both fail:

* **`last_pgno` growth** undercounts. A bulk load leaves freed pages behind as
  the tree splits, so a later write transaction recycles them in place and the
  file grows by less than it writes.
* **A constant value buffer** reads as zero writes. libmdbx skips a put whose
  value has the same size and the same bytes as the stored one, so a benchmark
  that writes an unchanging buffer measures 1 page written for 5,000 updates
  and looks like a triumph. The benchmark now fills each record with
  key-derived content and a generation number.

What it does instead is hash every 4 KB block of `mdbx.dat` before and after the
flush and count the blocks whose contents changed. That is what the device had
to write.

### Page structure

| Value size | Accounts | Accounts/leaf | Bytes/account on disk | Branch share of tree pages | Branch pages extrapolated to 1B accounts |
| --- | --- | --- | --- | --- | --- |
| 200 B | 3,000,000 | 13.0 | 318 | 1.04% | **3.3 GB** |
| 500 B | 1,000,000 | 6.0 | 690 | 1.04% | 3.5 GB |
| 8 KB | 100,000 | 88.0 (via overflow) | 12,335 | 0.004% | 0.5 GB |

* **The interior-page claim holds and is conservative.** The design estimated
  5–6 GB of branch pages for a billion accounts; measured, it extrapolates to
  about 3.3 GB. Keeping the index out of RAM by letting the B+tree *be* the
  index is sound.
* **The disk estimate holds.** At 500 B values, 690 bytes/account on disk means
  690 GB for a billion accounts, inside the design's 500–750 GB range.
* **Large accounts cost more than the design implies.** An 8 KB account
  occupies 3 overflow pages (12,288 bytes) and costs 3 pages per change, not
  one. The design calls this "fine, but worth testing" — tested, it is page
  rounding rather than waste, but write volume for program accounts is 3× the
  per-account figure below.

### Write amplification

At 3M accounts and a 50,235-account flush:

```
pages written       49,420  (202.42 MB)
per changed account 4,030 B (0.98 pages)
```

**The design's "~4 KB per distinct changed account" is correct.** Random
pubkeys scatter across the tree, so a batch of K keys dirties very nearly K
distinct leaf pages, and sorting the batch by key amortizes the branch pages
almost entirely. The measured 0.98 pages/account would approach 1.00 at
mainnet scale, where the batch is a far smaller fraction of the leaf count.

## 4. What this means for the design

The design's arithmetic was right. Its input was wrong by exactly one factor:
the flush interval. Its illustration assumed 50,000 distinct accounts **per
slot**; measured, about 50,000 distinct accounts accumulate **per 150 slots**.

| Scenario | Write rate | 600 TBW drive | 1200 TBW drive | 3600 TBW drive |
| --- | --- | --- | --- | --- |
| Design's illustration (50k/slot, 400 ms) | 44 TB/day | 5 days | 11 days | 33 days |
| **Flush every 150 slots, 400 ms slots** | **292 GB/day** | 5.6 y | **11.3 y** | 33.8 y |
| Flush every 150 slots, 200 ms slots | 583 GB/day | 2.8 y | 5.6 y | 16.9 y |
| Flush every slot, 400 ms slots | 945 GB/day | 1.7 y | 3.5 y | 10.4 y |
| Flush every slot, 200 ms slots | 1.9 TB/day | 0.9 y | 1.7 y | 5.2 y |

So:

* **Risk 1 in the design ("write volume") should be downgraded.** It is not a
  reason to reach for Erigon-3-style sorted immutable files with background
  merges. A single consumer NVMe survives this.
* **The flush interval earns its place, and the batching is what makes it
  safe.** Without it, 200 ms slots put a 1200 TBW drive at 1.7 years, which is
  a consumable part rather than a server. With it, the same drive lasts 5.6
  years at 200 ms and 11 years at 400 ms.
* **Batching matters more than the hot-account argument suggests.** The gain is
  3.2× from deduplication, not the 100×+ implied by "written once instead of a
  thousand times".

## Caveats

* **No epoch boundary in the sample.** Rewards touch every stake account, which
  the design handles with `stake_index` pinning. That spike is unmeasured and
  is the one case that could still dominate write volume; it needs its own
  measurement across an epoch transition.
* **The true per-slot write count is bracketed, not exact** — between 349 and
  1,086. The write-volume table uses the upper bound, so it is pessimistic.
* **One 150-slot sample at one moment.** Mean load was 354 transactions per
  slot; blocks with 800+ transactions exist, and a sustained busy period scales
  these figures roughly linearly.
* **The MDBX benchmark ran at 3M accounts, not 1B**, because this machine had
  1.7 GB of free disk. The per-account page cost is the quantity that scales
  cleanly (it approaches 1.00 pages as the tree grows); the absolute file sizes
  are extrapolations.
* **Value sizes are modelled, not sampled from the whole chain.** The sampled
  distribution of *touched* accounts is small (median 137 B, and 85 of 247
  sampled accounts held no data at all — plain wallets). The benchmark uses
  fixed 200 B and 500 B to bracket it.

## Still to measure

From the design's list:

- [ ] Active-set size over an hour, a day, a week → the RAM budget, and the one
      number that decides whether 16–32 GB is right. Needs the Tier 1 follower
      running with account notifications, not RPC.
- [ ] Cold misses per block → prefetch load.
- [ ] Stake account count and bytes → epoch-boundary pinning, and the write
      spike above.

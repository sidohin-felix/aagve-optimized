# Nothing leaked; the allocator kept it

2026-12-05 into 2026-12-06. blockchain2 tracked the tip for eight hours, then
slid to a 16,391-slot gap with no crash, no settle refusal and no lost write.
Replay fell from 4.67 slot/s to 1.26 -- below the cluster's own 4.67, past
which a gap can only grow. The cause was memory, and the shape of it was wrong
in a way that took four wrong answers to see.

## What it looked like

The validator's anonymous footprint reached **~81 GB** on a 61 GB host that
also runs an Erigon node and a JVM: `RssAnon` 8.9 GB with `VmSwap` 72.2 GB. The
collector's minute-by-minute record shows the shape, and the shape is the clue:

| time | gap | replay | validator `VmSwap` |
|---|---|---|---|
| 09:30 | 11 | 10.73 | 8.7 GB |
| 13:02 | 15 | 4.67 | 9.7 GB |
| 15:30 | 15 | 4.93 | **20.7 GB** |
| 16:34 | 467 | 4.34 | 44.0 GB |
| 17:18 | 3,399 | **2.55** | 55.0 GB |
| 18:02 | 10,781 | **1.49** | **65.9 GB** |

Until roughly 15:11 UTC `VmSwap` **sawtoothed** between 5 and 13 GB on a flat
trend; after it, the sawtooth stopped and the line went one way. The gap only
began growing at 16:34 -- three hours after the memory broke. So the gap is the
last symptom, and anything triggering on it is triggering late.

## Four answers that were wrong

Worth recording, because each was plausible and each cost time.

**"It is the accounts cache, and `0050` removed its bound."** `0050` had just
stopped Agave trimming rooted slots past the snapshot root, so this was the
first suspicion and the most alarming. Measured: **0.74 GB over 83 slots**,
small and well trimmed. `0050` is innocent.

**"It is RocksDB."** Reasonable -- it is in-process and holds caches and
memtables. Summed over all 23 column families: `size_all_mem_tables` 350 MB,
`block_cache_usage` 137.5 MB against a 736 MB capacity it never filled,
`estimate_table_readers_mem` 772 MB. **1.23 GB, 1.5% of the footprint.** The
119 GB of SST files are on disk and not in the question.

**"The RAM tier reserves `record_capacity` up front."** The slab does
pre-allocate, and blockchain3's 14.03 GB mapping is exactly that -- 449 bytes
per slot across 33,554,433 slots, mapped and 0.01 GB resident, a sparse
reservation that costs nothing. But the *total* reservation grew with uptime,
**19.6 GB at four minutes to 119.6 GB at eleven hours**, so it cannot be a
fixed allocation.

**"Swap, once touched, is never returned."** The most tempting, because it
explains the one-way line. It is false by measurement: blockchain2 returned
swap **30 separate times, 77.6 GB in total**, with a single release of 10.2 GB,
and it kept releasing after the break -- five more events, 10.1 GB. Release
works. It was outrun.

## What it actually was

The validator sets `#[global_allocator] jemallocator::Jemalloc`
(`validator/src/main.rs`) and no `MALLOC_CONF` was set anywhere, so Linux
defaults applied: **`retain:true`**, `dirty_decay_ms:10000`,
`muzzy_decay_ms:10000`. With `retain:true`, freed extents are kept as address
space and reused rather than unmapped.

The decisive measurement was in the log the whole time. `system_monitor_service`
reports a `jemalloc_stats` datapoint -- 248 samples sitting there unread --
with `allocated`, `active`, `resident`, `retained` and `dirty`:

```text
blockchain2, jemalloc defaults, 616 samples
   time         allocated      active    resident    retained       dirty
  05:13:26         13.4G       15.2G       15.8G       40.7G        0.6G
  05:32:42         19.2G       20.7G       21.6G       35.8G        0.9G
  05:45:32         13.9G       15.6G       16.2G       42.9G        0.6G
   delta            -0.4G       -0.4G       -0.6G       +3.2G       -0.2G
```

**`allocated` -- the bytes our code holds -- oscillates with the settle cycle
and trends down.** There is no leak. What ratchets is `retained`: 35.8 to
42.9 GB in forty-five minutes of samples, and a 119.6 GB reservation by eleven
hours. Pages that were touched and then retired into retained extents stay
charged to the process, resident or swapped, because the kernel cannot reclaim
what is still mapped.

So the failure is not allocation without free. It is **free without return**.

### Why our allocation pattern provokes it

A settle moves 900K-1.4M records and ~730 MB of value bytes as individual
`Arc<Vec<u8>>` buffers, one per account, across every size class. And
`PreImage::Was(Box::new(old.clone()))` (`crates/state-store/src/lib.rs:978`)
keeps the **old** buffer alive for the whole settle as well -- cheap in copies,
since `data` is an `Arc` and the clone only bumps a refcount, but it means two
generations are live at once. A million variable-sized fragments with two
generations live is close to a worst case for extent fragmentation, and the
high-water mark ratchets whenever a batch is unusually large. blockchain2's
1,356,298-record settle at 13:39 sits immediately before its one-way climb.

## The experiment

`MALLOC_CONF` as a systemd drop-in on **blockchain3 only**, with blockchain2
left on defaults as the control:

```text
Environment=MALLOC_CONF=retain:false,dirty_decay_ms:0,muzzy_decay_ms:0,background_thread:true
```

After five hours against the control's four:

| | bc2 defaults | bc3 `retain:false` |
|---|---|---|
| `allocated` | 13.4-19.2 GB, delta **-0.4 GB** | 18.9-24.8 GB |
| `retained` | **35.8 -> 42.9 GB, +3.2 GB** | **0.0 GB, flat** |
| `dirty` | 0.6-0.9 GB | 0.4 GB flat |
| rw-anon reserved | 59.9 GB at 4h14 | **26.0 GB at 5h20** |
| mappings | 760 | **113,502** |
| settles | 139 s, 126 s | 146 s, 126 s |
| prefetch | 76 s, 50 s | 55 s, 53 s |
| `VmPTE` | 1.11 GB | 1.06 GB |
| gap | -12 | -51 |

`retained` goes to zero and stays there, and the reservation is less than half
the control's at a longer uptime. The 113,502 mappings are the cost of
unmapping instead of retaining, and they are **free in practice**: `VmPTE` is
driven by the 2.2 TB file mmap, not by the mapping count, and settles, prefetch
and replay are indistinguishable between the two hosts.

**This is not yet a verdict.** blockchain2 took eight hours to break and three
more to become unusable. blockchain3 has to pass that mark before
`retain:false` can be called the answer, and the control will supply the
comparison on its own: it is at 42.9 GB retained and climbing.

## What to reach for next time

1. **`jemalloc_stats` in the log, first.** `allocated` flat with `retained`
   growing is retention; `allocated` growing is a leak. That one line
   distinguishes them and would have skipped every wrong answer above.
2. **Rank `smaps` by `Swap:`, not `Anonymous:`.** With 89% of the footprint
   swapped out the guilty mappings look empty: ranking by resident anon put the
   top three at 6.8 GB of 81. `scripts/collect-node.sh` now captures the
   ranked breakdown automatically above 20 GB of `VmSwap`.
3. **Do not trigger on the gap.** It moved three hours after the memory did.
   `val_swap_kb` is in `collect.csv` every minute and gives that much warning.
   `prod-install/gap-watchdog.py` restarts on the gap anyway, because a restart
   is the only lever that exists today -- but it is the late signal.

## The standing mitigation

A restart resets the footprint completely: 72.3 GB to 2.9 GB, and replay
returns to tracking the tip. `0049` is what makes that cheap -- an orderly exit
no longer settles, so the checkpoint stays coherent with its bank and the node
restarts in ten minutes instead of rebuilding for eighty. Until
`retain:false` has a verdict, treat a node's useful life as measured in hours.

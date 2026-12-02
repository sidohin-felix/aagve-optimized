# The memory was never in the seam, and startup replay cannot settle

`docs/the-ram-tier-lost-its-bound.md` got the mechanism right and the tier
wrong. It concluded that the seam's RAM tier had lost its only bound, because
`flush_through` had never run and `flush_through` was where eviction lived. Both
halves of that are true. Neither is the cause.

The cause is one tier upstream, in Agave's own accounts write cache, and the
reason `flush_through` never ran is that **nothing was ever written to the seam
at all**. Zero flushes was a symptom of an empty write path, not of a missing
eviction pass.

This was found by rebuilding the fork (`scripts/rebuild-fork/`) and reading the
tree the running binary was actually built from. The copy of the seam in
`patches/route2-read-seam/fork-crate/lib.rs` predates `0017`, and `0017` added
`bound_residency` — an eviction pass on the *read* path, called from `serve()`
every 50,000 reads. The resident set was never unbounded. The earlier diagnosis
was written against a stale file.

## What the log says

Run 11, the last and largest of the three attempts, logged 28 lines from the
seam in thirty-three minutes of replay: three for the open, one for index
generation, and twenty-four first-N read and write traces, capped at twelve each,
which is why they stop. Nothing else.

`AGAVE_STATE_STORE_REPORT_EVERY` is 100,000 and never fired, but that says
nothing either way and an earlier version of this document wrongly read it as
evidence about writes. It gates on `observed`, inside `observe()`, and a serving
node answers from `serve()` and never observes.

The accounts were going somewhere, and `jemalloc_stats` in the same log says
where:

```
00:11:55    3.07 GB allocated
00:21:31   16.61 GB
00:31:12   32.30 GB
00:40:52   89.97 GB
00:50:33  135.90 GB      <- OOM-killed moments later
```

That is the Rust heap, measured from inside the process. 132.8 GB of growth
across 36,065 slots is a mean of **3.8 MB per replayed slot**. Over the same
window `free_percent` went 70 to 0, and the replay rate fell from ~29 to ~8
banks/s as the box filled. The marginal rate per slot was not constant and I did
not isolate why; the mean is what the conclusion rests on, and the mean is
enough — 31,000 slots at 3.8 MB does not fit in 61 GB at any swap size.

## It cannot have been the seam

The seam's RAM tier is a fixed-capacity arena — `RecordSlab::with_capacity(
config.record_capacity)` — and this node runs `RECORD_CAPACITY=16777216`, so it
holds at most 16.7 million records. 36,065 mainnet slots write far more than
that, and a dirty record is not an eviction candidate: `evict` takes clean,
unpinned residents only. A bulk write path would therefore have filled the slab
and `put` would have begun returning `RamFull`/`IndexFull`. In `store()` that is
not treated as back-pressure but as a lost write — it calls `lose_track`, which
stops the node serving and says so. Run 11 has zero such lines.

The ceiling is too low regardless. 16.7 million records holding mainnet's few
hundred bytes of account data each is single-digit gigabytes, not 132. Wherever
the heap went, it could not have been here.

## Why nothing flushed

The write cache is flushed by `AccountsDb::flush_accounts_cache`, which has a
size bound of its own: `WRITE_CACHE_LIMIT_BYTES_DEFAULT`, 15 GB, enforced
through `should_aggressively_flush_cache`. That bound was never in question. The
problem is that nothing *calls* the function during startup replay. Its only
non-test callers are:

- `accounts_background_service.rs:586`, the ABS loop; and
- `accounts_background_service.rs:263`, inside `handle_snapshot_requests`.

ABS is constructed in `Validator::new` *after* `process_blockstore_from_root`
returns. So during `load_frozen_forks` neither caller exists. `set_root` is
called with the snapshot controller and `handle_new_roots` duly enqueues
requests, but the channel has no reader until ABS starts, so they pile up
unhandled. And the node runs with `--snapshots-on-request-only`, so there are
not many to pile up.

Every account written by every replayed slot therefore stays in the cache, in
anonymous memory, for the whole replay.

## The part that is structural

`handle_snapshot_requests` does three things in one place, in this order:

```
263   snapshot_root_bank.force_flush_accounts_cache()        bounds Agave's heap
289   settle_shadow_account_source_through(root.slot())      makes the store durable
      -> snapshot_packager_service writes the fastboot bank  a bank exists at that slot
```

That ordering is the checkpoint==bank invariant, held by construction — which is
exactly what `0026` was for. It is also the only place the three are coupled.

Which gives the real constraint: **a settle is only legal where a bank snapshot
exists, and during startup replay nothing writes bank snapshots.** So the store
cannot advance during startup replay, so every write since the checkpoint must
be held in RAM — whether in Agave's cache, as it is now, or in the seam's dirty
set, if the cache were flushed without settling. Moving it from one to the other
does not bound it.

That is why bounding the seam's RAM tier would not have helped. The seam held
almost nothing. The RAM was upstream of it, and the hold is required by the
invariant rather than by an oversight.

## So the fix is one of two things

**Operationally, don't have a long startup replay.** `docs/deploying-the-node.md`
already says the blockstore must not overlap the checkpoint, and this is what
that rule is protecting against. With the blockstore purged above the
checkpoint, the node catches up through repair with ABS running, which flushes
and settles on its normal cadence. No code change, and nothing here argues
against it: throughput was already sufficient, as the three attempts showed.

**In code, run the snapshot machinery during startup replay.** Construct the
snapshot request handler and the packager before `process_blockstore_from_root`,
and drive `handle_snapshot_requests` from `load_frozen_forks` on a cadence of
roots. Then startup replay settles exactly as steady state does, memory is
bounded by the cadence rather than by the length of the replay, and the
invariant keeps holding because it is the same code path that already holds it.

The second is the better answer and the larger change: it reorders validator
startup, and it cannot be called correct on inspection — it needs a node that
boots, settles twice, and restarts from what it settled to. The first needs
nothing and is available now.

## What stands from the earlier write-up

Unchanged: the eleven OOM kills; the three attempts and the swap arithmetic; the
finding that throughput is sufficient and that the node died within two minutes
of a finish line that moves; the watcher that counted with `grep -c` over a log
Agave appends to across restarts and so hid nine restarts as one run.

Withdrawn: that the resident set is unbounded, that `0015` removed its only
bound, and that `bound_ram_tier` is the fix. `0017` already bounds the resident
set, and the resident set was not where the memory was.

# Startup replay stops rooting, and then nothing can be flushed

The node was OOM-killed eleven times. The cause is not in the seam, and it is
not in this fork at all. It is that startup replay runs past the last slot it
can root, and a slot that is never rooted is never flushed out of Agave's
accounts write cache.

Two earlier write-ups in this repo got this wrong, in two different ways. What
they claimed and why it was wrong is at the bottom; this is what the log
actually shows.

## Rooting stopped at 00:33:00, and the heap went with it

Run 11 emitted 144 `accounts_db-flush_accounts_cache` datapoints. They fall into
two eras:

```
00:18:01  roots= 222  flushed  171.4 MB
00:19:34  roots= 229  flushed  186.2 MB
   ...        ~every 6-8 s, ~210 roots, ~180 MB
00:32:47  roots= 222  flushed  222.0 MB
00:32:56  roots= 117  flushed  117.0 MB
00:33:00  roots=   0  flushed  238.8 MB   <- last flush of anything
00:33:47  roots=   0  flushed    0.0 MB
   ...        every 60 s, nothing, for the remaining 18 minutes
```

The write cache was draining perfectly well — 25,591 roots flushed in total —
until 00:33, and then stopped. `jemalloc allocated_bytes` over the same run:

```
00:21:31   16.61 GB
00:31:12   32.30 GB      <- flushing still working
00:40:52   89.97 GB      <- flushing stopped 8 minutes earlier
00:50:33  135.90 GB      <- OOM-killed
```

So the memory is not a leak and not a missing bound. It is the write cache
growing once it has nothing flushable in it, at roughly 3.8 MB per replayed
slot.

## Why rooting stopped

`load_frozen_forks` has exactly two sources of roots:

```rust
if bank_forks.read().unwrap().root() >= max_root {
    supermajority_root_from_vote_accounts(...)      // past the blockstore's roots
} else if blockstore.is_root(slot) {
    Some(&bank)                                     // follow the blockstore
}
```

where `max_root = max(root, blockstore.max_root())`. The first era above is the
second branch: the blockstore had roots up to about slot 476160292, and replay
followed them, 25,591 of them. Then `root()` reached `max_root` and it switched
to the first branch, which never produced anything — the log has **zero** "new
cluster confirmed root" lines.

It cannot produce anything. It ends:

```rust
supermajority_root(&roots_stakes, total_epoch_stake)
    .filter(|slot| migration_status.should_report_commitment_or_root(*slot))
```

and `should_report_commitment_or_root` returns `false` for `ReadyToEnable`,
`AlpenglowEnabled` and `FullAlpenglowEpoch` at every slot. The function's own
comment says why: "Vote state identifies a root by slot only, so it can only be
used to infer TowerBFT roots." Alpenglow roots come from certificates, and
`load_frozen_forks` has none. This node is in `FullAlpenglowEpoch`, epoch 1065,
which the log states at startup.

So past the blockstore's last root, startup replay can never root again. It
replayed another ~10,500 slots anyway, every one of them unrootable,
unflushable, and holding its account writes in RAM until the kernel intervened.
Then it restarted and replayed the same tail again. Eleven times.

None of this is specific to the seam or to authoritative mode. Any Agave node in
the Alpenglow era whose blockstore runs far enough past its last root will do
this. Authoritative mode does not cause it and does not make it worse.

## The fix

Stop startup replay when the root can no longer advance.

`ReplayStage` replays these same slots afterwards with the certificates needed
to root them, so nothing is lost by leaving them: the blocks stay in the
blockstore. And nothing is gained by replaying them first, because the banks it
produces cannot be rooted, cannot be flushed, and cannot be snapshotted.

Patch `0028`. Three pieces:

- `MigrationPhase::can_infer_root_from_vote_state()` — the slot-independent
  question "could `should_report_commitment_or_root` ever say yes?". It has to
  be slot-independent: a caller deciding whether to keep replaying needs to know
  whether the root can *ever* advance, not whether one slot is reportable. A
  test pins it to the function it summarises, so the two cannot drift.
- `ProcessOptions::stop_when_root_cannot_advance` — opt-in, because the two
  callers of `load_frozen_forks` want opposite things. The validator wants to
  stop. `ledger-tool` wants to replay every block it has, which is its whole
  job, and already has `--halt-at-slot` to bound it.
- the break itself, at the loop's existing "fetch more work?" point, beside the
  `halt_at_slot` break that already leaves `pending_slots` non-empty.

What it does not do is let the store settle during startup replay. It still
cannot: a settle is only legal at a slot with a bank snapshot, and startup
replay writes none. That constraint is real and `0026` is what holds it. It just
is not what killed this node — with the fix, startup replay stops close enough
to the last root that the cache never grows far, which is how a node with no
backlog has always behaved.

## Still true, and still worth doing

`docs/deploying-the-node.md` says the blockstore must not overlap the
checkpoint. That remains the operational answer and now has a mechanism behind
it: the overlap is the unrootable tail. Purging the blockstore above the
checkpoint fixes this node today, with or without `0028`.

## What this replaces

`docs/the-ram-tier-lost-its-bound.md` claimed the seam's RAM tier had lost its
only bound and that `0015` removed it. Wrong: `0017` added `bound_residency` on
the read path, and the seam's arena is capped at `RECORD_CAPACITY` records
anyway — single-digit gigabytes, not 132. That document was written against the
pre-`0017` copy of the seam in `patches/route2-read-seam/fork-crate/lib.rs`.

The first version of *this* document then claimed nothing flushed the write
cache during startup replay because `AccountsBackgroundService` is constructed
after `process_blockstore_from_root` returns. Also wrong, and checkably so: ABS
is constructed at `validator.rs:1056` and every `process()` call is at 1165 or
later, it logged "AccountsBackgroundService has started" at 00:17:43, fifteen
seconds before replay began, and it then flushed 25,591 roots. It was running
the whole time and doing its job. It simply had nothing left to flush once
rooting stopped.

What survives from both: the eleven kills, the three attempts and the swap
arithmetic, that throughput was never the problem, and the watcher that counted
with `grep -c` over a log Agave appends to across restarts and so read nine
restarts as one run making progress.

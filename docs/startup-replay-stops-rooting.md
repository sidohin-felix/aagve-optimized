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

`0028` bounds the unrootable tail. It does not bound the rootable part, and that
turned out to matter: deployed on its own, replay reached 5,692 banks at 16.1 GB
of heap and was tracking ~1.4 MB per root toward roughly 45 GB by the
blockstore's last root — more than this box has even with swap. So it was
stopped by hand before it could prove the point the slow way.

## The other half: nothing was asking for a settle

The rootable part is held memory, not leaked memory. It is released by a settle,
and a settle needs a bank snapshot at the root. The machinery for that is not
missing and is not even idle:

```
1038  SnapshotPackagerService::new      constructed before replay
1056  AccountsBackgroundService::new    constructed before replay
1165  process_blockstore.process()      replay runs here
```

`handle_snapshot_requests` flushes the write cache, settles the store and has
the packager write the bank snapshot at the root, in that order — which is the
`checkpoint == newest bank` invariant, held by construction, and what `0026` was
for. All of it was live and willing throughout every OOM.

Nothing was asking. `solana-fastboot.timer` asks every five minutes, but it asks
through the admin RPC, and the admin RPC reads the controller out of
`AdminRpcRequestMetadataPostInit`, which `validator.rs` populates at **line
1817** — after replay has finished at 1165. The journal for last night shows the
consequence once every five minutes, through all eleven runs:

```
admin rpc error: snapshot controller unavailable:
the validator may still be starting up, in which case retry
```

Which is exactly what the seam's own settle-budget message predicted would be
wrong: "something should be asking for a fastboot snapshot and is not."

`0029` asks from `load_frozen_forks`, every 5,000 roots. The controller is
already a parameter there, so it is ten lines and no signature changes — and
startup replay then bounds its own memory instead of depending on a systemd
timer being installed, which a node without that unit would not have.

An earlier revision of this document said a settle was illegal during startup
replay because nothing writes bank snapshots then. That was wrong in the same
way the rest of this file's history was wrong: it reasoned from what was not
happening instead of checking what was wired up.

## Validated on the node, 2026-12-02

Both fixes deployed together. The node reached `ReplayStage` for the first time.

Startup replay, with `0029` asking every 5,000 roots:

```
requesting a fastboot bank snapshot at root 476139701   settled, bank written
requesting a fastboot bank snapshot at root 476144701   settled, bank written
requesting a fastboot bank snapshot at root 476149701   settled, bank written
requesting a fastboot bank snapshot at root 476154701   settled, bank written
requesting a fastboot bank snapshot at root 476159701   settled, bank written
```

Five requests at exactly the interval, five settles committed, and a bank
snapshot at precisely each settled slot — so `checkpoint == newest bank` held
five times running. The heap sawtoothed between 11 and 17 GB instead of
climbing; the first settle took it from 18.0 down to 12.0 GB, the first time
memory had ever gone down on this node. Zero bank hash mismatches throughout.

Then `0028`:

```
startup replay stopping at slot 476160349: root is 476160349, the blockstore
has no root above it, and this migration phase cannot infer one from vote state.
```

`ReplayStage has started` twenty seconds later, and it was freezing banks above
476160349 within the minute — which is what `0030` is about, because `0028`'s
line claimed "0 slots stay in the blockstore" while roughly 10,400 did.

Steady state closes the loop too: once `post_init` is populated the fastboot
timer's request is accepted instead of refused, and a settle landed under
`ReplayStage` at slot 476163706 with its bank snapshot. Catch-up measured at
19.7 slots/s against a cluster advancing ~2.5, so net +17.2.

### What this did not fix

The settle itself is slow and got slower:

```
476139701  337190 records   34.6 s  102.5 us/record
476144701  326135 records  176.0 s  539.8 us/record
476149701  333501 records  145.5 s  436.2 us/record
476154701  322362 records  169.5 s  525.8 us/record
```

The first was fast only because the snapshot load had just warmed those pages.
About 500 µs/record is the honest figure, against a 723.7 µs cold baseline and a
42.4 µs warm one — the ARC is at its full 8 GB cap against a 187 GB store, so
most of a settle's random pre-image reads miss. At ~150 s per settle and a
five-minute timer, steady state spends a large fraction of its time settling.
That is a throughput problem, not a correctness one, and it is the next thing
worth measuring rather than guessing at.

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

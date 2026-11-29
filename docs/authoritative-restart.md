# Restarting in authoritative mode

I told the user this, and it was wrong:

> the store holds accounts but not bank metadata … every restart rebuilds the
> bank from slot 475,287,653 and replays forward, so the gap grows daily.
> Fixing it means teaching the store to checkpoint bank metadata too, which
> isn't built.

Agave already checkpoints bank metadata, and this node's `ExecStop` already
triggers it. The mechanism is **fastboot**.

**But `--no-snapshots` does disable it, and the rest of this section was wrong
about that for a while.** See "What `--no-snapshots` actually costs" below: the
gate is upstream of every line the table cites. The claim cost a 74-minute
store rebuild to discover.

## What fastboot is

A bank snapshot with no archive: the serialized bank — epoch stakes, blockhash
queue, fee rate governor, capitalization, the accounts lattice hash — written
without packaging 180 GB of accounts into a `.tar.zst`.

Four things establish that it survives `--no-snapshots`:

| | where |
| --- | --- |
| `exit` requests one and waits for it | `validator/src/admin_rpc_service.rs:339` |
| it is checked *separately* from the (disabled) intervals | `runtime/src/snapshot_controller.rs`, the `else if request_fastboot_snapshot` arm |
| archiving is explicitly not required for it | `core/src/snapshot_packager_service.rs:371` |
| loadability is a **version file**, not the accounts | `is_bank_snapshot_loadable`, `runtime/src/snapshot_utils.rs:346` |

Bank snapshots live in `<--snapshots>/snapshots/<slot>/`, falling back to the
ledger directory only when `--snapshots` is not given. This node gives it, so
they belong at `/data/solana/snapshots/snapshots/` — **not** under the ledger,
as an earlier version of this document and a first attempt at the `follower-up`
check both had it. Agave calls the subdirectory `BANK_SNAPSHOTS_DIR` and its
name is `snapshots`, so the real path doubles the word.

So a clean `systemctl stop solana` checkpoints the metadata, and the next start
calls `get_highest_loadable_bank_snapshot` and fastboots from it. Restarts do
not replay from the original snapshot slot.

## The gap that is actually real

**An unclean exit writes no fastboot snapshot.** An OOM kill, a `SIGKILL`, a
panic or a power cut leaves nothing newer than the original archive, so the
node falls back to slot 475,287,653 and replays everything since. The further
it has advanced, the worse that is — and a node in authoritative mode on a
box shared with other chains is exactly the sort that gets OOM-killed.

That is a narrower claim than the one I made: it is conditional on *unclean*
shutdown rather than true of every restart. It is still a problem waiting to
happen, because unclean shutdown is not a rare event.

There is no standalone way to ask for one. `request_fastboot_snapshot()` has a
single caller, the exit path, and no admin-RPC method or CLI subcommand exposes
it. With both intervals `Disabled`, nothing requests one periodically.

## The fix, now implemented

`requestFastbootSnapshot` on the admin RPC, an `agave-validator
fastboot-snapshot` subcommand that calls it, and `solana-fastboot.timer`
firing every five minutes. That bounds post-crash replay to roughly 750 slots
at mainnet's ~400 ms, reuses Agave's own serialization rather than duplicating
it in the store, and is shaped like something upstream would accept.

The request-and-wait logic is shared with the exit path rather than copied.
`exit` keeps a 5 s timeout because something is waiting to shut down; an
on-request call allows 30 s because nothing is. The timeout exists at all
because the bank snapshot slot only advances while new roots are being
created, so a stalled node would wait forever — both callers would rather
report a stale slot than hang.

The timer's unit uses `ExecCondition=systemctl is-active --quiet solana`, so a
firing against a stopped node is a no-op rather than a failure, which keeps
`systemctl list-timers` readable instead of full of red.

Rejected alternatives:

* **Teach the store to checkpoint bank metadata.** What I originally proposed.
  It means reimplementing bank serialization and its versioning against a
  moving target, to get what fastboot already produces.
* **Set a snapshot interval instead of `--no-snapshots`.** Archive creation
  reads accounts out of the append-vecs, and in authoritative mode no
  append-vec holds current state, so it would fail or write a snapshot of
  nothing.

It is not applied because the validator binary is about to be used by a queued
autostart on a live box. Swapping it mid-flight would mean the node starting
on a binary nobody chose.

## What remains unverified

Fastboot in authoritative mode has never run. The packager flushes
`snapshot_storages` and disables remove-on-drop so the append-vecs survive a
restart; in authoritative mode that list is empty, so the loop is a no-op and
the accounts come from the store through the `generate_index_from` bypass
instead. That should work. It has not been observed working, and "should" is
how the last several hours' worth of bugs introduced themselves.

## The `place` step that did not work

`follower-up` briefly had a phase that moved the extracted snapshot into
`accounts/run/` and the bank manifest into the `--snapshots` directory,
claiming to spare Agave decompressing the same 127 GB on a cold start. It was
removed, because it could not have worked, for two independent reasons:

* fastboot reads bank snapshots from `bank_snapshots_dir`, which is the
  **ledger** directory — not the snapshots directory the manifest was moved to.
* a bank snapshot is loadable only if it carries a fastboot **version file**
  (`is_bank_snapshot_loadable`), and only Agave's own packager writes one. An
  archive does not contain it.

So the placed manifest would have been ignored, Agave would have rebuilt its
storages from the archive regardless, and the files left in `accounts/run/`
would have been useless at best.

The honest shape of the cost:

| | |
| --- | --- |
| cold start from an archive | rebuild storages: ~181 GB written, ~25 min multi-core. Unavoidable. |
| restart after a **clean** stop | fastboot: no rebuild, no index build |
| restart after an **unclean** exit | back to the archive, and replay everything since |

Which puts the emphasis in the right place: the thing worth engineering is not
pre-placing files, it is making sure a fastboot snapshot exists — hence the
periodic-request fix above.

## What `--no-snapshots` actually costs

The table above is accurate about fastboot's internals and useless, because one
line decides the matter before any of them is reached:

```rust
// validator/src/commands/run/args/snapshot_config.rs
usage: if full_snapshot_archive_interval == SnapshotInterval::Disabled {
    SnapshotUsage::LoadOnly
} else {
    SnapshotUsage::LoadAndGenerate
},
```

`--no-snapshots` sets both archive intervals to `Disabled`, which lands on
`LoadOnly`, which makes `should_generate_snapshots()` false — and that gate
stops every snapshot, an explicitly requested one included. So
`requestFastbootSnapshot` returns, the timer fires, `systemctl list-timers`
looks healthy, and no bank is ever written. The symptom on the box was a
request that timed out, which reads like a slow node rather than a disabled
feature.

### Why that is fatal here, not merely inconvenient

In authoritative mode the store is the durable tier, so it advances on every
flush. The bank's capitalization, lattice hash and blockhash queue come only
from a snapshot. With no snapshot ever written the two describe different
moments from the first flush onwards, and Agave refuses to start:

```
capitalization mismatch: expected: 638407310879519670,
                        calculated: 638407349506301848
```

Measured, with a store at slot 475287705 and the only archive at 475287653. The
message names neither side, and the only recovery was re-bootstrapping the
store from the archive: 74 minutes.

A stock node does not have this problem. Its append-vecs also run ahead of the
last bank snapshot, but the snapshot records exactly which storages belong to
it, so the newer ones are ignored on load. **This store is one collapsed view
keyed by pubkey. It cannot be rolled back to an earlier slot**, so running
ahead of the bank is not something to recover from — it has to not happen.

## The fix

Three parts, because the first alone would still leave the pair out of step.

**1. A mode that generates on request only.**
`SnapshotConfig::new_generate_snapshots_externally()` — `LoadAndGenerate` with
both intervals `Disabled` — already described exactly what was needed, and
nothing on the command line could ask for it.
`--snapshots-on-request-only` does, and `follower-config` exposes it as
`snapshots_on_request_only`, refusing it alongside `no_snapshots` with a
message saying which to keep. Archive generation stays off, which is the point:
archives read accounts out of append-vecs and an authoritative node writes none.

**2. The checkpoint only ever lands on a slot that has a bank snapshot.**
`ShadowAccountSource::settle_through(slot)` is called in
`handle_snapshot_request`, between the forced write-cache flush and the bank's
serialization — the one moment both halves can be pinned to the same slot. The
seam settles there and **nowhere else**: `store` used to settle each slot as the
next one's first write arrived, which is precisely how the store reached
475287705 while the bank sat at 475287653.

Holding costs RAM between snapshots and costs a crash the writes since the last
one, which is what a snapshot interval has always cost.
`AGAVE_STATE_STORE_SETTLE_BUDGET` (default 4,000,000 dirty records) is the
valve: over it, the store settles anyway to bound memory, logs that no bank
describes that slot, and lets `follower-up` refuse the next start with the
reason. It should never fire; if it does, something has stopped asking for
snapshots.

A source that cannot settle returns false, and
`SnapshotError::ShadowSourceNotSettled` aborts the snapshot rather than writing
one that describes a moment the store cannot answer for. A bad pair only fails
on the next restart, which is the worst moment to find out.

**3. `follower-up` refuses an incoherent pair up front.**
Before the four-minute bank rebuild, not after: it compares the store's
checkpoint against the newest archive and against the newest bank snapshot, and
requires the bank snapshot's slot to **equal** the checkpoint. Not "at or
after" — a bank from any other slot disagrees with the store in one direction
or the other. It also warns, on every authoritative start without
`--snapshots-on-request-only`, that this node will not be restartable, because
that is worth saying one run before the damage rather than one run after.

## What remains unverified

Fastboot in authoritative mode still has not run end to end. The packager
flushes `snapshot_storages`; in authoritative mode that list is empty, so the
loop is a no-op and the accounts come from the store through the
`generate_index_from` bypass. That should work, and "should" is how every bug
in this document introduced itself. The test is a restart that does not rebuild
the store, and it has not been done yet.

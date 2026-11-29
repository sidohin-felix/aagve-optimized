# Restarting in authoritative mode

I told the user this, and it was wrong:

> the store holds accounts but not bank metadata … every restart rebuilds the
> bank from slot 475,287,653 and replays forward, so the gap grows daily.
> Fixing it means teaching the store to checkpoint bank metadata too, which
> isn't built.

Agave already checkpoints bank metadata, `--no-snapshots` does not disable it,
and this node's `ExecStop` already triggers it. The mechanism is **fastboot**.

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

Bank snapshots live under the **ledger** directory
(`bank_snapshots_dir: ledger_path`), not the snapshots directory — which is why
deleting a 22 GB ledger to "clean up" would have thrown away the restart path
along with the blocks.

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

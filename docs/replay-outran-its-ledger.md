# The node purged the blocks it still needed

**Status:** diagnosed, not fixed. The box is stuck in a way no restart clears,
and the fix is a decision rather than a patch.

## What happened

Slot 475287741 diverged from the cluster, patch 0019 fixed the cause, and the
fix could not be tested — the slot had been marked dead in an earlier run, and
a dead mark lives in the blockstore, so later runs skipped it rather than
re-executing it. Patch 0020 made `agave-ledger-tool` build again,
`blockstore remove-dead-slot 475287741` cleared the mark, and the node
restarted to replay the slot.

It never got there. Replay sat at the store checkpoint and reported itself
completely idle:

```
total_elapsed_us=1100000  wait_receive_elapsed_us=1100668
repair_stats: []
Refreshing vote Skip(SkipVote { slot: 475287655 })
```

Not slow — starved, with repair asking for nothing. The reason is two numbers
that have to overlap and no longer do:

| | slot |
| --- | --- |
| store checkpoint, where a bank can be built | 475287653 |
| oldest slot the blockstore still has | 475287739 |

Slots 475287654 through 475287738 are gone. The bank has to start at 653
because that is where the store's state is consistent, replay has to go
forward one slot at a time, and the next 85 blocks no longer exist locally.
They will not come back from repair either: the cluster is around 216,000
slots ahead, far outside what peers serve.

## Why the node did it to itself

This node ingests shreds from the live tip while replaying slots from hours
ago. Those are the same blockstore. The ledger holds 215,941 slots, from
475287739 to 475503739 — a window whose *top* follows the cluster and whose
bottom is trimmed to keep that window a fixed size. Replay was below the
bottom, so the cleanup service deleted blocks that replay had not reached yet.

The fixed size is `--limit-blockstore-size 100000000`, and the arithmetic
closes exactly: 100M shreds came to **216,000 slots** on mainnet, against the
215,941 the ledger held. The window was doing precisely what it was told to.

Confirmed again with the node stopped, which is the sharpest form of the
finding:

```
Ledger has data for 215941 slots 475287739 to 475503739
  with 1 rooted slots from 475287739 to 475287739
  and 215940 slots past the last root
```

One rooted slot, at the floor, after sixteen hours. A healthy follower roots
continuously; this one rooted nothing, because it never executed a block. The
counters a monitor would normally watch — shreds inserted, repair requests,
gossip peers — all looked healthy throughout, because they were.

Nothing warned. From the logs it is indistinguishable from ordinary repair
starvation, which is what a node this far behind looks like anyway, and it is
the same shape as the symptom a dead slot produces — a frozen bank, `Skip`
votes on everything after it, and an empty repair queue. That ambiguity cost
two diagnosis cycles tonight: the dead mark and the purge produce the same
picture, and clearing the first revealed the second.

The deeper point is that a verifying follower has two clocks — how far replay
has got, and how far the ledger window has moved — and only the second one is
driven by the cluster. A node that cannot replay faster than the cluster
produces blocks will eventually have its own unreplayed history deleted from
under it. Measured earlier the same night: cluster about 5 slots/s, this node
about 1.1 slots/s when it had blocks at all.

## What this costs

* **Slot 475287741's hash cannot be verified by replay on this box.** The
  mechanism of the 0019 fix is confirmed — the tombstone for the closed ATA
  reaches the store at slot 475287688, where before there was no write at all
  — but the consequence, that 741 then computes
  `AsXrBaRJtQwzUtTZXFT4B9RHFiLYK6bTg5vccmPLZ5sn`, is now unreachable here. It
  would need a store consistent at 740, and the only way back to that is the
  85 blocks that were deleted.
* **The node cannot make progress at all.** This is not "behind"; it is stuck,
  and no restart changes it.
* **There is no bank snapshot to start from instead.** `snapshots/snapshots/`
  is empty, which also confirms the known `fastboot-snapshot` wart: it logs
  `bank snapshot slot is now 475287653` and exits 0 after a timeout without
  writing anything, so systemd reports success for work that did not happen.

## What would fix it

Re-bootstrap from a cluster snapshot near the tip, which discards the store
and rebuilds it — about 74 minutes, and it ends the 741 investigation by
moving past it. That is the operation the gap forces, and it is a deliberate
choice about what to give up, so it is not something to do while nobody is
watching.

Worth doing first, because it is cheap and a re-bootstrap destroys the
evidence: keep the current store directory aside rather than wiping it in
place.

## What to change so it cannot recur

* **Refuse the gap at startup.** `follower-up` already refuses to start when
  the store is ahead of the newest bank snapshot. The mirror of that check is
  missing: if the oldest slot in the blockstore is above the store checkpoint,
  replay cannot bridge it, and the node should say so and stop instead of
  idling indefinitely while looking block-starved.
* **Do not let cleanup outrun replay.** The cleanup service should not purge
  slots at or above the replayable floor. Failing that, set
  `--limit-ledger-size` high enough that the window cannot close on the
  checkpoint, and alert when the margin shrinks.
* **Treat replay rate against cluster rate as a health signal.** Below 1.0 the
  node is not merely failing to catch up, it is on a clock that ends in this
  state.

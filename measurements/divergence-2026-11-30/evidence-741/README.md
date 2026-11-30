# Slot 475287741: what is kept here and why

The node was re-bootstrapped from a snapshot near the cluster tip on
2026-11-30, which discards the state this directory preserves. It is kept
because the 741 investigation cannot be resumed without it, and because a
re-bootstrap destroys the only copy of the evidence.

## The finding

The store's checkpoint was slot **475287653**. The blockstore held
**475287739 to 475503739** -- 215,941 slots, of which exactly **one** was
rooted, the floor itself, and 215,940 were past the last root. Replay needed
the slots between the checkpoint and the floor to build a bank forward. Those
blocks were deleted by the node's own ledger cleanup, which trims the bottom
of a fixed-size window whose top follows the live cluster. The window is
`--limit-blockstore-size 100000000` shreds, which on mainnet came to
**216,000 slots exactly** -- the span above matches it to the slot.

Replay never got above the window's bottom, so cleanup purged blocks replay
had not reached. The node was not behind; it was stuck, and no restart could
move it. The cluster was ~335,000 slots ahead by then, far outside repair.

The seam itself never misreported: `serving=true authoritative=true`, no
`diverged=` line, no `trustworthy=false`.

## What is here, and the one thing worth understanding about it

Two stores existed. Only one of them is irreplaceable, and it is not the one
whose name said "evidence".

| File | What it is |
| --- | --- |
| `store-at-475287705/` | The store as replay left it, checkpoint **475287705**. **Irreproducible.** It is the product of replaying blocks that no longer exist anywhere reachable, so nothing can recreate it. It is also the better of the two resumption points: from here the investigation needs blocks **475287706..475287738**, which is 33 of them, rather than the 85 a store at 653 would need. |
| `snapshot-475287653-Ac92Eq...tar.zst` | The archive the original store was bootstrapped from. Cluster snapshots age out, so this is **not re-downloadable**. It also regenerates a store at slot 475287653 in about two hours, which is precisely why that store was **deleted** rather than kept: it was the reproducible one. |
| `ledger/` | The blockstore with the gap, as the bounds above describe it. Holds everything from 475287739 up, which is the half of the range that survived. |
| `blockstore-bounds-before.txt` | `agave-ledger-tool bounds`, taken with the node stopped. |
| `bootstrap-status-before-rebootstrap.txt` | `follower-up --status` plus the seam's own log lines. |
| `seam-last-summary.txt` | The store opening at its checkpoint, serving and authoritative. |
| `validator.log.stuck-run` | The log of the run that could not move. |
| `validator.log.pre741` | The log around the dead-slot clearing and the restart that followed. |

The previous-run logs that were not evidence of anything -- five validator
logs totalling about 700 MB, mostly trace lines from a diagnostic that had no
per-key budget at the time -- were deleted. Patch `0021` is why that cannot
happen again.

## What would be needed to finish the test

Blocks **475287706..475287738**, against `store-at-475287705/`. They are no
longer on the cluster and no peer serves repair that far back. A warehouse
node's BigTable archive holds them; `agave-ledger-tool` cannot ingest from
there, so it would mean fetching those 33 blocks and inserting their shreds
into a copy of this blockstore. Only then would replay cross 475287741 and
produce a hash to compare against
`AsXrBaRJtQwzUtTZXFT4B9RHFiLYK6bTg5vccmPLZ5sn`.

There is no plan to do this. The directory is kept because the cost of keeping
it is disk and the cost of being wrong about discarding it is the whole
investigation.

The fix for 741 itself (patch 0019) is verified at the mechanism level without
any of this: the tombstone reaches the store at slot 475287688, where before
the patch there was no write at all. What cannot be shown here is the
consequence -- that the slot then computes the cluster's hash. That evidence
now comes instead from sustained replay on the re-bootstrapped node, which
exercises the same bug class on every account closed during replay.

# A settle slower than the snapshot interval kills the node

2026-12-05, from blockchain3's death at 23:25:12 UTC the night before.

This is the first failure of this kind with a complete causal chain in the log,
start to finish, and the chain is arithmetic. It is also, unlike
`votor-skips-a-stale-backlog.md`, entirely inside our own seam: nothing here is
an Alpenglow rule or an Agave defect. We did it.

## The chain

```
23:24:32  flushed 536885 records through slot 477525673 in 640.088348117s
23:25:12  WARN  refusing to commit a checkpoint of slot 477528673 for a batch
                that reaches slot 477529534: the store would hold state from
                after the slot it claims
23:25:12  ERROR the alternative accounts store could not settle at slot
                477528673, so a snapshot taken here would describe a moment it
                cannot answer for. Not taking it.
23:25:12  ERROR Stopping AccountsBackgroundService! Fatal error while handling
                snapshot requests: the alternative accounts store did not
                settle at slot 477528673
23:26:40  Validator exiting
23:30:22  flushed 473174 records through slot 477529534 in 217.013094072s
```

Read it in order:

1. A settle ran for **640 seconds**. Replay does not stop while it runs; the
   write funnel keeps accepting. By the time it finished, the funnel held
   writes through 477529534 — **3,861 slots past** the slot it had just
   settled.
2. ABS then asked for the next snapshot boundary, 477525673 + 3000 =
   **477528673**. That boundary was already *inside* the accumulated batch:
   the funnel was 861 slots beyond it.
3. The store refused, and was right to. Committing checkpoint 477528673 for a
   batch containing 477529534's writes would make the store claim a slot whose
   state it has already moved past. `0015`/`0026`/`0033` exist to make that
   impossible, and they worked.
4. ABS treats a refused settle as **fatal**. It stopped. The validator exited.
5. On the way out the pending batch flushed and committed — checkpoint
   **477529534**, while the newest bank snapshot was **477525673**. Checkpoint
   above the newest bank is the one state the node cannot start from.
6. `follower-up` saw that on restart, dropped the store and rebuilt from the
   archive. The automation worked: no human was needed. It cost ~80 minutes of
   rebuild plus the catch-up.

So the correctness guard did its job, the restart automation did its job, and
the node still died and had to be rebuilt — because step 4 converts a
recoverable disagreement into process death, and step 5 then poisons the
restart.

## The condition, as a number

Death happens when replay crosses the next snapshot boundary while the current
settle is still running:

```
settle_seconds x replay_slots_per_second  >  snapshot_interval_slots
```

The final settle: `640 s x ~6 slots/s = 3,861 > 3,000`. Dead.

Every settle of that run, from the log:

| completed | records | through slot | seconds |
|---|---|---|---|
| 21:15:46 | 390,788 | 477474672 | 107 |
| 21:25:13 | 355,494 | 477477672 | 333 |
| 21:41:55 | 369,852 | 477483672 | 450 |
| 22:50:34 | 333,049 | 477516672 | 221 |
| 23:00:30 | 573,519 | 477519672 | 420 |
| 23:12:00 | 869,973 | 477522673 | 440 |
| 23:24:32 | 536,885 | 477525673 | **640** |

Two things in that tail matter.

**It is self-reinforcing.** A slow settle lets the funnel accumulate past the
boundary, so the next batch carries more than one interval's writes, so it
settles slower still: 333K records, then 573K, then 869K, with durations 221 s,
420 s, 440 s, 640 s. The interval never changed — 3,000 slots throughout — so
those record counts are the batch swallowing more than its interval. The spiral
runs until a batch overruns a boundary, and then the node is dead. The last
four settles are the whole spiral.

**Catching up fast is what kills you.** The inequality has replay rate on the
wrong side. A node at the tip replays at the cluster's own ~2.5 slots/s, so a
324 s settle spans 810 slots and there is a 4x margin. A node catching up at 8
slots/s has 375 s of wall clock per interval against settles that already take
220-640 s, and the margin is gone. The node that is behind, racing to get back,
is the node that dies — which is the opposite of the intuition, and it explains
why this keeps happening during catch-up and never at the tip.

## blockchain2 is in that regime right now

At 23:50 UTC it was replaying at ~6.4 slots/s with settles of 310-324 s:
`324 x 6.4 = 2,074` against 3,000. It survives with about a 30% margin, and the
margin is not a safety property — it is one traffic spike in the batch away
from the spiral above. Its settles are *already* 310-324 s, which is where
blockchain3's were an hour before it died.

## What the fix is not

Not a bigger snapshot interval. That buys margin and nothing else: the spiral
still exists, it just takes longer to close, and a larger interval means more
slots lost when a rebuild does happen.

Not back-pressure on the funnel. Stopping replay until the settle finishes is
correct and would make the node miss its 400 ms budget on every slot of a
settle — trading this death for the votor one in
`votor-skips-a-stale-backlog.md`.

## What the fix probably is

**ABS should not dictate the slot.** The disagreement in step 3 is real but it
is not a failure: the store knows exactly which slot it *can* settle at — the
maximum slot in the batch it is about to commit — and that slot is always at or
ahead of the boundary ABS wants. Settling there and having ABS package the bank
at *that* slot leaves checkpoint and bank equal, which is the invariant
`follower-up` enforces, and loses nothing: a snapshot 861 slots later is as good
as one at the boundary.

That turns step 4 from process death into a slightly-late snapshot, and step 5
cannot happen because the bank and the checkpoint are taken at the same slot by
construction. It is also strictly less code than it sounds: the refusal already
computes both slots in order to refuse.

Open, and the reason this is written down rather than patched tonight:

- Does anything downstream require the bank's slot to be the requested
  boundary? Incremental snapshot archives are named for the full archive's slot
  and their own, so a non-round slot looks harmless, but this needs checking
  against `snapshot_utils` before anyone writes the patch.
- Where does the 3,000 come from? The 3,000-slot figure in this document is
  *observed* — bank snapshot directories 3,000 or 3,001 slots apart, and ABS
  asking for 477525673 + 3000 — not configured. The unit passes
  `--snapshots-on-request-only` and no interval flag at all, so whoever is
  requesting on that cadence is either an Agave default or our own settle path
  requesting it. Which one it is decides whether "raise the interval" is even
  a lever, so it is the first thing to check tomorrow.
- Why did the settles slow down at all? 869,973 records in 3,000 slots is 2.5x
  the run's own normal, and until that is explained the spiral has a cause we
  only see the second half of. This is the question `collect.csv` was started
  to answer, and it is now a sharper question than "does replay track the ARC
  hit rate": it is **what makes a settle take 640 s instead of 220 s**.

## Why this was not seen before

The refusal is a `WARN` that had never fired on either host — one occurrence in
60 MB of blockchain3's log and zero on blockchain2. Nothing watched for it,
because until it fired there was no reason to think ABS could kill the process
over a settle slot. It is in the collectors and the alarm watcher now.

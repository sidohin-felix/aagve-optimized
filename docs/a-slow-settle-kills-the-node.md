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

## It happened again 93 minutes later, on the other host, in the same slots

blockchain2 died at 00:58:21 UTC with the identical chain — refusing a
checkpoint of 477527475 for a batch reaching 477528899, ABS stopping, the
validator exiting. Its settles:

| completed | records | through slot | seconds |
|---|---|---|---|
| 23:42:32 | 324,651 | 477497474 | 324 |
| 23:57:07 | 370,948 | 477503474 | 321 |
| 00:21:55 | 354,024 | 477512475 | 334 |
| 00:27:21 | 340,004 | 477515475 | 249 |
| 00:34:03 | 454,364 | 477518475 | 245 |
| 00:46:03 | 761,391 | 477521475 | 445 |
| 00:57:28 | 720,846 | 477524475 | **553** |

Ninety minutes of 310-360 s settles at 320-400K records, then the record count
roughly doubles and the duration follows it over the edge. Exactly
blockchain3's shape.

**And it is the same slots.** The two hosts are independent machines that died
93 minutes apart, but their heavy batches cover overlapping slot ranges:

- blockchain3: 477519672-477522673 carried **869,973** records
- blockchain2: 477518475-477521475 carried **761,391** records

against a run-normal of ~340,000 per 3,000 slots on both. So the trigger is not
a property of either host, its cache or its disk: **mainnet wrote roughly 2.3x
the usual number of accounts in slots ~477518000-477525000**, the settle time
followed, and both nodes crossed the inequality within a few thousand slots of
each other. blockchain3 died at 477528673 and blockchain2 at 477527475 — both
just past the burst.

That makes this a headroom bug, not a tuning one. The seam had no margin for a
traffic burst while catching up, and mainnet supplies traffic bursts.

It also leaves one prediction worth checking, which is running by itself
tonight: blockchain3 finished rebuilding at 00:47 UTC and has to replay that
same slot range again. If it dies at roughly 477527000 for a third time, the
burst is confirmed as the trigger and nothing else needs to be argued.

## Records are the trigger, but not the whole of the duration

Worth being precise, because it bears on whether a warm cache matters. Across
blockchain2's run the duration is a poor function of the record count in the
normal range — 340,004 records took 249 s while 454,364 took 245 s — and the
two heavy batches invert it outright: 761,391 records in 445 s, then 720,846 in
553 s. Fewer records, 24% longer.

So the record count is what moves a settle from ~320 s to ~450-550 s, and
something else modulates it by about 1.5x on top. That second factor is what
`collect.csv` was started to find, and the question is now sharp: with records
and duration logged side by side every minute, the residual after dividing out
the record count is the thing to correlate with the ARC hit rate.

## blockchain2 was in that regime, and this is what it looked like

Written at 23:50 UTC, an hour before it died, and left here unedited because
the estimate was right for the wrong reason:

> At 23:50 UTC it was replaying at ~6.4 slots/s with settles of 310-324 s:
> `324 x 6.4 = 2,074` against 3,000. It survives with about a 30% margin, and
> the margin is not a safety property — it is one traffic spike in the batch
> away from the spiral above.

It was one traffic spike away, and the spike arrived 68 minutes later. What the
estimate missed is that the spike was already visible in blockchain3's log at
the time of writing, in the same slots, so this was predictable from the data
in hand rather than a lucky guess about the future.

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

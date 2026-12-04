# A follower cannot replay a backlog Alpenglow has already timed out

**Status:** diagnosed, not fixed, and probably not ours to fix. The recovery
used here was a re-bootstrap; a blockstore purge may be enough and is untested,
see **The recovery**. This is recorded because the symptom looks exactly like
two failures we *have* fixed, and the usual diagnosis sends you the wrong way.

## Why this one needs its own page

`replay-outran-its-ledger.md` records a node that was starved because the
blocks it needed had been purged: the store's checkpoint had fallen below the
blockstore's lower bound, and the two numbers not overlapping *was* the
diagnosis. `dist/DEPLOY.md` encodes that test — compare `checkpoint_slot`
against `agave-ledger-tool bounds`.

On 2026-12-04 the node was stuck with the same outward shape and **the numbers
overlapped fine**:

```
store checkpoint                     477444529
Ledger has data for 144457 slots     477324879 to 477469462
  with 120611 rooted slots           477324879 to 477445625
```

Every block from the checkpoint to the cluster tip was on disk. Nothing was
purged, nothing was missing, and the node still could not advance one slot in
35 minutes. So the bounds check passes and tells you nothing, which is the
trap: it is a test for one cause, not a test for being stuck.

## What actually happened

Replay stopped at the blockstore's last root, which is `0028` working as
designed, and handed off correctly:

```
17:33:08 startup replay stopping at slot 477445625: root is 477445625,
         the blockstore has no root above it
17:33:08 ReplayStage has started
17:33:08 new fork:477445626 parent:477445625 root:477445625
17:33:08 Alpenglow: Setting tick height for slot 477445626 to 30556520127
```

The bank for the next slot was built. One second later votor threw it away:

```
17:33:09 TimeoutCrashedLeader 477445626
17:33:09 Voting skip for 477445626
17:33:09 Timeout  477445626
17:33:24 timeout_listener: bank (slot: 477445626) got stale,
         returning scheduler (id: 0)
```

Slot 477445626 was about two and a half hours in the past. Its Alpenglow
wall-clock deadline had expired long before the bank existed, so votor timed it
out on sight, voted skip, and fifteen seconds later the scheduler handed the
bank back unreplayed. The same thing then happens to every slot in the
backlog, because every one of them is stale by the same argument.

That the replay loop had nothing to do is visible in its own counters — it is
not short of shreds and not busy:

```
wait_receive_elapsed_us=617618      <- 0.6 s per pass, idle
replay_active_banks_elapsed_us=121
generate_new_bank_forks_elapsed_us=836
```

and in the threads, where `solReplayStage` had burned 287 s of CPU on
bookkeeping while **every** transaction worker sat at exactly zero:

```
solReplayStage   state=S cpu=28718
solReplayVer0..6 state=S cpu=0
solReplayHash0..3 state=S cpu=0
```

No transaction was executed at all.

## Why the other way out is also closed

The node's remaining route forward is to switch to the certified tip, which
Alpenglow is continuously asking it to do. That request is declined, by us:

```
declining a switch to block 477467963 -- 22338 slots above the root 477445625,
which is more than 1024 ancestors to walk; keeping the request
```

`MAX_SWITCH_ANCESTORS` is not the bug, and raising it does not help. The switch
needs block `b` *and every ancestor back to a replayed one*, so a switch 22,338
slots ahead needs the whole chain repaired first; the bound only stops the
replay loop from being eaten by an ancestry walk that cannot succeed, which is
the problem it was written for (`process_switch_bank_events` was 43–95% of the
loop before it). Removing the bound buys a slower version of the same deadlock.

Repair will not close it either. Over 780 requests sampled, the lowest slot it
ever asked for was `477456504` — never once the 10,878 slots between the root
and there — and orphan repair, the only mechanism that walks a hole backwards,
reported `orphan-count=0` in 764 of 771 samples. Repair tracks the heaviest
fork, and the heaviest fork is the tip.

So: votor skips the backlog because it is stale, the switch to the tip is
unreachable because the backlog is unrepaired, and repair ignores the backlog
because the stake weight is at the tip. Stable, and not a race.

## How it got far enough behind to matter

This is the part worth keeping, because it is ours.

A lost write at 16:45 stopped the store serving. In authoritative mode there is
no accounts index to fall back on, so replay halted — and **nothing died**. The
node went on ingesting shreds, finalising blocks and answering RPC for 32
minutes, so every external check said healthy. By the time anyone looked, the
gap was past the point any restart could recover.

`0047` fixes the lost write. It does not fix this, and it never got the chance
to run: the node was already too far behind to restart into.

The real lesson is the 32 minutes, not the index. `lose_track` leaves a node
running in a state it cannot recover from, and that converts a recoverable
bug into a re-bootstrap. A node whose replay is dead should exit and let
systemd restart it, while the gap is still small enough to replay. See
**open problems** below.

## Diagnosing it next time

In order, and the first three are cheap:

1. `bank frozen` not advancing while shreds still arrive → replay is dead, not
   slow. Everything outward-facing lies in this state.
2. Replay worker threads at zero CPU (`solReplayVer*`, `solReplayHash*`) →
   nothing is being executed, so it is not a throughput problem.
3. `Voting skip` / `Timeout` / `got stale, returning scheduler` on the slot just
   above the root → this failure. Stop here; the bounds check will pass.
4. Only if 3 is absent: compare `checkpoint_slot` against
   `agave-ledger-tool bounds` for the purged-blocks failure instead.

## The recovery

A fresh bootstrap near the tip — `dist/DEPLOY.md`, "Re-bootstrapping from the
tip". A newer snapshot alone cannot fast-forward the bank: in authoritative
mode the store *is* the state, so the bank and the checkpoint have to be the
same slot, which means rebuilding the store from that same snapshot.

**But try purging the blockstore above the root first.** This page originally
said there was no cheaper path, and the numbers do not support that:

| | gap at node start | outcome |
| --- | --- | --- |
| 2026-12-04 morning, after a bootstrap | ~19,750 slots | caught up, tip in 68 min |
| 2026-12-04 afternoon, after a restart | ~21,000 slots | wedged, 0 slots in 35 min |

Those are far too close together for the distance to be what decides it. A node
19,750 slots behind replayed its way to the tip at up to 18 slots/s the same
day. So "too far behind to catch up" is the wrong model.

What differed is the **blockstore**, not the gap:

- In the morning the blockstore was freshly fetched and empty above the root.
  Repair requested root+1, got it, replay froze it, the root advanced, and the
  loop turned. Every block arrived in order and was replayed on arrival.
- In the afternoon the blockstore held 144,457 slots, 120,611 of them rooted,
  and roughly 22,000 **unrooted blocks already sitting above the root** — put
  there by the 32 minutes of shred ingestion while replay was dead. Repair
  therefore never asks for them (it already has them) and votor skips them
  (they are stale), so nothing drives replay forward at all.

If that reading is right, `agave-ledger-tool purge <root+1> <max>` followed by a
restart puts the node back in the morning's configuration for the cost of a
purge rather than a two-hour re-bootstrap, and repair walks forward from the
root as it did then.

**This is a hypothesis, not a result.** It was not tested on 2026-12-04 —
blockchain3's blockstore had already been wiped by the time the contradiction in
the two numbers was noticed. Test it the next time this happens, before
committing to the long path, and record what it does here.

## Open problems

**A dead replay should be fatal.** The highest-value fix available here is not
in the index at all: a watchdog that exits when no bank has frozen for some
minutes while shreds are still arriving. Restarting at a 2,000-slot gap is
routine; at 22,000 it is a re-bootstrap. The whole cost of 2026-12-04 was the
32 minutes between those two numbers.

**`lose_track` is too quiet.** It logs an error and leaves the node up. In
authoritative mode it has already decided the store cannot be trusted, which
means replay cannot proceed, which means the process is finished — it should
say so by exiting.

**Whether a follower should skip stale slots at all** is an Alpenglow question
rather than one about this fork. A voting validator must not vote on a slot
whose deadline has passed; a non-voting follower replaying history has no such
constraint, and `NonVoting` is already in the log on every one of these. That
distinction may not exist in votor yet.

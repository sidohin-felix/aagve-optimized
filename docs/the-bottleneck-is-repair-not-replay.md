# The first live profile: repair is the bottleneck, not replay

Every throughput number before this one was measured during
`load_frozen_forks` -- startup ledger processing, replaying blocks already in
the blockstore. 0.248, then 1.164 after the read-cache fix, then 1.465 with
`primarycache=all`, then 2.517 as the cache warmed. All of them are real, and
none of them is live replay.

This is the first measurement taken with `ReplayStage has started` in the log.

## The headline

Live, the node moved **38 banks in 123 seconds -- 0.31 slots/s**, against a
cluster advancing at 4.87. That looks catastrophic next to the 2.517 measured
at startup, and it is not a regression. It is a different bottleneck.

A `perf` profile of 108,676 samples and a per-thread CPU breakdown say where
the time goes:

```
solRepairSvc      96.6%     <- one thread, pegged
solBlockIdRep     87.0%     <- one thread, nearly pegged
solScHandleV00-03  ~48% each (4 threads)
solWinInsert       31.7%
solRetransmit01-11 ~14% each (11 threads, ~157% total)
```

**No replay thread appears in the top 20.** `solReplayStage`, eight
`solReplayVer` and four `solReplayHash` threads all exist and are all nearly
idle. Of 207 threads, 5 to 11 are runnable at any instant, and the process
draws 760% of the 1600% available.

The node is not replay-limited. It is limited by a single saturated repair
thread.

## Why, and why it is structural

`--follower`'s own help text explains the design: the node "keeps receiving
blocks over Turbine instead of having to repair every one of them." That holds
at the tip. It does not hold for history -- Turbine delivers current slots and
nothing else, so a backlog can only be closed by the repair service.

This node started 57,000 slots behind. Every one of those slots has to be
asked for, and the asking is single-threaded.

So the gap does not close. The cluster adds 4.87 slots/s and repair returns
0.31, which means the node falls further behind every second it runs. No amount
of replay throughput fixes that, because replay is already waiting.

## What the profile says about the store

Nothing, which is the point. MDBX, `StateStore`, `ColoredIndex`, `RecordSlab`,
the lattice hash and the BPF VM are all **absent from the top 30 symbols**. The
device backing the store ran at 8.8 MB/s read and **8.6% utilisation** -- 91%
idle.

The colored-pointer store is not the bottleneck, at either tier. That is worth
stating plainly after a day spent tuning it: `primarycache` was worth 26%, and
every other storage knob measured neutral, because storage stopped being the
constraint some time ago.

## The two things that do cost CPU and need not

* **Turbine retransmit: ~157% of a core across 11 threads**, dominated by
  `WeightedShuffle::shuffle` over ChaCha8 (13.69% + 5.69% + 0.63% of all
  samples). This node does not need to retransmit anything to anybody. It is
  the single largest CPU consumer in the profile and it is pure overhead for a
  verifying follower.

* **Page faults and allocation: ~9.6%** in `clear_page_erms`,
  `do_anonymous_page`, `handle_mm_fault` and lruvec accounting. Consistent with
  `AccountRecord { data: Box<[u8]> }` allocating per record.

Neither is the binding constraint today, because the binding constraint is one
thread that cannot be made to go faster by freeing cores. Recording them as
known costs, not as fixes.

## What actually makes this node viable

The gap is made of startup latency, and startup latency is now mostly fixable.

From `systemctl start` to `ReplayStage has started` took **2,401 s (40
minutes)**:

| phase | cost |
|---|---|
| snapshot untar | 234 s |
| storage rebuild (258,185 storages, later skipped anyway) | included above |
| `generate_index` scan of 1.24 billion records | **2,095 s** |
| the rest | ~70 s |

The scan is the one fixed today, and it was 87% of the startup. Removing it
takes startup from 40 minutes to roughly 5, which at 4.87 slots/s is the
difference between arriving 11,700 slots behind and arriving 1,460 behind.

After that the dominant contributor to the gap is the bootstrap itself (~55
minutes for the 188 GB pair), not the start.

## The honest state of the 5 slots/s question

Unchanged by tonight, and now better bounded:

* Replay throughput with blocks already local: **2.517 slots/s** measured, needs
  roughly 2x. Still unexplained, and this profile does not explain it either,
  because replay was never the active work while it ran.
* Live, from a cold start 57,000 slots behind: **0.31 slots/s**, repair-bound.

Measuring replay's ceiling needs blocks in hand -- either `load_frozen_forks`
over a populated blockstore, or a start whose snapshot is close enough to the
tip that Turbine is feeding it. A profile taken while `replay_active_banks` is
saturated *and* the backlog is small is the measurement still owed.

## Corrections

An earlier reading of `replay-loop-timing-stats` showed
`wait_receive_elapsed_us` at 99.97% of the loop and
`replay_active_banks_elapsed_us` at 1 microsecond, and was reported as replay
being starved. That was a startup transient, taken within three minutes of
`ReplayStage` opening. It inverted shortly after -- 3,446,838 of 3,462,000 us
in `replay_active_banks` -- and the profile above was taken after the
inversion.

A hypothesis that the blockstore held a stale island of slots ending at
475704576, orphaning repair, was checked and is false:
`load_frozen_forks() bank forks root: 475887301, latest root from blockstore:
475887301`. The two agree exactly. No purge was needed and none was done.

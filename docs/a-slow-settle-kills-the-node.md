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

**The prediction was tested the same night, and it holds.** blockchain3
finished rebuilding at 00:47 UTC and replayed the same range again:

```
02:23:34  recs=476711   slot=477516671  secs=335
02:36:35  recs=1063024  slot=477521671  secs=476
```

213 records per slot across 477516671-477521671, against 95-105 for every
interval before it. Three independent runs, two hosts, all three measuring the
same ~2.1-2.3x density in the same slots. The burst is not a hypothesis any
more.

And blockchain3 *survived* it, which is the part that matters: `476 s x 8
slots/s = 3,808`, under its 5,000-slot interval. With the 3,000 the two dead
runs used it would have needed 3,808 > 3,000 and died there too. So the only
difference between surviving that burst and being rebuilt by it was the
interval — which is the two-walls model making a correct prediction about a
case it was not derived from.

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

## The other wall: the same slow settle also OOMs the node

blockchain3 was OOM-killed at 01:59:11 UTC, anon-rss 29.6 GB, and restarted
*cleanly* — checkpoint 477506671 agreed with a bank, so `follower-up` handed
straight back to the validator with no rebuild. A different death, and a much
cheaper one. But it is the same cause.

Agave's accounts cache holds every slot that has not been flushed, and in
authoritative mode only a settle drains it. Measured on blockchain3 at 02:4x,
while catching up:

```
accounts_cache_size num_slots=2335i total_size=21236570109i
accounts_cache_size num_slots=2495i total_size=22637844898i
```

**8.75 MB per slot**, growing linearly, drained only at a settle. So the peak
is `interval x 8.75 MB`:

| interval | peak accounts cache |
|---|---|
| 3,000 slots | 26 GB |
| 5,000 slots | **44 GB** |

The host has 61 GB of RAM and 54 GB of swap, but MDBX mmaps a 526 GB store and
needs page cache to be anything other than a disk, so the anon-memory headroom
is far smaller than 115 GB. At the kill, **both swap devices were full** —
`md0` 32,488,396 of 32,488,444 kB, `/swap` 23,861,088 of 25,165,820 — and there
is no cgroup limit on the unit (`MemoryMax=infinity`), so this was the machine
genuinely out of memory, not a quota.

## The two walls, and why they close

Put the two constraints together. Let `I` be the snapshot interval in slots:

```
settle_seconds x replay_slots_per_second  <  I       (or ABS kills it)
I x 8.75 MB                               <  headroom  (or the OOM killer does)
```

The first wall pushes `I` up, the second pushes it down, and both are measured:

- At a 335 s settle and 6 slots/s, the first wall needs `I > 2,010`.
- At a 640 s settle and 8 slots/s — the settle that killed blockchain3 — it
  needs `I > 5,120`.
- The second wall, with roughly 40 GB of anon headroom, needs `I < 4,500`.

So with healthy settles there is a window, about 2,000-4,500 slots, and the
3,000 both dead runs used sits inside it. **A slow settle closes the window
entirely**: at 640 s and 8 slots/s the first wall needs more than 5,120 and the
second allows less than 4,500, and no interval exists. The node is then dead
whichever way it is tuned — ABS if the interval is small, the OOM killer if it
is large.

That is the real answer to "what is the fix", and it is not a knob. Tuning the
interval moves the node between two failure modes; it does not get it out from
between them. Either the settle has to keep up with replay, or the accounts
cache has to be drained independently of the snapshot boundary so that
"settle" and "snapshot" stop being the same event.

It also explains the thing that has been puzzling all along — why a node that
is behind cannot catch up, while a node at the tip is stable for days. At the
tip, replay runs at the cluster's 2.5 slots/s, the first wall needs only
`I > 1,600`, and the window is wide. Catching up at 8 slots/s narrows it until
one slow settle shuts it.

## The interval is not fixed, and we are the ones choosing it

The two dead runs settled every 3,000 slots. The run after the rebuild settles
every **5,000** — 477476671, 477481671, 477486671, and so on, before and after
the OOM restart, so it is a property of the run and not of the restart. Nothing
in the unit asks for either: Agave logs `full snapshot interval: disabled,
incremental snapshot interval: disabled` on every start, so the periodic
snapshot machinery is off and **the requests are coming from our own seam**.

Which means the number that decides which wall a node dies against is one we
pick, apparently without meaning to, and it changed by 67% between two runs of
the same binary on the same host. Finding where it comes from is the first job
tomorrow, before any discussion of the fix: it is both the explanation for why
blockchain3 traded an ABS death for an OOM death, and the only lever currently
in reach.

## What the fix is not

Not a bigger snapshot interval. Measured, it does not even buy margin: it
trades the ABS death for the OOM death, which is what blockchain3 did tonight
when its interval went from 3,000 to 5,000. The spiral also still exists, and a
larger interval means more slots lost when a rebuild does happen.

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

## The recovery that produced an unusable node

blockchain2's rebuild finished at 02:23:42, the shadow source supplied the
index in 14 seconds, ReplayStage started at 02:29:56 — and ten minutes later it
had frozen **zero** banks. Measured twice a minute apart: `bank frozen:
477464471` both times, one replay thread busy, `repair_stats: []` every two
seconds, and shreds arriving at 477611444. That is the wedge in
`docs/votor-skips-a-stale-backlog.md`, and by its own rule it is not worth
investigating: the node cannot obtain the blocks it needs, so it is a
re-bootstrap.

The reason it got there is ours, though, and it is a one-line gap.

`boot-follower` decides like this:

```
no checkpoint, archive   -> exec follower-up. It bootstraps from it.
no checkpoint, no archive-> fetch one, then exec follower-up.
```

There is **no staleness check on the archive**. blockchain2's on-disk archive is
`snapshot-477464471`, which the cluster passed at about 22:40 UTC. When the
00:58 death emptied the store, `boot-follower` dutifully rebuilt from that
archive — 80 minutes of work — and landed the node **147,029 slots** behind the
tip, which is a guaranteed wedge. Then it started the validator, which wedged.

The tolerance is not a matter of taste; Agave already names it. `boot-follower`'s
own comments mention `--maximum-local-snapshot-age` of 2,500 slots, which is
the point at which Agave considers a local snapshot too old to boot from and
fetches a fresh one. We pass `no_snapshot_fetch=true` during a bootstrap, which
turns that judgement off, and nothing of ours replaces it. 147,029 against a
2,500-slot tolerance is 59x over.

So the automation did exactly what it was told and produced an unusable node,
and it will do it again on the next empty store unless the archives go too.
What it needs is the check Agave already has: before bootstrapping from an
archive on disk, compare the archive's slot against the cluster tip and fetch a
fresh one if it is more than a few thousand slots behind. That is a
`boot-follower` change, not a seam change, and it is the cheapest fix of
anything in this document.

### What blockchain2 needs, concretely

It is wedged and will stay wedged; nothing degrades further by leaving it. The
fix needs the unit stopped, which is yours to run:

```
sudo systemctl stop solana
sudo find /data/solana/state-store -mindepth 1 -delete
sudo rm -f /data/solana/snapshots/*.tar.zst
sudo systemctl start solana
```

The `rm` of the archives is the part that matters: without it `boot-follower`
finds `snapshot-477464471` and rebuilds the same wedge. With it, it takes the
fetch path, pulls a current snapshot, and brings the node up unattended — about
two hours. Everything else about the empty-store path is already automatic.

## What was done about it: E and F

Two changes, chosen because each deletes a whole class of cost rather than
arguing with the mechanism. Neither touches the settle itself, so the crashes
in the table above can still happen — they just stop being expensive.

### F: an orderly exit must not settle (`0049`)

The poison was one line in `Drop for StateStoreSource`:

```rust
let slot = self.last_slot.load(Ordering::Relaxed);
if slot > 0 { let _ = self.flush_through(slot); }
```

A settle commits a checkpoint at the slot it is handed. `last_slot` is the
newest slot ever written, which is far past the last slot ABS packaged a bank
for. So every orderly exit committed a checkpoint above the newest bank — the
one state a node cannot start from.

**The night's crashes separate cleanly along exactly that line, which is as
close to a controlled experiment as production gets:**

| exit kind | destructor runs? | crashes | outcome |
|---|---|---|---|
| ABS fatal → `Validator exiting` | **yes** | 23:25, 00:58, 03:39 | checkpoint above bank → **rebuild**, 3 x ~80 min |
| OOM → SIGKILL | **no** | 01:59, 02:52 | checkpoint at a settle slot → **clean restart**, ~10 min |

The two clean restarts came up at checkpoints 477506671 and 477521671, and both
are settle slots from that run's own log. Being killed was strictly better than
exiting politely. `0049` makes the polite exit behave like the kill: it logs
what is being left and commits nothing.

Nothing is lost. MDBX is transactional, so the store on disk is already
consistent with its last committed checkpoint; the RAM tier's dirty records are
dropped and their slots replayed again from the blockstore. The price is
re-replaying up to one snapshot interval — 3,000 to 5,000 slots, six to ten
minutes — instead of rebuilding for eighty.

It does not fix the millisecond window `0048` already guards, where a settle
commits and the process dies before ABS writes the matching bank. That one is
unavoidable here. What goes away is the systematic case: every orderly exit
poisoning its own restart.

### E: an archive too old to boot from is worse than none

`boot-follower` bootstrapped from whatever full archive sat on disk, with no
age check, which is how blockchain2 spent 78 minutes rebuilding itself into a
wedge. It now reads the cluster slot, compares it against the archive's own
slot, and discards the archive and fetches a current one when the gap exceeds
`MAX_ARCHIVE_AGE_SLOTS` (25,000).

The threshold is not Agave's 2,500. A bootstrap takes about 80 minutes, during
which the cluster moves ~12,000 slots, so 2,500 would reject even the archive
just downloaded. The evidence brackets it instead: blockchain3 came up 108,714
slots behind this night and replayed forward normally, blockchain2 at 147,029
did not, so 25,000 sits above the unavoidable drift and far below anything
observed to wedge.

It fails open with a loud line when the cluster slot cannot be read — holding a
node down on a transient RPC failure is the worse trade — and it is only
consulted on the empty-store path, so an ordinary restart makes no network
call. Tested against blockchain2's actual archive (discards both files and
takes the fetch path), a fresh archive (kept), no archive, and a store with a
checkpoint (untouched).

## The bank-loadability discrepancy, resolved

Worth recording because it was flagged as a blocker for both changes and turned
out to be neither tool being wrong.

At the 23:25 crash `follower-up` printed "newest bank 477471671" while
`store-bank-recover` measured 477525673. They do not disagree about the rule.
`follower-up`'s condition is

```rust
checkpoint > archive_slot
    && newest_bank_snapshot_slot(...).is_none_or(|bank_slot| bank_slot != checkpoint)
```

which is the same "the newest bank must EQUAL the checkpoint" rule
`store-bank-recover` applies. The message simply prints `archive_slot` under
the label "newest bank", so the number in the log was the incremental archive's
slot and never the bank's. Both tools agreed the store was unbootable; only the
log lied about why.

Two things are still worth fixing, neither urgent and neither done here:

- The label. It sent this investigation down a false path for a while, and it
  will do it again.
- `newest_bank_snapshot_slot` takes `max()` of the numeric directory names and
  does not check for the `version` file, which is what
  `is_bank_snapshot_loadable` keys on and what `0033` shipped twenty-six
  unloadable bank snapshots over. It can therefore count a bank Agave would
  refuse to boot — the opposite error from the one seen tonight, and still an
  error.

## Where the snapshot interval comes from: two constants, both ours

This was listed as the highest-priority unknown for most of 2026-12-05, on the
grounds that `0050` made the interval the only bound on the accounts cache and
nobody knew what set it. It has an ordinary answer, found by reading the
requester rather than reasoning about it.

`snapshots_on_request_only` makes `should_generate_snapshots()` false, so
`snapshot_controller` reports both periodic intervals as `Disabled` -- which is
what the startup line says on every boot. The only remaining path is a
**fastboot** request, and two places ask for one:

| requester | constant | in use when |
|---|---|---|
| `core/src/replay_stage.rs:471` | `FLUSH_EVERY_ROOTS = 3_000` | live replay, tracking the tip |
| `ledger/src/blockstore_processor.rs:2063` | `FASTBOOT_REQUEST_EVERY_ROOTS = 5_000` | startup replay, catching up from the blockstore |

That is the whole of the 3,000-vs-5,000 puzzle. The runs that settled every
3,000 slots were in live replay; the run that settled every 5,000 was catching
up from the blockstore. Their slots even carry different residues -- `...672`
against `...671` -- because they are different series, which is the detail that
gave it away.

Neither constant overshoots. The live requester logs its own spacing and the
log holds **70 requests at exactly 3,000 roots and 3 at 3,001**, so the earlier
theory that sparse roots were stretching the interval is wrong.

### What that settles about the cache ceiling

The ceiling `0050` left in place is therefore a known constant per phase, not
an unknown and not unbounded:

```text
  catching up   5,000 slots x 8.75 MB  =  ~44 GB
  at the tip    3,000 slots x 8.75 MB  =  ~26 GB
```

against 61 GB of RAM and 130 GB of swap, with erigon and a JVM taking ~23 GB.
So `0050` gave up a brake on something with a fixed ceiling, which is a far
weaker concern than it looked, and no companion patch is needed.

One amplifier is worth knowing about even though it is not biting.
`get_next_snapshot_request` drains the queue, takes the highest slot
(`cmp_requests_by_priority` ties on the slot) and **drops** the superseded
requests -- its own test says "the older fastboot snapshots are skipped and
dropped". If a settle outlived an interval, the served spacing would double and
so would the ceiling. Both runs held spacing at exactly their constant, so it
has not happened; but it is the mechanism by which the ceiling could move, and
the thing to check first if the cache is ever found above 44 GB.

### What this does and does not say about the settle tail

The constant's doc comment records an independent measurement: "the settle is a
fixed ~65 ms per slot replayed whatever the cadence." The fit across 352
settles in this document gives 517 us/record at ~110 records/slot, which is
**57 ms/slot** -- two measurements made different ways, 12% apart. So the
settle's mean cost is understood and linear in slots replayed, and the claim
that a longer interval buys no throughput is confirmed from both sides.

The tail is narrower than "unexplained" but still open: what occasionally
multiplies the per-slot cost by up to 3.5x. ARC is now ruled out -- the
demand-data hit rate is 98.8% on blockchain3 and 98.5% on blockchain2, so cache
misses cannot turn a 221 s settle into 618 s. Anon thrash is the live
candidate: blockchain3 was reading 49 MB/s back out of swap while settling
against 2.7 MB/s on blockchain2, with 66x the lifetime `pswpin`. The collector
records `pswpin`, `pswpout` and the validator's own `VmSwap` from 2026-12-05
08:16 onwards, which is the data that would decide it.

## The replay-vs-cluster margin is not a defect

It was briefly tracked as one, on the strength of a single figure: blockchain3
replaying at 8.68 slot/s against a cluster measured at 4.67, a 1.86x margin,
which looked uncomfortably close to the 1.0 where a gap stops closing at all.

It is not a property of this fork. Measured on blockchain2, same binary, same
code path, with a warm cache and no bootstrap competing for the disk:

```text
  bc3, thrashing at 49 MB/s swap-in : replay  8.68 slot/s  margin 1.86x
  bc2, warm, nothing else running   : replay 13.53 slot/s  margin 2.86x
```

Nearly double the rate from the same code. So the margin measures how loaded
the box is, which makes it the same question as the settle tail rather than a
separate one -- and in both cases the evidence points at three memory-hungry
workloads sharing one machine, not at the seam.

What is worth keeping is an operational rule rather than a fix:

> **If replay falls below the cluster rate, the gap never closes. Stop and
> re-bootstrap instead of grinding.**

That is not hypothetical. blockchain3 dipped to 3.00 slot/s in one minute,
below the cluster's 4.67, and over six hours on 2026-12-05 it *lost* 52,786
slots net -- it worked a 101,034-slot gap down to 89,011 and then three crashes
and their rebuilds put it at 153,820, because each rebuild restarted it from
the stale on-disk archive. The catch-up was winning per hour and losing per
crash.

The reason the rule is now cheap to follow is `boot-follower`'s staleness
check: a re-bootstrap fetches a current archive and lands the node a few
thousand slots from the tip, where the margin is wide and neither wall is
close. blockchain2 came up 30,134 slots behind rather than 155,000, and closed
that at +8.80 slot/s.

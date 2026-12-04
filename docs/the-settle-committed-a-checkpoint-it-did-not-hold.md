# The settle committed a checkpoint it did not hold

2026-12-04, 00:35. The node had tracked the tip for an hour and a half. A
binary swap stopped it, and it would not start again:

```
ERROR Failed to start validator: failed to load bank from snapshot
  '/data/solana/snapshots/snapshots/477172097/477172097':
  capitalization mismatch: expected: 638649914516596004,
                           calculated: 638649913731801001
```

The store is authoritative and cannot be rolled back to an earlier slot, so
this is the unbootable pair `docs/authoritative-restart.md` describes, reached
through a door that document did not anticipate. The store must be
re-bootstrapped. What follows is why, because the cause is a live bug in 0034
and re-bootstrapping onto the same binary would set the same trap.

## The restart did not cause it

Worth stating first, because it was the obvious suspect and it is wrong:

```
00:35:15.748  flushed 204416 records through slot 477172097 ... committed
00:35:16.011  Requesting fastboot snapshot before exit     <- the stop arrives
```

The corrupting commit landed **263 ms before** the stop was requested. The bad
checkpoint was already on disk. Any later start would have failed on it, and
stopping the node at a different moment would not have helped.

## What is actually wrong

Capitalization falls monotonically as fees burn -- measurable on three
consecutive banks, ~1M lamports per slot:

```
bank 477174101  capitalization 638649912229783498
bank 477174102                 638649912228915998   -867,500
bank 477174103                 638649912227665998   -1,250,000
```

So the three numbers order themselves, and the order is the diagnosis:

```
638649914516596004   what the bank snapshot for 477172097 expects
638649913731801001   what the store actually contains
638649912227665998   the live bank when the node stopped
```

The store's contents are **lower** than the snapshot expects, so they are from
a **later** slot than the checkpoint claims. The shortfall is 784,795,003
lamports, which at ~1M/slot is roughly **785 slots** past 477172097. The store
reported `last_slot` 477172740 when it sealed -- 643 slots past the
checkpoint. Two independent estimates of the same overshoot.

The store committed a checkpoint of 477172097 while holding values from
roughly 477172740.

## The mechanism

0034 moved the settle off the write lock and split it into three phases.
`flush_prepare` captures the batch under a read guard:

```rust
let mut batch: Vec<(Pubkey, u64)> = dirty.iter().filter_map(|s| {
    let rec = self.records.get(slot32)?;
    Some((rec.key, *s))          // the arena slot, not the value
}).collect();
```

It pins **arena slots**, not values. `flush_write` then runs for as long as it
takes -- 217 seconds for this one, the longest of the night -- holding only a
read guard, and reads each record's value out of the arena when it reaches it.

Meanwhile `put` reuses the arena slot of a resident key in place. That is not
incidental; the pre-image carry depends on it, and returns the same
`arena_slot` for a `Lookup::Resident`. So a write arriving mid-flush
**overwrites a record the in-flight batch is still pointing at**, and
`write_batch` commits the newer value under the older checkpoint.

For a checkpoint at slot S to be valid, every account must hold its value as
of S: writes after S must be excluded and writes up to S included. The current
code includes whatever the arena happens to hold when the writer arrives.
Skipping a changed record instead would be equally wrong in the other
direction -- it would commit a value from before S.

## The fix this points at, not yet written

The value as of prepare time is **already preserved**, at no extra cost.
`flush_prepare` clears the dirty marks via `take_dirty()`, so a `put` landing
after prepare sees `dirty == false` and does:

```rust
Some(old) if !dirty => PreImage::Was(Box::new(old.clone())),
Some(old) => old.pre_image.clone(),      // a second put carries it forward
```

`pre_image` therefore holds exactly the prepare-time value, whether the record
was rewritten once or many times. So `flush_write` can write the pre-image
instead of the live value for any record that is dirty when it arrives --
dirty, after prepare cleared every mark, means precisely "rewritten since
prepare". No extra memory, no extra clone.

The alternative -- cloning every value at prepare -- is obviously correct and
costs ~1.3 GB per settle at the observed 482,511 records, on a box already
running 3-14 GB available. The pre-image route is better if it holds up.

It needs a regression test that rewrites a record mid-flush and asserts the
committed value matches the checkpoint, and it touches the subtractive lattice
hash accounting, where a mistake diverges silently rather than loudly. That is
not a change to write unattended and deploy before anyone has read it.

## Two smaller things this cost

**`seal()` logs the wrong number under the right name.** It prints
`self.last_slot`, the newest write seen, and calls it a checkpoint:

```
state-store source: sealed at checkpoint 477172740; no further settle
```

477172740 was never a checkpoint. The committed one was 477172097. An hour of
tonight's diagnosis went into a 643-slot discrepancy that the log line had
invented. It should say `last_slot`, or report the real checkpoint.

**`prefetch` does not equal `flushed + deleted`, and that is fine.** The final
settle showed 482,511 prefetched against 204,416 + 274,234 = 478,650, a gap of
3,861, and it read as a partial batch -- a dropped tail would explain a
capitalization shortfall exactly. Every settle of the night has that gap:

```
prefetch 384221 - (167118+215138) = 1,965
prefetch 419423 - (177372+237849) = 4,202
prefetch 488930 - (219689+264222) = 5,019
prefetch 482511 - (204416+274234) = 3,861   <- the one that corrupted
```

Prefetched keys that turned out not to need writing, in the successful settles
as much as the failing one. Twelve settles took five minutes to tabulate and
retired a theory that would otherwise have been written up as the cause.

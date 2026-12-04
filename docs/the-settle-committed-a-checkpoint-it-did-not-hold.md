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

## The root cause is one line, and it is not the one above

`flush_prepare` calls `take_dirty()`, which clears the dirty bit by CAS the
moment the batch is captured -- 217 seconds before anything is durable. Both
the value pinning and the pre-image correctness depend on that bit meaning
"the arena value is what is on disk", and `flush_install` says so itself:

```
// the records are now themselves the disk value -- their index entries are
// clean, so the next `put` takes its pre-image from them rather than from
// this field.
```

True after the commit. Asserted from prepare. For the whole flush window every
record in the batch looks clean while holding a value that is not on disk, and
two separate things go wrong on the back of it.

**The value.** `put` reuses a clean resident key's arena slot in place, so a
mid-flush write overwrites a record the in-flight batch still points at, and
`write_batch` commits the newer value under the older checkpoint. That is the
784,795,003 lamports.

**The hash.** Worse, and invisible. Follow one account through a settle, where
V0 is on disk and the arena holds V2:

```
prepare        take_dirty() clears the mark; rec = V2, pre_image = Was(V0)
put V3         sees a *clean* entry, so pre_image = Was(V2)   <- V2 is not on disk
write_batch    writes V3, applies the delta V2 -> V3
```

Disk went V0 -> V3, but the hash moved by V3 - V2. The accounting is short by
exactly V2 - V0, silently. Nothing logs it and no bank hash mismatched during
the run, because the in-memory hash is what serves the running node; the hole
only exists in what was committed.

This also retires the fix suggested when this document was first written --
"let `flush_write` use `pre_image` for any record dirty on arrival". After
prepare, `pre_image` holds the uncommitted V2, not the on-disk V0. It would
pin the wrong value and leave the hash hole untouched.

## What a real fix has to do

Keep the batch's values pinned, and keep "is this on disk" distinguishable
from "is this dirty", until the commit succeeds. Copy-on-write against
in-flight records is the shape:

- `flush_prepare` marks the batch **in flight** rather than clean, so a
  concurrent `put` can tell the difference.
- A `put` to an in-flight record allocates a **new** arena slot instead of
  overwriting, leaving the in-flight value pinned for `write_batch`, and takes
  its pre-image from the in-flight record's own `pre_image` -- which is V0, the
  real disk value.
- `flush_install` clears the in-flight marks and releases pre-images only for
  what it actually wrote, and then has one more job: the successor record's
  pre-image is V0, but disk now holds V2, so it must be corrected to the value
  just committed or the *next* settle inherits the same hole one step along.

That last point is the open question, and it is the reason this is not being
written unattended tonight. `flush_install` holds `&mut self` and the spent
list, so it can reach the successors; what it does not currently keep is the
committed value per key, which `write_batch` would have to retain -- cheap,
since it is only the overlapping records, but it is new state in the phase
that exists to be short.

The alternative is to clone every value at `flush_prepare`, which is obviously
correct and needs no new states: ~1.3 GB per settle at the observed 482,511
records, on a box running 3-14 GB available. Obvious correctness for memory we
may not have.

Either way this is a concurrency fix in the subtractive lattice-hash
accounting, where being wrong diverges silently rather than loudly -- the
failure this document is about went unnoticed for 217 seconds and three hours
of healthy-looking replay. It wants a regression test that rewrites a record
mid-flush and asserts both the committed value and the committed hash against
the checkpoint, and it wants review. It does not want to be written at 01:00
and deployed before anyone has read it.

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

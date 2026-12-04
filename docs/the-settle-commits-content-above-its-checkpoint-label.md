# The settle commits content above its checkpoint label

2026-12-04, 00:35. The node had tracked the tip for an hour and a half. A
binary swap stopped it, and it would not start again:

```
ERROR Failed to start validator: failed to load bank from snapshot
  '/data/solana/snapshots/snapshots/477172097/477172097':
  capitalization mismatch: expected: 638649914516596004,
                           calculated: 638649913731801001
```

Four explanations were written before the right one, one of them committed and
pushed with a mechanism, a code citation and a proposed fix. All four are kept
below, because the wrong turns are the reusable part and because the habit
that produced them is the actual lesson.

## The explanation

`settle_through(X)` labels the commit with `X` and `flush_prepare()` commits
**every dirty record**, whatever slot it was written at. The label and the
content are decoupled, and nothing filters the batch by slot.

`X` is the bank slot of the snapshot request that asked for the settle. That
request is created at one moment and the flush starts at another -- 00:28:58
and 00:31:38 for the settle that broke this store, because the flush takes
217 s and they queue. Replay keeps rooting slots into the store throughout, so
by the time the batch is taken it reaches past `X`.

A failing test, `a_settle_labelled_with_an_older_slot_commits_the_newer_writes_anyway`:

```
the store committed 120780 lamports under a checkpoint of slot 10,
but slot 10's state is 20190 -- the extra 100590 belongs to slot 20,
which has no bank snapshot.
```

The write path's own comment states the invariant this breaks, a few lines
above where it advances `last_slot`:

> The checkpoint may only ever land on a slot that has a bank snapshot, and
> `settle_through` is the only thing that knows when that is. […] This store is
> one collapsed view keyed by pubkey and cannot be rolled back to an earlier
> slot, so running ahead is not recoverable -- it has to not happen.

The invariant is enforced on the label and not on the content. And because the
store keeps only the newest value per key, once a write above `X` has been
applied it **cannot** produce an image of slot `X` at all -- so this is not a
race to be closed but a shape to be changed.

It fits every number, including the sign. The content sits ~643 slots past the
label (`last_slot` 477172740 against checkpoint 477172097), later means more
fee burned, so the store's capitalization is *lower* than the bank's:

```
638649914516596004   what the bank snapshot for 477172097 expects
638649913731801001   what the store's meta records
        784,795,003   ~0.78 SOL, ~643 slots of fee burn at ~1M/slot
```

### Why it did not break every restart

On a clean stop ReplayStage halts first, so no writes above the exit
snapshot's slot arrive, and the exit settle's content equals its label. That
is what `0027` (wait 240 s for the snapshot) and `0036` (seal afterwards)
built, and it is why graceful restarts worked.

This stop did not get that far. A periodic, timer-driven settle had already
committed content past its label 263 ms before the exit path ran. The exit
path then wrote the bank for 477172097, which was already in the pipeline, and
`0036`'s seal refused the settle at 477173449 that would have moved the
checkpoint up to meet the content -- correctly, by its own reasoning, since no
bank could be written for it either.

Which means the uncomfortable part: **during normal running, the on-disk store
is routinely labelled with a slot its contents do not describe.** The exit
settle is what repairs it. A node that dies without one has always needed a
re-bootstrap, and this project's history is full of them.

`0026` was validated as "checkpoint == newest bank (476149081 both)". That
compared the label against the bank slot, which is exactly what this bug keeps
consistent. Nothing compared the content.

### What a fix has to change

Not a lock. The store cannot hold an older image, so either:

- **writes above the pending snapshot slot must not be applied** until the
  settle commits -- `Pending` already withholds writes until their slot roots,
  so extending it to withhold above an in-flight settle's slot is the smaller
  change; or
- **the checkpoint must be labelled with `last_slot`** and a bank snapshot
  must exist for that slot, which means Agave choosing the bank to match the
  store rather than the reverse.

The first keeps the existing shape. The second is what `0026` was reaching
for. Either is a design change in the area that has now produced this failure
three times through three different doors, so it wants deciding rather than
patching.

## What is established

**The restart did not cause it.** This was the obvious suspect and it is
wrong:

```
00:35:15.748  flushed 204416 records through slot 477172097 ... committed
00:35:16.011  Requesting fastboot snapshot before exit     <- the stop arrives
```

263 ms. The bad state was already on disk, and any later start would have
failed on it. Stopping at a different moment would not have helped.

**The store's checkpoint and the bank snapshot are the same slot.** Both
477172097. An early reading of `sealed at checkpoint 477172740` as a 643-slot
mismatch was an artefact of a mislabelled log line; see below.

**The number that failed the check is not a measurement of the records.** This
is the finding that reframes everything, and it was in the log the whole time:

```
generate_index: supplied by the shadow source in 11100869us;
  0 storages were not scanned, capitalization=638649913731801001
```

11.1 seconds. A full scan of this store's 1.23 billion records takes about
2,237 s -- the figure `bootstrap_info`'s own doc comment carries. So startup
did not scan anything. It took the fast path and answered from four keys in
`meta`, which `store-meta` confirms:

```
capitalization       638649913731801001
accounts_data_len    355407532475
live_accounts        1231465575
checkpoint_slot      477172097
accounts             1233713925 records
fast path: SATISFIED -- startup answers from metadata
```

`calculated` in the error message is therefore the store's **incrementally
maintained running total**, not its contents. Whether the records agree with
it was, until now, a question nothing could ask: `StateStore::open` is
read-write, so no tool could look while the node held the store, and the
startup path never scans when the fast path is satisfied.

Two numbers in that dump do not fit each other. `live_accounts` is
1,231,465,575 against 1,233,713,925 rows in `accounts` -- **2,248,350 more
rows than live accounts**. The write path deletes a zero-lamport account
rather than storing one, so those two should agree. Both are incrementally
maintained, so the gap says one of them has drifted without saying which.

## What is not the cause

**Not a partial batch.** The settle that committed showed 482,511 prefetched
against 204,416 written + 274,234 deleted, a gap of 3,861, and a dropped tail
would explain a capitalization shortfall exactly. Every settle of the night
has that gap:

```
prefetch 384221 - (167118+215138) = 1,965
prefetch 419423 - (177372+237849) = 4,202
prefetch 488930 - (219689+264222) = 5,019
prefetch 482511 - (204416+274234) = 3,861   <- the one that failed
```

In the successful settles as much as the failing one. Twelve settles took five
minutes to tabulate and retired the theory before it was written up as the
cause. (The prefetch counter is not batch length anyway: a reader thread that
falls behind the writer jumps to `cursor + t`, so two threads can count the
same key.)

**Not a mid-flush write committed under the old checkpoint.** This is the one
that got published. The argument was that `flush_prepare` pins arena slots
rather than values:

```rust
let mut batch: Vec<(Pubkey, u64)> = dirty.iter().filter_map(|s| {
    let rec = self.records.get(slot32)?;
    Some((rec.key, *s))          // the arena slot, not the value
}).collect();
```

that `flush_write` then runs for 217 seconds under a read guard reading each
value out of the arena when it arrives, and that `put` overwrites a resident
key's arena slot in place -- so a write landing mid-flush would be committed
under this flush's checkpoint.

Every step of that is true except the last, which is the one that matters.
`put` does not overwrite anything:

```rust
let slot = self.records.insert(record)?;              // a NEW slot
self.index.insert_resident(&key, u64::from(slot), ..)?;
if let Some(old) = previous {
    self.records.retire(old);                          // not freed
}
```

and `retire` only pushes the slot onto a pending list. The record stays
readable until `reclaim`, which takes `&mut self` and therefore cannot run
while `flush_write` holds `&self`. That is the whole safety argument, stated
in `RecordSlab::reclaim`'s own comment, and it already covers this race. The
batch's values are pinned by construction.

So the value is committed correctly, and so is the hash. Following one account
with the real `put` semantics, V0 on disk and the arena holding V2:

```
flush_prepare   batch pins slot A (V2, pre_image Was(V0))
put V3          V3 goes to a new slot B, index -> B, retire(A)
flush_write     reads slot A = V2, before = Was(V0), writes V2, delta V0 -> V2
next settle     slot B = V3, pre_image Was(V2), writes V3, delta V2 -> V3
```

Disk goes V0 -> V2 -> V3 and the hash moves with it. The "silent hash hole"
this document claimed in its second version does not exist either; it was
derived from the same false premise.

Three regression tests now hold that down -- a write, a close-and-recreate,
and a check that the mid-flush write is settled by the following flush rather
than lost, each asserting the scanned capitalization and the incremental hash
against a full rescan. They pass on the unmodified code, which is how the
theory died: a regression test that passes before the fix is a disproof, not a
test. They are kept because the behaviour is worth locking in.

**Not the seal.** `seal()` prints `self.last_slot`, the newest write it has
seen, and calls it a checkpoint:

```
state-store source: sealed at checkpoint 477172740; no further settle
```

477172740 was never a checkpoint; the committed one was 477172097. An hour
went into reconciling a 643-slot discrepancy that the log line had invented.
It should print `last_slot`, or the real checkpoint.

## The open question

Does the store's `meta` agree with its records? That single measurement splits
the remaining possibilities:

- **They agree.** Then the records really do describe a different moment than
  the checkpoint claims, by some path not yet identified, and 196 GB has to be
  re-bootstrapped.
- **They disagree.** Then the running totals drifted and the records may be
  sound. Repairing four meta keys is cheaper than re-fetching 126 GB, and the
  2,248,350-row gap above is a second symptom of the same drift.

`store-scan` exists to ask it: read-only like `store-meta`, so it is safe
against a store a validator holds, and it reports scanned capitalization,
data length and live accounts against the stored ones. It is a ~37-minute
pass. Nothing should be re-bootstrapped before it answers, because a
re-bootstrap destroys the only copy of the state that failed.

## What this cost, and the habit that caused it

Four explanations, three of them written down with confidence and one of them
committed and pushed. The common shape: a mechanism assembled from reading
part of a function -- `put`'s pre-image block, quoted from a summary rather
than opened -- and then confirmed against logs that were consistent with it.
Every one of them would have been killed in minutes by the measurement that
was available the whole time. The arithmetic that "confirmed" the published
one (784,795,003 lamports at ~1M/slot is ~785 slots, against `last_slot` 643
slots past the checkpoint) was two loose estimates agreeing with each other,
and both were downstream of the mislabelled log line.

The order that works here, and did not get followed: read the function, then
write the test that would fail, then write the explanation. The test was
written last and it was the only thing that told the truth.

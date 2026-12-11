# The index was never full

bc2 exited at 2026-12-11T13:51:45Z with a lost write. The four lines before it
are the whole bug:

```text
13:50:29 attempt 1/4 at slot 480184882 failed after grew to   268435456 slots (4240017 live, 0 tombstones, 1.6% occupancy): the index is full: TableFull
13:50:35 attempt 2/4                          grew to   536870912 slots (4240019 live, 0 tombstones, 0.8% occupancy): the index is full: TableFull
13:50:45 attempt 3/4                          grew to  1073741824 slots (4240021 live, 0 tombstones, 0.4% occupancy): the index is full: TableFull
13:51:00 attempt 4/4                          grew to  2147483648 slots (4240023 live, 0 tombstones, 0.2% occupancy): the index is full: TableFull
13:51:00 ERROR lost a write (put failed at slot 480184882 after 4 grow/compact attempts)
13:51:45 ERROR exiting because a write was lost
         systemd: Main process exited, code=exited, status=1/FAILURE
                  32.0G memory peak, 29.9G memory swap peak
```

An open-addressed table refusing an insert at **0.2% occupancy**, after
growing to 2^31 slots. Four doublings, no effect. That is the tell: the
failure did not depend on load, so it was never clustering, and growing was
never going to help. It burned 32 GB of index getting there.

## Not the obvious suspects

Three things it looked like and is not.

**Not the probe limit.** `max_probe` is 64 with linear probing, and
`GROWTH_LOAD_PERCENT` is documented as measured: inserts start failing between
63% and 71% load. At 0.2% the chance of 64 consecutive occupied slots under a
uniform hash is nil.

**Not a weak hash.** `hash_key` is a splitmix64 finalizer over the first two
words of the key, and the bucket comes from the low bits while the fingerprint
comes from bits 48-58, so the two are independent. It does only mix
`key[0..16]`, but two distinct pubkeys sharing a 128-bit prefix is not a thing
that happens.

**Not a broken grow.** `rebuild_into` rehashes every live entry from its key
and reinserts with an *unbounded* probe, and resets `live`, `occupied`,
`tombstones` and `dirty` afterwards. It is correct. It was also useless, and
the reason it was useless is the actual bug.

## What it was

`RecordSlab::retire` appends to `pending` unconditionally. That is right: two
writers that `put` the same key at once each read the displaced arena slot out
of the index before either has written, so each retires it, and each is
correct from where it stands. One slot, two retires.

`reclaim` then pushed **every** pending entry onto a shard free list:

```rust
for slot in retired {
    let shard = Self::shard_of(slot);
    if let Ok(list) = self.free[shard].get_mut() {
        list.push(slot);          // unconditional -- no dedup
    }
}
```

So the slot went on the free list twice, and `take_free_slot` handed it to two
different keys. The second `insert` overwrote the first key's record.

Now look at how `put` identifies an entry:

```rust
if e.fingerprint() == fp && store.key_at(e.arena_slot()).as_ref() == Some(key) {
```

**An entry is identified by the key in the slot it names.** The first key's
entry now names a slot holding someone else's record, so it can never be
matched, never be replaced, and never be freed. It is a permanent occupant.

And `rebuild_into` keeps it — the slot does hold *a* record, so
`key_at(...).is_some()` is true — then rehashes it to the start position of
*whichever key the slot now holds*:

```rust
let key = store.key_at(e.arena_slot());   // the current occupant's key
let start = hash_key(&key) as usize & self.mask;
```

Every unmatchable entry naming one slot therefore rehashes to the **same**
start, and the unbounded reinsert packs them into a single contiguous run.
Once that run reaches `max_probe`, any key landing in it is refused — and
every grow rebuilds the same run in the same place. Hence four doublings to
2^31 slots and 32 GB of RAM, still refusing the same write.

A hot account — one written every block — concentrates the damage on one slot,
which is how a run gets to 64 in the first place.

## The fix

A slot goes back on the free list only if this `reclaim` is the call that took
its record:

```rust
let had = unsafe { (*self.slots[idx].get()).take() };
if had.is_some() {
    freeable.push(*slot);
}
```

`take()` is already the thing that makes a slot reusable, so it is the right
arbiter: `Some` means this call emptied it, `None` means it was empty
already, which for a retired slot means it has been reclaimed before.
Dropping the duplicate leaks nothing — the one surviving copy is on the list.

This makes a double retire harmless rather than catastrophic. The racing
`put` in `StateStore::put` still orphans the loser's arena slot, which is a
slot *leak* — bounded, visible as `RamFull`, and a far better failure than
two keys in one slot.

## Evidence

`crates/colored-index/tests/double_retire.rs`. All three fail without the fix
and pass with it:

| test | without the fix |
|---|---|
| `a_slot_retired_twice_is_allocated_once` | `slot 1 was handed to two different keys` |
| `a_racing_double_put_does_not_leave_a_key_pointing_at_another_keys_record` | `both keys were given slot 1` |
| `table_full_does_not_arrive_at_a_fraction_of_a_percent` | `TableFull for key 50859 at live=980 slots=131072 (0.748% occupancy) after a compact and three grows` |

The third drives only racing double puts on one hot key and reproduces the
production shape: 0.748% against production's 0.2%, growing futile in both.

Full suites after the fix: colored-index 52, state-store 71, shadow-store 19,
all passing. Clippy clean on `colored-index`.

## What is not established

**Whether the store on disk is wrong.** Two keys in one arena slot means one
account's record was overwritten by another's. If such a record was settled,
the store holds wrong state for that account — and in AUTHORITATIVE mode
there is no append-vec to fall back on. The accounts lattice hash is the
oracle for exactly this and reported **no mismatch**, which is the best
evidence available that it did not happen or did not survive a settle. It is
not proof.

It is also as far back as the evidence now goes: the log trimming committed
the same day kept only the newest 2 GB on each host, about ten hours, and
deleted 2026-12-04 to 12-11 on bc2 and 12-01 to 12-11 on bc3. Any mismatch
older than that window is no longer on disk to find.

**How long it has been happening.** `TableFull` appears 8 times on bc2 back to
2026-12-05 and 8 times on bc3 back to 2026-12-02. Earlier ones recovered
within the four attempts; 12-11 was the first that exhausted them. This
predates the pooled-buffer change (armed 10:56 CET on 12-11) by nine days, so
that change neither caused nor worsened it.

**Whether the fix clears a store that already has a packed run.** The index is
rebuilt from the store's records at every start, so a restart gives a fresh
index — but it rebuilds from whatever the records say, and a record whose key
was overwritten is still wrong on disk. A node that has been running this bug
for a week may need a re-bootstrap rather than a restart.

## Swap is not the cause, but it is the trigger

The suspicion raised in review was that the index failures were tied to the
swap problem. The data says that link is real, while the defect itself stays
where the tests put it.

The double retire is load-independent: `double_retire.rs` reproduces
`TableFull` at 0.748% occupancy on an idle laptop with no memory pressure at
all. Swap cannot create an unmatchable entry. But it looks very much like what
decides *when* the race fires.

`collect.csv` carries an `idxfull` counter per sample. Grouping its non-zero
rows into episodes (>30 min apart = a new one) and taking the **minimum
available memory in the ten minutes before each episode begins**:

| | episodes | median avail before an episode | host-wide median avail |
|---|---|---|---|
| bc2 | 39 | **6.0 GB** | 10.3 GB |
| bc3 | 31 | **4.8 GB** | 10.1 GB |

Seventy episodes across two hosts, firing at about half the normal available
memory. The one that killed bc2 on 12-11 at 13:50 does not even appear in that
table — the node died 45 seconds after the first attempt, before the next
sample — and the window before it reads 3.8, 4.1, 3.8, 4.5, 3.2 GB, below the
lowest of all 39 non-fatal bc2 episodes.

**The mechanism this suggests, which is a hypothesis and not a measurement.**
The race is in `StateStore::put`: `lookup` reads the displaced arena slot,
`insert_resident` repoints the entry, and only then is `previous` retired. Two
writers for one key inside that window both retire the same slot. With
everything resident the window is nanoseconds. With 20+ GB of the validator
swapped out and 4 GB free, a thread that takes a major page fault inside it
holds the window open for tens of milliseconds, and the race goes from
vanishingly unlikely to routine.

**The confound, stated plainly.** Low available memory and heavy concurrent
writing happen at the same time here — a settle is both the memory peak and
the period of most concurrent `put`s. So "page faults widen the window" and
"more concurrent writes means more races" cannot be separated with this data.
Either way the fix is the same, because it makes a double retire harmless
rather than catastrophic.

**It runs the other way too.** A spurious `TableFull` provokes a grow, and the
grows go 2^28 → 2^29 → 2^30 → 2^31 slots at 8 bytes each: the slot array alone
reaches 17 GB. bc2's RSS went 21.1 → 26.3 → 27.6 GB across the attempts and
systemd recorded 32.0 GB memory peak with 29.9 GB swap peak for that
activation. So the bug was also *feeding* the memory problem it was triggered
by.

That loop is the useful part of the finding: fixing the double retire removes
the spurious grows, and removing the spurious grows removes a recurring
multi-gigabyte excursion. The fix is expected to help the sawtooth in a way
the pooled buffers measurably did not — and unlike that change, this one has a
mechanism with a number attached to it: 17 GB for a slot array that should
never have been allocated.

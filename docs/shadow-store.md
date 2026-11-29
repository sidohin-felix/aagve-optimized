# The shadow store

[Route 2](storage-integration-route.md) ends with `state-store` *replacing*
`accounts-db` inside a forked Agave. This is the step before that, and it is
deliberately not a replacement: the validator behaves exactly as it did, while
the new storage layer is fed the same account updates and made to prove it
arrives at the same state.

That ordering is the point. Replacing the storage layer of a consensus node and
*then* finding out whether it tracks state correctly is the wrong way round.

## It needs no changes to Agave

This was the surprise, and it is why this step cost far less than the route
analysis assumed. Agave's Geyser plugin interface already carries everything:

| what the shadow store needs | where it comes from |
| --- | --- |
| every account at startup | `update_account_from_snapshot` |
| startup finished | `notify_end_of_startup` |
| every account write during replay | `update_account_for_bank` |
| slot finality | `update_slot_status` with `SlotStatus::Rooted` |

So `crates/shadow-store` is an ordinary Geyser plugin — a `cdylib` the
validator `dlopen`s, exactly like `zmq-transfers` — and the fork needs no
patch at all.

The bootstrap comes free with it: Agave reads the snapshot with its own code
and hands over every account, so the shadow store needs no snapshot parser at
runtime. `snapshot-reader` stays what it was built for — verifying the format
offline, and loading snapshots without a validator.

## How it knows whether it is right

Agave names a snapshot archive `snapshot-<slot>-<hash>.tar.zst`, and that hash
is the bank's own recorded accounts-lattice-hash checksum:

```rust
// snapshots/src/snapshot_hash.rs
impl SnapshotHash {
    pub fn new(accounts_lt_hash_checksum: AccountsLtHashChecksum) -> Self {
        Self(Hash::new_from_array(accounts_lt_hash_checksum.0))
    }
}
// snapshots/src/snapshot_package.rs:50
let hash = SnapshotHash::new(bank_fields_to_serialize.accounts_lt_hash.0.checksum());
```

So pointing `shadow.snapshot_archives_dir` at the archives gives the plugin the
validator's own answer, with no bank file parsed and no accessor patched in.

It compares in two places:

- **At the end of startup**, when every account from the snapshot has arrived
  and the store should hold exactly the state that snapshot described.
- **Whenever the validator writes a new archive.** An archive for slot N
  appears some time *after* N is rooted, so the plugin keeps its hash for the
  last 256 rooted slots and compares when the archive turns up. Without that
  it would be comparing the validator's hash for slot N against its own current
  hash, which by then has moved on.

`abort_on_mismatch` is **off** by default. A shadow store exists to observe,
and taking a node down because the experimental storage layer disagreed would
be the wrong trade. Turn it on when the shadow store is the thing under test.

## Checked inside a running validator

Not only in tests. A real `solana-test-validator` was started against a ledger
holding its own `snapshot-2000-Ac1snCR3…` archive, with the plugin loaded and a
fresh shadow store:

```text
slot=2000 verdict=match ours=Ac1snCR3C94Qd9REZuysGL4PutUTpS7v33gVCJ6zZoFM
                      theirs=Ac1snCR3C94Qd9REZuysGL4PutUTpS7v33gVCJ6zZoFM
                      snapshot_accounts=349 replay_accounts=0
```

Agave loaded its snapshot, streamed all 349 accounts to the plugin through
`update_account_from_snapshot`, and the shadow store arrived at the hash the
validator had recorded for that slot. Through the real plugin path, in a live
process.

And again after live replay, once writes wait for their slot to root:

```text
slot=5204 verdict=match ours=27W4243781Pys… theirs=27W4243781Pys… replay_accounts=0
slot=5306 verdict=match ours=5Yq3LGZGSwj66… theirs=5Yq3LGZGSwj66… replay_accounts=932
```

The first is the bootstrap. The second is the one that matters: 102 slots
later, after 932 account writes tracked through live replay, the store agreed
with the snapshot the validator wrote at slot 5306 — a hash neither side had
seen when the run began. Two comparisons, two matches, no mismatches and
nothing untrusted.

So the loop closes: bootstrap from Agave's snapshot load, track writes through
the rooted frontier, and agree with the validator's own published hash at a
slot chosen by the validator.

One number worth noting rather than hiding: the store was 33 MB for roughly
3 MB of account data. That is MDBX holding freed pages from about a hundred
small commits — one flush per rooted slot, each only a handful of writes. At
mainnet's ~1,086 writes per slot the per-commit overhead amortises over two
orders of magnitude more data, so this is a small-scale artefact rather than a
measurement, but it has not been measured at scale and should not be assumed
away.

## Writes wait for their slot to root

The first version applied each account update as it arrived and flushed when a
slot rooted. That was wrong, and a live run proved it: the bootstrap matched
the validator exactly, and then **every** post-replay comparison disagreed.

The report made the cause legible:

```text
slot=2184 unchecked  ours=HCT7XhEd…
slot=2234 unchecked  ours=H2p55y8H…
slot=2204 MISMATCH   ours=29bKjBF4…  theirs=4xJqdHuE…
```

The verdict for slot 2204 was written *after* the periodic report for slot
2234. Account updates arrive as slots are **processed**, but a slot is final
only when **rooted**, and rooting lags processing by roughly 32 slots. So by
the time slot N rooted, the store already held writes from N+1, N+2 and
beyond — and it was labelling that state "slot N". Its hash was the hash of
the processing tip.

So writes are now buffered per `(slot, bank_id)` and applied only when that
bank roots, after which anything still buffered at or below that slot is
discarded as an abandoned fork. The store therefore always holds exactly the
rooted frontier, which is what a follower wants anyway: the rooted chain, not
whichever fork is currently ahead.

`bank_id` is part of the key because several banks can exist at one slot while
forks compete, and applying the wrong fork's writes would corrupt the state as
surely as applying them too early. Getting it required overriding
**`update_bank_status`** rather than `update_slot_status` — only the former
carries the `bank_id`. The first version overrode the latter and saw `Rooted`
through the trait's default forwarding, without ever learning which bank it
belonged to, which is how the mistake was possible at all.

## It admits when it has lost a write

Agave **logs a plugin's error and carries on** — verified in
`geyser-plugin-manager/src/accounts_update_notifier.rs`, which matches on the
result and calls `error!`. So returning an error stops nothing, and a plugin
that dropped a write would go on publishing confident, wrong hashes.

Three things can lose a write: a full RAM tier, a failed flush, and a full
pending buffer (a bank that never roots and is never marked dead). Any of them
clears a `trustworthy` flag, after which the plugin reports
`verdict=UNTRUSTED` instead of a verdict and stops buffering. That distinction
matters: a mismatch says consensus state diverged, while UNTRUSTED says *this
plugin* dropped something. Reporting the first when the second happened would
send someone hunting a consensus bug that does not exist.

For the same reason `abort_on_mismatch` does not fire on an untrusted store —
an incomplete state is our problem, not the cluster's.

## The bootstrap flushes as it goes

A snapshot restore has no slot boundary to flush on, so the original code put
every account into the RAM tier and flushed once at `notify_end_of_startup`.
Fine for a 349-account fixture; at mainnet scale the RAM tier would be
exhausted long before startup finished. It now flushes every
`flush_every_snapshot_accounts` accounts.

## It cannot bootstrap from genesis

The first live run disagreed with the validator at every slot, and the reason
is worth recording because it is a real constraint rather than a bug.

That run started a **fresh** cluster, from genesis, not from a snapshot. A
genesis bank's accounts — the builtins, the sysvars, the mint, the vote and
stake accounts — do not arrive through `update_account_from_snapshot`, because
there is no snapshot, and the shadow store therefore began life missing the
base state. Every hash afterwards was computed over an incomplete world and
disagreed, correctly, forever. The store was tracking writes faithfully; it had
simply never been given the state those writes applied to.

So the shadow store is only meaningful when the validator **boots from a
snapshot**, which is what a follower always does. Starting it on a
genesis-bootstrapped node produces a confident, permanent, and entirely
expected mismatch.

(The same first run also reported `verdict=unchecked` throughout, which was a
plain deployment mistake: the `.so` had been built from a copy of the tree made
before the archive-comparison code was written.)

## What it does not do

**Run at mainnet scale.** Everything above is a single-node development
cluster: 349 accounts, a few hundred writes per comparison. Nothing here has
been exercised against mainnet's account population, and the RAM tier sizing,
the pending-buffer limit and the flush cadence are all guesses until it has.

## Eviction bounds a run, at a cost that is not yet acceptable

`maintain` reclaims records displaced by an overwrite, but a clean flushed
record stays resident, so without eviction the RAM tier holds every *distinct*
account written since start and a run ends — as an `UNTRUSTED` verdict, not a
crash — once `record_capacity` is reached.

Eviction is now wired in: past `evict_above_percent` of `active_accounts` the
plugin clears the CLOCK referenced bits, evicts down to
`evict_down_to_percent`, and compacts immediately, because evicting from an
open-addressed table leaves tombstones and what breaks is probe length rather
than free space. A 120-slot test writing 24,000 distinct accounts into a
2,048-entry index now stays bounded, keeps its hash equal to a full rescan, and
still serves evicted accounts from MDBX.

Three things that cost real debugging, recorded because each would have been
easy to get wrong again:

* The thresholds are percentages of **`active_accounts`**, not
  `record_capacity`. That is what the index was sized for — it targets 50% load
  — while the slab is deliberately larger to hold retired records awaiting
  reclamation. Measuring against the slab let residents reach 1.6x the index's
  design point at the default 2:1 ratio.
* **Compaction has to follow eviction immediately**, not wait for
  `maintain`'s own threshold.
* An insert is refused on **probe length**, not capacity. `IndexFull` arrives
  with the table two-thirds empty.

### The clustering defect, found and fixed

Even with all of that, inserts kept being refused. The cause was in
`colored-index`, not in the plugin, and it is worth recording because the
symptom pointed nowhere near it.

CLOCK eviction advanced its hand by one and took the first `want` eligible
entries, which evicts a **contiguous run of slots**. In a linear-probing table
an entry sits at or just after its home, so position correlates with home slot
— meaning a contiguous eviction removes a contiguous band of the *key space*
and biases the survivors into the rest of the table. Rebuilding concentrates
them there, and because each eviction re-biases the survivors, it compounds.

The longest run of slots an insert cannot use grew **4 → 16 → 27 → 47 → 55 →
91** across successive cycles, and at 91 an insert whose home landed at the
start of that run exhausted the 64-step probe window and failed — with the
table **72% empty**. That is why the symptom was so misleading: every obvious
measure (load factor, tombstone count) looked healthy.

The control that found it: a freshly filled table at 1,200 live entries has a
longest run of 15, against 91 for the churned one at 1,166. Six times worse at
the same occupancy, which ruled out load, tombstones, the hash, and compaction
dropping entries.

The fix is one line of intent — the hand **strides** instead of stepping. An
odd stride is coprime with a power-of-two table, so a pass still visits every
slot exactly once and CLOCK's second-chance semantics are untouched, but
consecutive visits land far apart, so the entries taken are spread across the
key space.

Two things recorded in `colored-index/tests/eviction_clustering.rs` because
they cost real time. First, a wrong hypothesis: `rebuild_into` reinserting in
old-slot order, roughly ascending home order, looked like it should weld runs
together. Shuffling the reinsertion order changed the measurements by nothing,
because the problem is *which keys survive*, not the order they are replaced
in — and that shuffle was removed rather than kept as insurance. Second, an
intermediate fix that was worse than it looked: pacing evictions across the
sweep did spread them, but it deferred some into a second pass, by which point
referenced entries had had their bit cleared and were eaten. It broke CLOCK's
second chance, and an existing test caught it.

What it is worth: the same 120-slot run that previously grew the index three
times, to 32,768 slots for 1,224 live entries at 3.7% occupancy, now **grows it
not at all** and sits at 29.9% — the design point. So the budget below is
trustworthy again, and the index really is 8 bytes per account under eviction
churn.

`cargo run --release --example budget -p shadow-store` prints the cost. An
`AccountRecord` is 104 B and an index entry is 8 B, so at an assumed 165 B of
account data:

| resident accounts | index | slab | account data | total |
| --- | --- | --- | --- | --- |
| 1 M | 16 MiB | 99 MiB | 157 MiB | **273 MiB** |
| 10 M | 256 MiB | 992 MiB | 1.54 GiB | **2.76 GiB** |
| 50 M | 1.00 GiB | 4.84 GiB | 7.68 GiB | **13.53 GiB** |

plus the pending buffer — 513 MiB at the default `max_buffered_records` of
2,000,000. MDBX is opened `NoWriteMap`, so the store on disk costs reclaimable
page cache rather than anonymous memory and is not part of that budget.

At mainnet's measured churn of ~50,000 distinct accounts per 150 slots, the
default 2,097,152-record slab is on the order of an hour. Calling
`StateStore::evict` when the slab runs short would bound it properly; nothing
does yet.

**Compare at every slot.** The plugin interface carries no per-slot accounts
lattice hash, so comparison happens where Agave publishes one: at a snapshot.
Between snapshots the plugin reports its own hash per rooted slot, which shows
*that* a divergence happened and roughly where, but not the exact slot. Pinning
the slot means exposing the bank's hash to plugins — a change to Agave, so a
thing for the fork once this is carrying its weight.

**Serve reads.** Nothing loads accounts *from* the shadow store yet; it is
write-and-verify only. Serving `Accounts::load` is the next step and the first
one that cannot be done from outside Agave.

## Tested

`crates/shadow-store/tests/against_a_validator.rs` drives the plugin the way
Agave does: it takes the snapshot a real `solana-test-validator` produced,
hands each account to `update_account_from_snapshot` through the real
`ReplicaAccountInfoVersions` enum, then calls `notify_end_of_startup` and
checks the plugin's verdict. Five tests:

- fed a real snapshot, the plugin reports a **match** and holds the validator's
  hash;
- a single missing account is caught as an **error** when `abort_on_mismatch`
  is set;
- and is only **logged** when it is not, because that is the default;
- only `Rooted` slots flush — flushing on `Processed` would persist state a
  fork switch could invalidate;
- archive names parse, including the cases that must *not* be mistaken for a
  full snapshot (`incremental-snapshot-…`, a missing hash, a non-numeric slot).

## Configuration

The `shadow` section of `config.json`, like everything else in this repo:

```json
{
  "libpath": "/data/solana/lib/libshadow_store.so",
  "shadow": {
    "store_path": "/data/solana/shadow-store",
    "active_accounts": 1048576,
    "record_capacity": 2097152,
    "snapshot_archives_dir": "/data/solana/ledger",
    "report_path": "/data/solana/shadow-report.txt",
    "report_every_slots": 100,
    "abort_on_mismatch": false
  }
}
```

Each report is one line, appended, so a run leaves something to diff rather
than only to scroll past:

```text
slot=100 verdict=match ours=8TY3tBra… theirs=8TY3tBra… snapshot_accounts=349 replay_accounts=0
```

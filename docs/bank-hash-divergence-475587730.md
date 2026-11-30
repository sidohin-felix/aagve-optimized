# The first slot after the snapshot diverged, and the read path was why

Twice on 2026-11-30 the node was re-bootstrapped from a mainnet snapshot and
diverged on the very first slot it replayed:

| run | snapshot | first slot | cluster | ours |
| --- | --- | --- | --- | --- |
| 1 | full 475587729, peer `84.32.186.102` | 475587730 | `81UH44vz…` | `AX5yuLgG…` |
| 2 | full 475687748 + incremental 475704448, peer `45.154.33.14` | 475704449 | `Htk3QVXq…` | `DebpqR5g…` |

The cause was patch `0017`'s absence: `ShadowAccountSource::serve` called
`get_uncached`, documented as "read without making the account resident", which
reads MDBX and **bypasses the store's own RAM tier -- where writes live until a
flush**. The node never rooted anything, so it never flushed, so an account
written during replay and read again was served its pre-replay value. Reads were
stale by construction.

Applying `0017` fixed it outright. The same store, replaying the same slots from
the same checkpoint, produced the cluster's hash for every one of **951
consecutive slots, with zero mismatches and zero dead slots** -- including
475704449, 475704450 and 475704451, the exact slots that had diverged. The
lattice checksum for 475704449 moved from `6GjDHZvb…` to `Aakg5sBA…`, which
localises the wrong input precisely.

## What this document said before, and why it was wrong

It concluded that **the snapshot's bank-hash lineage disagreed with the
cluster** -- that the archive was bad and the fix was to restart from a later
one. That was wrong, and the reasoning that produced it is worth keeping,
because it was wrong in an instructive way.

The elimination itself was sound. A bank hash has four inputs
(`Bank::hash_internal_state`):

```rust
let mut hash = hashv(&[
    self.parent_hash.as_ref(),
    &self.signature_count().to_le_bytes(),
    self.last_blockhash().as_ref(),
]);
hash = hashv(&[hash.as_ref(), lt_hash_bytes]);     // the accounts lattice hash
// and, only at a hard fork, one more mix -- which logs a warning
```

and three of them were checked against the cluster and matched exactly, in both
runs, at both the snapshot bank and the first replayed slot:

| input | method | result |
| --- | --- | --- |
| hard fork | it logs `hard fork at slot ...` | never logged |
| `last_blockhash` | `getBlock(N).blockhash` | identical |
| `signature_count` | sum of `signatures` over the block's transactions | identical |
| `parent_hash` | `Bank::verify_hash` at load (`verify_bank_us=851`) | matches the manifest |
| **`accounts_lt_hash`** | recomputed from the store | **matched the store, and both were wrong** |

The error was in the last row. `lt-hash-check` reproduced the validator's
lattice hash exactly from the store's own records, and that was read as
exonerating the store. It was not: the validator and the store agreed because
**they were reading through the same stale path**. The document even recorded
the loophole -- "agreement between the validator and the store would also occur
if both omitted the same account" -- and then reasoned past it, because the
execution comparison was thought to close it.

It did not, and this is the part worth remembering. Every execution check
compared **post-state**: lamports for all 894 accounts in both write sets, all
339 accounts the cluster changed that we might have missed, and the `u64` at
data offset 64 for all 268 changed Token and Token-2022 accounts. All of it was
correct, and none of it could see the bug, because the lattice hash does not
only depend on post-state -- it mixes **out** each written account's value in
the *parent* bank. The pre-state was the corrupted input, and no amount of
post-state comparison can observe it. That is why four hours of exhaustive,
genuinely-passing checks kept pointing away from the real cause.

Two conclusions were then drawn in turn, and both were wrong:

* that run 1's archive had bad lineage -- falsified when run 2, with a different
  snapshot from a different peer, diverged at snapshot+1 in exactly the same way;
* that both archives were suspect -- which was simply the first mistake with its
  loophole widened, and was wrong for the same reason. Both archives were fine.

## What to take from it

* **A stale read is invisible to post-state comparison.** When a hash depends on
  a previous value, verifying the new value proves nothing about it. Check the
  input the hash actually consumes.
* **Two components agreeing is not corroboration when they share a path.** The
  store and the validator agreed all along, and both were wrong, because the
  agreement was produced by the single call under suspicion.
* **`get_uncached` on a serving read path is a correctness bug, not a
  performance choice.** It is only safe where nothing unflushed exists.
* **The same patch fixed both problems.** Replay also went from 0.248 to ~1.0
  slots/s, because the stale reads were disk reads. One missing cache produced a
  wrong-state bug and a 19.6x slowdown, and the wrong-state bug was the one that
  cost four days.

## What still stands from the original investigation

* The store served 1.24 billion records and supplied index generation in
  **7.17 ms** with 417,254 storage files never opened.
* Its `data_len` and capitalization matched the snapshot manifest, and a full
  rescan later returned both byte-identical.
* Incremental pairing composed correctly on real mainnet archives: 1,250,519,174
  records from 258,381 files, 5,664,795 duplicates dropped, hash matching the
  incremental archive's filename.
* **`src:` in a version string is the tree's HEAD, not its content.** A binary
  reported `src:89e90f28` while containing a fix committed afterwards. Check for
  the code's own strings instead:

  ```bash
  strings agave-validator | grep -c "was live, so the tombstone is stored"
  ```

# The first slot after the snapshot diverged, and the store was innocent

On 2026-11-30 the node was re-bootstrapped from a full snapshot at mainnet
slot 475587729 and panicked nine minutes later, on the very first slot it
replayed:

```
Block { slot: 475587730, block_id: ... } has been finalized, however we have a
bank hash mismatch. The cluster bank hash is 81UH44vzNWx4iMJc1D3YSmWAHGQyPC5Z4ftYBWDJEkHJ
however we computed AX5yuLgG5mh8QVdeeU3qAmhS4TAXqmekkgxVZybnPSPW.
```

Every previous divergence in this project was ours. This one was not, and the
difference is worth recording because the method that established it is
reusable and most of it is cheap.

## The method: a bank hash has four inputs

From `Bank::hash_internal_state`:

```rust
let mut hash = hashv(&[
    self.parent_hash.as_ref(),
    &self.signature_count().to_le_bytes(),
    self.last_blockhash().as_ref(),
]);
hash = hashv(&[hash.as_ref(), lt_hash_bytes]);     // the accounts lattice hash
// and, only at a hard fork, one more mix -- which logs a warning
```

So a mismatch is exactly one of: the parent bank hash, the signature count,
the last blockhash, the accounts lattice hash, or a hard fork. Three of those
can be checked against the cluster for free, and the fourth can be
recomputed. Nothing here needed the node running.

## What was checked, and how

| input | method | result |
| --- | --- | --- |
| hard fork | it logs `hard fork at slot ...` | never logged |
| `last_blockhash` | `getBlock(475587730).blockhash` | identical |
| `signature_count` | sum of `signatures` over the block's 308 transactions | 330, identical |
| execution | every account the cluster changed, against ours | identical |
| `accounts_lt_hash` | recomputed from the store (below) | identical |
| **`parent_bank_hash`** | **nothing can check it** | **the remainder** |

### Execution, three times over

The first comparison was lamports for accounts in both our write set and the
cluster's: 894 accounts, zero mismatches, and the same 88 transactions failing.
That was not enough twice over, and both gaps had to be closed:

* **Accounts the cluster changed that we never wrote** would not appear in an
  intersection. There were 339 such changes; all 339 were in our write set.
* **Lamports are not where token balances live.** 322 of the 897 accounts
  written were Token or Token-2022 accounts, whose amount is a `u64` at offset
  64 of the account *data*. A token divergence would have been invisible to
  everything above while producing exactly this symptom. Decoding both sides:
  268 token accounts changed on the cluster, all present in our write set, and
  every comparable amount identical.

So the post-state of slot 475587730 was byte-correct, which also means the
store answered every read in that slot correctly.

### The lattice hash, recomputed independently

The store maintains its lattice hash incrementally, and
`the_incremental_hash_equals_a_full_rescan` pins that. So applying the slot's
writes to a store positioned at the slot's parent reproduces the delta a
validator would compute *if it read the same previous versions*. That is what
`lt-hash-check` does, and on ZFS the store can be cloned for it at no cost:

```bash
zfs snapshot data/solana@probe && zfs clone data/solana@probe data/solana-probe
lt-hash-check --store /probe/state-store --writes <post-state> --slot 475587730
```

```
lt_hash before   DmnaozukSus3a6sAHMZN49mcHyoz7JydFcDJmEBguq9D   (= the archive's checksum)
lt_hash after    D3GLcuWE6DixEUZGuq8jEeuELTWXmdegCHKW2g23xdc7
the validator's  D3GLcuWE6DixEUZGuq8jEeuELTWXmdegCHKW2g23xdc7
```

Equal. The validator's delta matches the store's own records exactly, so the
lattice hash is not where the bank hash diverged. Note what this does *not*
prove on its own: agreement between the validator and the store would also
occur if both omitted the same account. That is why the execution comparison
above had to be exhaustive in both directions first -- the two results are
only decisive together.

## The conclusion

At slot 475587729 the bank had the cluster's block (`blockhash
3iZUbEcRhsd5A6ytKa4i1WaqWbNofwRDM9B8axg416ad`, matching the cluster's
`previousBlockhash` for 730), the cluster's signature count (337), the
archive's lattice hash, and demonstrably correct accounts. The only input left
is its `parent_hash` -- slot 475587728's bank hash -- which arrives in the
snapshot manifest, is verified by nothing, and is exposed by no RPC.

**The snapshot's bank-hash lineage disagreed with the cluster.** Bank hashes
chain, so every bank built on that snapshot diverges at its first slot no
matter what else is fixed. The panic says as much: *restart from a snapshot >
475587730*.

This is elimination, not observation. No RPC serves a bank hash, the
blockstore held no certificate for 729, and `ledger/events` was empty, so the
cluster's value for 729 could not be read and compared. The residual risk is
an input outside `hash_internal_state`; that function was read in full to
bound it.

## What it clears

Everything of ours that was under suspicion:

* The store served 1.24 billion records and answered every read in slot
  475587730 correctly.
* It supplied index generation in **7.17 ms**, with 417,254 storage files never
  opened -- the memory claim of authoritative mode, demonstrated for the first
  time.
* Its `data_len` and capitalization matched the snapshot manifest
  (`accounts_data_len-from-snapshot` == `...-from-generate_index`).
* Its lattice-hash arithmetic matched a validator's.
* Patches `0014` and `0019`, the two previous divergence fixes, are not
  implicated.

## What to do differently

* **A snapshot's lineage is unverifiable, so treat the first replayed slot as
  the test.** It costs one slot to find out and the node tells you by
  panicking. There is no point hardening anything upstream of it.
* **Prefer a different peer on a re-bootstrap after a lineage mismatch.** The
  bad archive came from `84.32.186.102`; the replacement came from
  `45.154.33.14`.
* **`src:` in a version string is the tree's HEAD, not its content.** The
  binary reported `src:89e90f28`, which is patch `0018`, while containing
  `0019` -- it was built from a dirty tree and the fix was committed
  afterwards. Checking for the code's own strings settled it where the commit
  hash misled:

  ```bash
  strings agave-validator | grep -c "was live, so the tombstone is stored"
  ```

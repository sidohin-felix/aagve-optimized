# The accounts lattice hash

Everything else in this repo can store accounts and execute transactions
against them. None of it could say whether the resulting state was *right*.
This is the part that can, because the cluster publishes the same number: a
follower that computes a different one knows it has diverged.

## Why a lattice hash

It is homomorphic. Mixing a value in and mixing it out are inverses, and mixing
is commutative and associative, so the hash of the whole state can be updated by
the delta of a slot:

```text
total -= hash(account before)
total += hash(account after)
```

No tree to rebuild, no ordering to maintain, no rehashing of untouched
accounts. Mainnet writes about **1,086 distinct accounts per slot** (measured,
`docs/colored-pointers-measurements.md`), so a slot costs about 2,172 account
hashes however many accounts exist in total.

## The exact input, which is the part that silently diverges

From Agave's `AccountsDb::write_account_hash_input`:

```text
lamports    8 bytes, little-endian
data        variable, verbatim
executable  1 byte, 0 or 1
owner       32 bytes
pubkey      32 bytes
```

Concatenated with **no framing** — no length prefixes, no separators, no domain
tags. Agave's `write_part` is a plain `blake3::Hasher::update`; its
`BufferingHasher` exists only to hand BLAKE3 a 16 KiB prefix in one slice so its
SIMD batches stay full, and Agave asserts it does not change the digest. The
2048 bytes of BLAKE3 XOF output are then read as 1024 `u16` lanes, and mixing is
`wrapping_add` / `wrapping_sub` per lane.

Two fields are **not** in the input, and both are easy to get wrong:

- **`rent_epoch` is not hashed.** Agave's own fixture sets it to a distinctive
  `0x4142434445464748` precisely so that including it would change the answer.
- **The data length is not hashed.** The following fields are fixed-width, so
  the concatenation is still unambiguous.

A zero-lamport account hashes to the **identity**, not to a digest of its bytes.
That is what makes deletion work: a dead account contributes nothing, so
removing an account is just mixing its old hash out.

### This is verified, not asserted

`crates/accounts-lt-hash/tests/vectors.rs` reproduces the known-answer vector
from Agave's own `test_hash_stored_account` — a fixture built from distinct runs
of sequential bytes, so any error in field order or inclusion changes the
result:

```text
checksum = a01d698a 38a62837 e0e71dd0 442ebe59 8d144156 730eb67d aeb5a500 48af69b1
```

If that test passes, this repo's per-account hash is bit-identical to Agave's.
The `LtHash` primitive itself is the published `solana-lattice-hash` crate
rather than a reimplementation: being identical to the cluster matters more than
owning the code.

## Where it is computed, and why not where you would expect

The hash is maintained **inside the flush transaction**, not in `put`.

`put` is the obvious place and it is the wrong one. `put` knows whether an
account is resident in RAM, but a non-resident account's absence from RAM says
nothing about whether it exists on disk. Treating "not in RAM" as "new account"
would omit the old state from the hash — silently, and only for accounts that
had been evicted. Making `put` correct instead would mean a disk read before
every blind write.

At flush time the previous on-disk value of every changed account is cheaply in
hand: MDBX is about to be asked for that key's page anyway, so reading the old
record first is a warm read. The delta is accumulated while the transaction is
open and applied to the running total only after it commits, and the new total is
written into the `meta` table *in the same transaction* as the records and the
checkpoint slot. So the store is never consistent with a hash it has not fully
written, and a failed flush leaves the hash describing exactly what is still on
disk.

The consequence to know: **the hash describes the state as of the last flush**,
not after the last `put`. A per-slot hash therefore needs a per-slot flush.

## Two caveats that are real

1. **A store whose history was not hashed reports a hash over the changes it
   saw**, not over its contents, and the value cannot tell you which. For that,
   `recompute_lt_hash()` scans every stored account and `adopt_lt_hash()`
   persists the result; from then on the incremental path keeps it current. An
   unreadable stored hash refuses to open the store rather than quietly
   restarting from the identity.
2. **`recompute_lt_hash()` hashes what is on disk.** Anything dirty in RAM is
   not included, so flush first or the two differ by exactly those changes.

## The invariant under test

`the_incremental_hash_equals_a_full_rescan` runs five flushes mixing creations,
updates of accounts that have since been evicted to disk, and deletions, and
after each one asserts the incrementally maintained hash equals a full rescan.
That is the test that would catch the whole class of bug this code can have.

Alongside it: the hash returns to the identity when every account is closed, is
independent of write order and of how writes are split across flushes, does not
move when only `rent_epoch` changes, survives a reopen, and is maintained by
`bulk_load` including on its overwrite fallback path. End to end, in
`svm-runtime`, a transfer executed by the real SVM leaves a hash that matches a
rescan — and matches a store rebuilt by writing the same final balances, so the
hash depends on the state and not on the path to it.

## Measured cost

`cargo run --release --example cost -p accounts-lt-hash`, on an Apple M1:

| | |
| --- | --- |
| per-account hash, 165-byte token account | 2.68 µs (373,000/s) |
| per-account hash, empty data | 2.76 µs — the 2 KiB XOF dominates, data size barely matters until it is large |
| per-account hash, 10 KiB data | 37.4 µs |
| `mix_in` of one hash | 0.035 µs, 76x cheaper than computing one |
| **per slot** (2,172 hashes for 1,086 writes) | **5.8 ms, 1.45% of a 400 ms slot** |
| full rescan, 50M accounts | 134 s single-threaded |
| full rescan, 1B accounts | 2,679 s single-threaded (45 min) |

So the per-slot cost is not a problem, and the rescan is a bootstrap-time cost
that parallelises trivially — the mix is commutative, so threads can hash into
independent totals and sum them at the end.

## What this does *not* yet establish

The oracle exists. It has nothing to compare against yet.

- **Nothing fetches the cluster's hash.** Agave carries it on the bank, and
  comparing means either reading it from a replayed bank or getting it over RPC.
  Until then, the hash here is verified self-consistent and verified to use
  Agave's algorithm, but has never been checked against mainnet.
- **The store has no mainnet state.** There is still no bootstrap from an Agave
  snapshot, so the hash is over whatever this repo's tests put in. A correct
  hash of the wrong state is still the wrong answer.
- **The accounts lattice hash is not the bank hash.** It is one input to it. A
  follower that wants to verify a block needs the rest of what the bank hashes.
- **Epoch-boundary state is not maintained.** Sysvars updated per slot, and
  anything written at an epoch boundary, would change the hash in ways this
  repo does not yet produce.

The first of those is the next useful step: with a hash this repo trusts and a
hash the cluster publishes, divergence becomes a thing that can be detected
rather than reasoned about.

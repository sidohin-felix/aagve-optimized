# The bank hash divergence at slot 475287656

A verifying follower running in authoritative mode (MDBX state store as the
durable tier, no append-vecs, no accounts index) replayed mainnet slots
475287654 and 475287655 correctly, then diverged at 475287656:

```
BankHashMismatch(475287656,
    cluster  BE6KaBELcusEWzyNUj5ak6kY2RYL4YHypTPmUrUTyTFb,
    computed 31YP9mtyZbeVdmbyKFFgKQuNK9PgUSFPEsiYs2q5tuWA)
```

It reproduced identically across two runs, which is what made it worth
chasing rather than retrying.

## The cause, in one paragraph

`AccountsDb::is_ancestor_zero_lamport` is a **third** consumer of tier three,
beside `load` and `generate_index_from`, and the read seam did not cover it. It
asks the write cache and then goes straight to the accounts index. In
authoritative mode the index is empty, so it answered `None` — "no such
account" — for every account the store holds.

Its one caller, `write_accounts_to_cache`, uses `None` to mean the account is
*ephemeral*: created and closed inside this slot, therefore unable to affect any
hash, therefore safe to drop instead of storing a zero-lamport tombstone. With
the wrong `None` that reasoning inverts: **every account closed during replay
was classified ephemeral and its tombstone silently dropped**, so the account's
last live version stayed visible to every later slot.

## The evidence chain

Each step ruled out a family of causes rather than confirming a guess.

1. **Not the block.** For slot 656 the node's `parent_bank_hash`,
   `signature_count` (227) and `last_blockhash`
   (`DdvkfTjd2jtsym5FMrCaowqSTbHbyWsL6XWVMcBGmboz`) all match what a public RPC
   returns for that slot. `last_blockhash` is the block's PoH endpoint, so the
   same entries were replayed in the same order. Of the four bank-hash inputs
   only `accounts_lt_hash_checksum` could differ, so this was an accounts
   problem.

2. **Not a lost write.** `lose_track` never fired in any run (`grep -c "lost a
   write"` = 0), so the seam never disabled itself.

3. **Not the store's content.** The store's lattice hash is
   `Ac92EqNkAqkZcTMpeTEzKo1zjKm862kiX1E2hM9nupv3`, equal to the snapshot
   archive's own checksum and to the bank's `accounts_lt_hash checksum` at slot
   653. A 2048-byte sum over 1.24 billion accounts does not match by accident,
   so the content was right.

4. **Not the write path, and not durability.** `create_store_count=0` confirmed
   the append-vec bypass fired. `accounts_cache_size` went `num_slots` 1 → 2 → 3
   and `num_roots` 0 → 1 → 2 — monotonic, so **nothing was ever flushed**.
   Slots 654 and 655 were still in the write cache when 656 froze, which means
   tier one answered for everything they wrote and the store was never consulted
   for them. The store's checkpoint never leaving 475287653 was therefore
   correct behaviour, not a symptom.

5. **Execution diverged, not just the hash.** Comparing the node's own
   `bank_hash_details/475287656-*.json` against the cluster's `postBalances`
   for the same block: 505 of 517 shared accounts agreed, **12 did not**. Wrong
   balances mean wrong execution, which means wrong state was served.

6. **Named the account.** The three transactions behind the 12 wrong balances
   failed on the cluster with `InstructionError(2, Custom(3012))` — Anchor's
   `AccountNotInitialized` — and succeeded on this node. All three name the same
   two accounts with a cluster `preBalance` of 0. Asking the store:

   ```
   A3Q1gjN1isMMFnSGJtxBoTo5RxcY74FuLwS8L8CF9ndt HIT slot=475287365
       lamports=2157600 owner=TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb
       data_len=182
   C4iX2XQYS3HJfVgy3SQYiYomqNt22rV7B8LmtkXWj8Zz MISS
   ```

   A live Token-2022 account, from slot 475287365, that the cluster had closed.
   The program's initialized check passed instead of failing, the transaction
   went through, and the accounts lattice hash moved.

7. **Found the mechanism.** `num_ephemeral_accounts_skipped` equalled
   `num_removed_accounts` in *every* slot — 51 at 654, 45 at 655, 38 at 656,
   i.e. all of them. On a healthy validator most closed accounts existed
   beforehand, so those two numbers should differ by a lot. They were identical
   because the existence check could only ever answer `None`.

## The fix

`is_ancestor_zero_lamport` asks a serving source before falling back to the
index, mirroring `do_load`:

```rust
if let Some(shadow) = self.shadow_account_source.as_ref()
    && shadow.is_serving()
{
    return shadow.serve(pubkey).map(|(account, _slot)| account.lamports() == 0);
}
```

`serve` already filters zero-lamport records, so its `None` and this function's
`None` mean the same thing, and a hit is by construction the newest version the
store holds. The caller's two "do not store" outcomes — ephemeral and
ancestor-already-zero — collapse into one, which costs only the counter's
precision.

## What this says about the seam

Tier three has more consumers than the read path. The seam was built around
`load`, `write_accounts_to_storage` and `generate_index_from`, and that was not
the whole set. An audit of every `self.accounts_index` use in `accounts_db.rs`
reachable in authoritative mode leaves:

| site | reached | consequence |
| --- | --- | --- |
| `do_load` | yes | covered by the seam |
| `store_accounts_for_flush` → `update_index_for_flush` | no | bypassed before it |
| `generate_index_from` | yes | covered by the seam |
| `is_ancestor_zero_lamport` | yes | **was wrong; fixed** |
| `store_in_read_cache_if_newest` | yes | read cache never populates — performance only |
| `do_flush_slot_cache`'s zero-lamport skip | yes | **was wrong; fixed** — see below |
| `handle_pubkeys_removed_from_cache`, `purge_secondary_indexes_for_dead_keys`, `write_through_pubkeys` | yes | index maintenance; harmless on an empty index with no secondary indexes |
| `clean_accounts`, shrink, `purge_*`, `verify_index`, `print_index`, `contains` | no / debug | no storages to act on |

`store_in_read_cache_if_newest` is the remaining known gap and explains
`read_only_accounts_cache_entries=0` with `read_only_accounts_cache_misses=1380481`
— every tier-three read goes to MDBX. Fixing it means populating the read cache
from served accounts *and* invalidating it on write, since the authoritative
bypass skips the read-cache removal that `store_accounts_for_flush` normally
does. That is a staleness risk of exactly the kind documented above, so it is
deliberately not bundled with this correctness fix.

## Tools this needed

* `store-query` (`crates/state-store/src/bin/store-query.rs`) — reads base58
  keys on stdin and prints what the store holds for each, through
  `get_uncached`, the same call `serve` makes. The record's `slot` column is the
  point: it says whether the write path ever reached that account.
* `AGAVE_STATE_STORE_TRACE_KEYS` — a file of base58 keys the seam traces every
  read and write of. A divergence names its slot, Agave's `bank_hash_details`
  names every account written there, and feeding that list back in turns "a hash
  differs" into "this account was served this value at this slot".

## A fourth consumer, and how this audit missed it

Slot 475287741 diverged for the same reason as 475287656, in a different place,
and this table said that place was harmless.

`do_flush_slot_cache` decides whether a zero-lamport account is worth writing:

```rust
if should_store
    && account.is_zero_lamport()
    && !self.accounts_index.get_and_then(key, |entry| (true, entry.is_some()))
{
    // A zero-lamport account with no index entry has no older rooted version
    // in storage to shadow, so it can just be skipped
    should_store = false;
}
```

With an empty index `entry.is_some()` is always false, so the condition always
held and **every tombstone was dropped at flush**. The older version it would
have shadowed was never missing -- it was in the store, where the index cannot
see it.

The two divergences are the same misconception reached by different routes,
which is why fixing one did not fix the other:

| | slot 475287656 | slot 475287741 |
| --- | --- | --- |
| when the account was closed | before the snapshot | during replay, at slot 475287688 |
| which consumer decided | `is_ancestor_zero_lamport` | `do_flush_slot_cache`'s skip |
| what was lost | the tombstone was never stored | the tombstone was stored, then dropped on the way out |
| what the runtime then saw | a Token-2022 account the cluster had closed | an ATA the cluster had closed, so an idempotent create became a no-op |

**How the audit missed it.** I read `do_flush_slot_cache` at the line the grep
pointed at -- line 3489, near the end -- found `write_through_pubkeys` and
`purge_secondary_indexes_for_dead_keys`, and wrote down "index maintenance;
harmless". The decision that matters is 60 lines earlier, at the top of the same
function, and I never read it. Auditing a call site means reading the function,
not the line.

The instrumentation that settled it is worth keeping for the next one:
`ShadowAccountSource::note_zero_lamport_decision` lets accounts-db report which
branch it took for a key the source is tracing. It turned "the tombstone is
missing and I have three theories" into one line of log saying the tombstone was
correctly stored -- which moved the search downstream in a single run, after
several runs of reasoning had failed to.

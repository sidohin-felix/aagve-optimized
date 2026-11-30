# Why every bootstrap rescanned 1.24 billion records

The first validator start after a bootstrap scanned the entire store to learn
things the store already knew. It cost 2,226 s on a 188 GB store and 6,269 s on
a 387 GB one, and it happened every single time a store was bootstrapped.

The fix had already been written. It was applied to a binary that production
does not run.

## What the fast path needs

`bootstrap_info` answers startup's question from metadata when four
preconditions hold: the three running totals, and `indexed_owners` -- the
store's claim about which owners its owner index actually covers. When the
claim is missing it falls back to `scan_for_bootstrap`, which walks every
record.

The claim is checked **first**, and it is a property of the store, not of
whoever opened it. That distinction is the whole design: an opener's config
says what it *intends* to maintain, which says nothing about whether the index
was ever built.

## The measurement

`bulk_load` commits straight to MDBX, and `scan_for_bootstrap` calls
`persist_totals` when it finishes -- so the first start after a bootstrap
*repairs* the evidence of why it was slow. Both previous investigations looked
after the repair and found a healthy store.

So this time the bootstrap ran under `follower-up --no-exec`, and the store was
read by `store-meta`, which opens `Mode::ReadOnly` and writes nothing, before
any validator had opened it:

```
capitalization       638467948978928998
accounts_data_len    358912385640
live_accounts        1238370662
indexed_owners       ABSENT

checkpoint_slot      475887301
schema_version       2
accounts_lt_hash     2048 bytes
owner_index          0 entries
accounts             1243832272 records

fast path: DECLINES -- missing indexed_owners. Startup will pay a full scan.
```

All three totals present and correct. The claim absent. The owner index holding
**zero entries** -- not stale, not partial, never populated.

## The cause

`bulk_load` maintains the owner index only for the owners its config names:

```rust
if !self.config.indexed_owners.is_empty() {
    // ... maintain owner_index for rec.owner
}
// ...
Self::narrow_owner_claim(&txn, &meta, &self.config.indexed_owners)?;
```

With an empty list the first block is skipped and the second *narrows the claim
to nothing*, which deletes it. A load with no owners configured therefore
produces exactly what was measured: totals correct, index empty, claim gone.

`store-bootstrap` passes the owners, with a comment explaining this at length.
`follower-up` -- what systemd's `ExecStart` actually runs -- passed
`StoreConfig::default()`.

The reason the two disagreed is the interesting part. The owner list was a
`const` inside `store-bootstrap`'s **argument parser**. Nothing outside that
binary could reach it, so `follower-up` could not have shared the fix even in
principle. The knowledge lived somewhere only one of its two users could see.

## Why not just write the claim

Tempting, and much worse than the scan. The fast path checks the claim first,
so a claim over an empty index would make startup answer with *empty owner
lists* instead of scanning. Agave builds the stakes cache from those lists. A
2,226-second delay would have become a silently wrong validator.

The claim is only meaningful as a statement about an index that exists.

## The fix

`INDEX_OWNERS_OF_INTEREST` and `index_owners_of_interest()` now live in the
`state-store` crate, beside the claim they have to agree with. Both bootstrap
paths import them; `store-bootstrap`'s former `const` is a re-export.

Cost at load time: two 32-byte comparisons per record, and roughly 1.5M extra
`owner_index` puts out of 1.24 billion records. The APPEND path does not read
the old record, so the owner-index block adds no reads to it.

That estimate has since been measured rather than reasoned about. After the
scan ran and persisted what it had learned, the same store reads:

```
indexed_owners       2 owner(s)
                     Stake11111111111111111111111111111111111111
                     Vote111111111111111111111111111111111111111
owner_index          1363246 entries
fast path: SATISFIED -- startup answers from metadata
```

Two things worth having on the record. The owners the running node actually
asked for are exactly the two `index_owners_of_interest()` names, which
confirms the list against runtime rather than against the test that pins it.
And the index it had to build holds 1,363,246 entries -- 0.11% of the
1,243,832,283 records in the store, so the work the load now does instead is
0.11% more puts to avoid a full scan.

The scan that built it cost **2,095 s** (34.9 minutes), reported by
`generate_index` as `supplied by the shadow source in 2095801491us`, with
258,185 storages skipped.

## What the tests say, and why they passed

`a_store_bulk_loaded_without_owners_refuses_the_fast_path` and
`a_store_bulk_loaded_with_owners_claims_coverage` cover both sides of this
precisely, and both passed throughout. They were right. The store was never
wrong.

They could not catch it because the bug was in a caller's config, and the
caller is a `main()` that builds its `StoreConfig` inline. Tests that exercise
the store cannot see which config production passes it.

What actually prevents recurrence is structural: one definition, both callers
importing it. The test added alongside pins that definition to the stake and
vote program ids, spelled as bytes so a typo in the base58 cannot be matched by
the same typo in the test.

## The correction this supersedes

An earlier claim that the scan "recurs after every replay session" was wrong
and was retracted: `store-meta` showed both stores satisfied after 3,050 slots
of replay. It recurs after every **bootstrap**, which is rarer but is also
exactly when it is least affordable -- a rebuild already costs an untar and a
load before the scan starts.

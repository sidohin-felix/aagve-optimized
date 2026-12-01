# The read cache is safe, and nothing says why

The seam carries a warning about Agave's read-only accounts cache:

> Agave's read cache cannot be used for this: it decides what to keep by asking
> the accounts index, which authoritative mode leaves empty, and the
> authoritative write bypass skips the invalidation that normally removes
> entries on write. Populating it without that invalidation would serve stale
> accounts forever -- the slot-475287656 failure class.

Both halves of that are true, and `do_load` populates the cache on the
shadow-serve path anyway. That looks like a live correctness bug: a stale
tier-two entry would be served ahead of the store, and would present as a bank
hash divergence, which is the most expensive class of failure this project has.

It is not a bug. The reason is worth writing down, because it is three
functions away from the code that depends on it.

## Why a stale read would be possible

Tier two is checked before tier three, and its lookup asks only about ancestry:

```rust
self.read_only_accounts_cache
    .load(pubkey, |slot| ancestors.is_ancestor(slot))
```

Agave's own comment explains what makes that sufficient: *"It holds one version
per pubkey ... and flushing a newer version drops the entry, so a hit is the
newest version in storage."* The lookup never asks whether a newer version
exists. Invalidation-on-write is what makes a hit trustworthy.

And authoritative mode skips that invalidation. `store_accounts_for_flush`
returns early:

```rust
if let Some(shadow) = self.shadow_account_source.as_ref()
    && shadow.is_authoritative()
{
    self.offer_accounts_to_shadow(&accounts);
    return StoreAccountsForFlushStats { .. };
}
```

past the storage write, the index update, and the `flush_read_cache` block that
drops superseded entries. So an entry, once created, would never be invalidated:
the write goes to the store, the write cache entry is dropped on flush, and a
later read would hit the stale tier-two copy without ever consulting the store.

## Why it cannot happen

Entries can only be created by one function, and it needs an index entry to
exist:

```rust
fn store_in_read_cache_if_newest(&self, pubkey: &Pubkey, slot: Slot, ..) -> bool {
    self.accounts_index.get_and_then(pubkey, |entry| {
        let mut stored = false;
        if let Some(entry) = entry {      // <-- no entry, no store
            ...
        }
        (false, stored)
    })
}
```

Authoritative mode leaves the index empty -- that is where the 25 GB saving
comes from. So the lookup finds nothing, nothing is stored, and the cache stays
empty for the life of the process.

Measured on a live replay, not inferred:

```
accounts_index:            count=0  count_in_mem=0  estimate_mem_bytes=0
read_only_accounts_cache:  entries=0  data_size=0  hits=0  misses=32547
num_loaded_from_read_cache=0      num_loaded_from_index_storage=0
```

Zero entries, zero hits, every lookup a miss, every read answered by the store.
The dangerous call is a no-op.

## What this cost to learn, and the one change worth making

An experiment that skipped the populate call measured a clean null: 0.5579
slots/s against a control of 0.5569, inside a three-run spread of 0.2%. That
null is now explained -- it removed a call that was already doing nothing.

The hazard is that the safety is **emergent rather than stated**. It holds
because of a property of a different subsystem: the index is empty. Nothing in
the read cache, in `do_load`'s serve branch, or in `store_in_read_cache_if_newest`
says "this is only safe while the index is empty". If anything ever put entries
in the index under authoritative mode -- a partial index for some owners, a
future optimisation, a diagnostic that populates it -- the cache would begin
filling while the invalidation stayed bypassed, and the failure would appear as
a diverged bank hash with no obvious cause.

So the change worth making is not a fix but a guard: do not populate the read
cache when a shadow source is authoritative, and say why at the call site. It
turns a property that happens to hold into one that is enforced where it
matters, and it is free -- measured, not assumed.

## Correction

An earlier note in this investigation called the populate call "a latent
correctness fix" and suggested the deployed binary might be serving stale
accounts. That was wrong, and wrong in the direction that causes unnecessary
alarm: the mechanism is real, the precondition never obtains, and the metrics
above show it never obtained in any run. The populate call is harmless today.
It is the coupling that deserves attention, not the bug.

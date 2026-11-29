# The read seam

One patch against Agave (applies on top of `../tier2-follower`), adding an
optional second accounts store to `AccountsDb`'s load path.

`AccountsDb::load` is the single funnel for account reads — `Accounts::load`,
`load_with_filter` and `load_do_not_populate_read_cache` all reach it — so one
hook covers the whole per-transaction read path. The patch adds:

- `accounts-db/src/shadow_account_source.rs`: the `ShadowAccountSource` trait,
  with `observe` (compare against the authoritative answer) and `take_over`
  (answer instead of it).
- a `shadow_account_source: Option<Arc<dyn ShadowAccountSource>>` field, a
  `set_shadow_account_source` setter taking `&mut self`, and the hook in
  `load`.

In a normal validator the field is `None` and `load` pays one null check.

## Why the authoritative answer is handed over

A shadow source asked "what do you think?" in isolation tells you nothing,
because nobody knows whether its answer was right. Passing in what
`AccountsDb` is about to return lets it compare, count and complain next to the
load that produced the disagreement, while the value the runtime executes
against is unchanged.

## Why equality is not the test

The comparison logic lives in [`crates/shadow-store`](../../crates/shadow-store)
(`read_source.rs`), not in the fork, so it can be tested without Agave. The
reason it is more than an equality check:

`AccountsDb::load` answers from the **processing tip**. The shadow store holds
the **rooted frontier**, because writes are applied only when their slot roots
— see [`docs/shadow-store.md`](../../docs/shadow-store.md). Those differ by
roughly 32 slots, so for any account written recently the two answers *must*
disagree, and a plain equality check would report a flood of correct
behaviour as failure.

So a comparison has three outcomes:

| verdict | meaning |
| --- | --- |
| `Agree` | same answer, or both say the account does not exist |
| `Stale` | they differ, and a buffered write for that pubkey explains it |
| `Diverged` | they differ with nothing pending to explain it |

Only `Diverged` means something is wrong. A zero count over a long run is what
would justify letting the store serve reads through `take_over`.

## Not done

**Nothing installs a source yet.** The trait, the field and the hook exist and
compile; wiring an implementation in requires the validator to construct one,
which means the fork taking a dependency on this repo's crates. That is route
2's intended end state and is the next step.

**Serving reads needs a per-account slot.** `AccountsDb::load` returns
`(AccountSharedData, Slot)`, and callers use that slot — address lookup table
deactivation checks, for one. `AccountRecord` has no slot field; the store
tracks only a global checkpoint. So `take_over` cannot be implemented
faithfully until each record carries the slot of its last write, which means
+8 bytes per record and a codec version bump.

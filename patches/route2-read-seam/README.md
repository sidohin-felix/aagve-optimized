# The read seam

One patch against Agave (applies on top of `../tier2-follower`), putting an
alternative accounts store at **tier three** of the load path.

## Why tier three

`AccountsDb::load` is not one lookup, it is three:

| tier | what it is | fork-aware? |
| --- | --- | --- |
| 1 | the write cache, `load_latest(pubkey, ancestors)` — unrooted slots | **yes**, walks ancestors |
| 2 | the read cache — newest-in-storage, hot reads | by an ancestor check |
| 3 | the accounts index and the storage files — the durable state | no |

A replacement belongs at the third and only the third, and that placement earns
three things:

* **Forks stay Agave's problem.** Tier 1 keeps answering per-fork, so replay of
  unrooted slots reads its own writes *above* the seam. A store holding only
  rooted state could not do that and now does not have to.
* **The index leaves the read path.** Tier 3 is its only read-path consumer,
  and Agave's in-memory accounts index is what costs 100+ GB at mainnet scale.
  A serving source is asked before the index is touched, which is where the
  memory saving actually comes from.
* **The slot comes from here.** Tier 3 answers `(account, slot)` with the slot
  from the index's slot list, and callers use it — address-lookup-table
  deactivation among them. That is why `AccountRecord` carries the slot an
  account was last written at.

An earlier version of this patch hooked `AccountsDb::load` — the whole path.
That is the right place to *verify* against all three tiers and the wrong place
to *serve* from, because serving there answers unrooted reads out of rooted
state. It was moved.

## Verify, then serve

The two are exclusive per read, because they cannot both happen: comparing
needs the authoritative answer, and serving means not computing one.

- `is_serving()` false — the index and storage answer, and `observe()` is handed
  that answer so the source can check itself. Nothing changes for the validator.
- `is_serving()` true — `serve()` answers and the index is not consulted. Only
  worth switching on after observing has been clean for a long run.

The index lookup is no longer `?`-ed early, because a missing entry is an answer
a source must be shown: inventing an account is as wrong as losing one.

## The precondition serving relies on

Tier 3 is ancestor-filtered — it finds the newest *stored* version visible from
`ancestors`. A source holding one version per account, the newest rooted one,
substitutes faithfully only while storage holds nothing unrooted. That is
normally true because the write cache flushes on root, but it is a precondition
rather than a guarantee — and it is exactly what observing measures. A source
that disagrees here is reporting that the precondition does not hold.

## Why equality is not the test

The comparison logic lives in [`crates/shadow-store`](../../crates/shadow-store)
(`read_source.rs`), free of Agave's types so it can be tested without them.
Three outcomes:

| verdict | meaning |
| --- | --- |
| `Agree` | same answer, or both say the account does not exist |
| `Stale` | they differ, and a buffered write for that pubkey explains it |
| `Diverged` | they differ with nothing pending to explain it |

Comparing at tier 3 rather than at `load` removes the roughly 32-slot skew
between the processing tip and the rooted frontier, so `Stale` should now be
rare — it covers only the window where a write has rooted and reached storage
but the plugin has not applied it yet, or the reverse. `Diverged` is the only
outcome that means something is wrong, and a zero count over a long run is what
would justify turning `is_serving` on.

## Not done

**Nothing installs a source yet.** The trait, the field, the setter and the
hook exist and compile, and `solana-runtime` still checks clean. Wiring an
implementation in needs the validator to construct one, which means the fork
taking a dependency on this repo's crates — route 2's intended end state, and
the next step.

**Serving is untested.** `is_serving` returns false by default and nothing has
returned true yet, so the serve path has compiled but never run.

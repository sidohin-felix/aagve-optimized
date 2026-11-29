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

## How a source is installed

Three pieces, all in the fork:

1. **`AccountsDbConfig::shadow_account_source`** — an
   `Option<Arc<dyn ShadowAccountSource>>` on the config, which `AccountsDb::new`
   installs. The config is already threaded from the command line down to the
   constructor, and the setter needs `&mut self`, so by the time anything else
   could reach the db it is behind an `Arc`. Carrying it on the config avoids
   that entirely.
2. **`state-store-source/`** — a small crate in the fork implementing
   `ShadowAccountSource` over this project's `StateStore`, reusing
   `shadow-store`'s `ReadVerifier` for the comparison. The glue has to live in
   the fork because the trait is Agave's and the store is ours; a copy is kept
   here under `fork-crate/`.
3. **The validator** builds one in
   `validator/src/commands/run/args/accounts_db_config.rs` from
   `AGAVE_STATE_STORE_PATH`. An environment variable rather than a flag on
   purpose: this is an experimental seam, and a flag would imply it is
   supported.

The crate takes this repo by relative path, assuming it sits beside the Agave
checkout. Adjust it for your layout.

## What it does and does not do yet

**Reads only, verification only.** `is_serving()` returns false, so the
validator's behaviour is unchanged and the store is never asked to answer. The
serve path compiles and has never run.

**No writes.** Nothing on this side populates the store; it reads one built
elsewhere — by `snapshot-reader` from a snapshot, or by the `shadow-store`
Geyser plugin in an earlier run. So the store does not follow the validator as
it advances, and once replay passes the slot the store was built at,
disagreements are expected rather than meaningful.

That is why the first useful run halts the validator at the snapshot's own
slot: then every read is against state the store actually holds, and a non-zero
`diverged` count means something real. Closing the gap means taking over the
*write* path too, so `store_accounts` reaches this store instead of the
append-vecs — and that is what finally makes Agave's index removable.

## The build blocker: two bindgens, one clang-sys

Linking this project's crates into the fork currently **breaks the RocksDB
build**, and the diagnosis took three wrong turns worth recording.

The symptom is `librocksdb-sys`'s build script panicking:

```text
thread 'main' panicked at clang-sys/src/lib.rs:
a `libclang` shared library is not loaded on this thread
```

RocksDB has nothing to do with the accounts store — it is Agave's
**blockstore**, holding the ledger. `accounts-db` references it zero times. It
is in the graph because any `agave-validator` binary links the `ledger` crate,
and it will stay there regardless of what replaces the accounts store.

What was ruled out, in order:

* **A missing libclang.** It is present (`libclang-18.so.18`), and setting
  `LIBCLANG_PATH` changes nothing either way.
* **A parallel-build race in clang-sys's lazy loading.** Building
  `librocksdb-sys` alone with `-j1` fails identically.
* **An ancient `clang-sys`.** The lock pinned 1.2.2, from 2021. Moving it to
  1.9.1 changes the line number in the panic and nothing else.

What it actually is: `state-store` → `libmdbx` → `mdbx-sys` brings
**`bindgen 0.73.2`** into a graph that already contains RocksDB's
**`bindgen 0.72.1`**. Both are build-dependencies, so Cargo unifies their
features, and they want different things from `clang-sys` — one its static
linking, the other its `runtime` dynamic loading. With both features on,
`clang-sys` takes the runtime path, which expects a thread-local library that
nothing has loaded. Hence the panic, and hence why it only appears once our
crates are in the graph: `FRESH_WITHOUT_OURS_RC=0`, a clean fresh build with
them removed.

So MDBX's own build dependency is what breaks RocksDB's build. Ironic, and
entirely on this side rather than the environment's.

An earlier A/B that seemed to clear our crates was worthless and should not be
repeated: removing them reverted `librocksdb-sys` to a build-script hash whose
artifact was already cached, so it "succeeded" in 0.44 s without building
anything. Any future test of this has to force a fresh build, which is what
`CARGO_TARGET_DIR` into a scratch directory is for.

**Next thing to try**, in order of preference: a `mdbx-sys` feature that uses
pre-generated bindings instead of running `bindgen` at all, which removes the
second bindgen from the graph; a newer `libmdbx` whose `mdbx-sys` agrees with
RocksDB's bindgen; or vendoring the MDBX bindings in this repo. Fighting the
`clang-sys` version is the one approach already known not to work.

Until it is resolved, **no validator binary containing the read seam exists**,
so the seam compiles and has never run.

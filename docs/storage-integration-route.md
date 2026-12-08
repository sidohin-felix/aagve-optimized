# Which way the store gets into a node

The design note offered two routes and called the choice open:

> - New replayer on `solana-svm` (accounts via `AccountLoadCallback`). Cleanest
>   storage layer, but bank-level logic must be reimplemented and kept in sync
>   with Agave. This is what Mithril did in Go.
> - Replace `accounts-db` behind Agave's `Bank`. Reuses all bank logic, but
>   touches a very large API.

Everything built so far serves the first route. This is the measurement that
decides whether it should.

## Measured, against the Agave tree and its history

| | lines | commits, last 6 months |
| --- | --- | --- |
| `accounts-db` | 33,791 | **302** |
| `runtime` | 72,003 | **466** |
| `runtime/src/bank.rs` | 7,411 | 159 |
| `svm` | 12,302 | 141 |
| `program-runtime` | 15,244 | 99 |
| `svm-callback` | — | **6** |
| `lattice-hash` | — | 8 |

Commit counts are from the GitHub API for `anza-xyz/agave`, not from the local
shallow clone, which has five commits and would have reported nonsense.

### There is no trait

`AccountsDb` is not abstracted. `BankRc` holds a concrete `Arc<Accounts>`,
which holds a concrete `Arc<AccountsDb>`, and `accounts-db` declares no trait
for a storage backend — its eight public traits are `IsZeroLamport`,
`Contains`, `IsLoadable`, `StorableAccounts`, `SecondaryIndexEntry`,
`AccountsUpdateNotifierInterface`, `IndexValue` and `DiskIndexValue`, none of
which is a seam for a different store.

So route 2 is **a fork, not a plugin**. That is worth stating plainly because
"replace accounts-db behind Bank" sounds like implementing an interface, and it
is not.

### But the seam is small, and the design note was wrong about it

Across `runtime`, `core`, `ledger`, `rpc` and `validator`, only **24 distinct
names** are reached on an `accounts_db` binding:

```text
accounts_index  add_root  add_root_and_flush_write_cache
alive_account_count_in_slot  as_ref  calculate_accounts_lt_hash_at_startup_from_index
clean_accounts_for_tests  contains  enable_bank_drop_callback  finish_startup
generate_index  generate_index_from  get_storages  initialize_storages
latest_full_snapshot_slot  mark_banks_removed  next_id  notify_bank_creation
paths  print_accounts_stats  purge_slot  set_latest_full_snapshot_slot
skip_initial_hash_calc  stats
```

Almost all of it is **startup, snapshot and slot lifecycle** — not the
per-transaction path. The per-transaction path goes through the `Accounts`
wrapper's 18 public methods, of which the ones that matter are `load`,
`load_with_filter`, `load_do_not_populate_read_cache`, `store_accounts`,
`lock_accounts`, `unlock_accounts` and `add_root`.

And `AccountsDb`'s public *fields* are barely used from outside: `storage` 0
uses, `accounts_cache` 0, `write_version` 0, `shrink_stats` 0,
`accounts_index` 2. So the struct's internals are genuinely internal, despite
being declared `pub`.

Coupling by file: `runtime` 23 of 85 files, `validator` 10 of 41, `core` 5 of
90, `ledger` 2 of 45, `rpc` 1 of 19 — and **`svm` 0 of 39**, because the SVM
already reaches accounts only through the callback this repo implements.

"A very large API" is not what the tree says. The contract is roughly 40
entry points, most of them lifecycle.

## The asymmetry that actually decides it

Not size — failure mode.

**Route 1 fails silently.** You reimplement bank behaviour, so every one of
those 466 runtime commits is a behavioural change you must notice and mirror.
Nothing checks you. A missed fee rounding, a missed feature gate, a missed
sysvar update compiles cleanly and diverges from consensus. Your only oracle is
the accounts lattice hash — which this repo now has, and which tells you *that*
you diverged, long after *why*.

**Route 2 fails loudly.** You run Agave's actual bank, so all 466 commits of
consensus behaviour come for free and correctness there is upstream's problem.
What you own is the storage layer behind ~40 entry points, and when upstream
changes one of them you get a build error. Most of those 302 accounts-db
commits land in code you replaced, so they are not rebases — they are changes
you can ignore.

For a system whose entire purpose is to be trusted about chain state, prefer
the failure mode the compiler catches.

## Recommendation: route 2, scoped so the follower never writes snapshots

A large part of `accounts-db` exists to bound storage growth and keep snapshots
servable, not to serve reads:

| | lines |
| --- | --- |
| `ancient_append_vecs.rs` | 2,627 |
| `append_vec.rs` | 2,524 |
| `split_file/` | 4,013 |
| `accounts_index.rs` | 2,494 |
| `accounts_cache.rs` + `read_only_accounts_cache.rs` | 1,550 |

plus 32 functions in `accounts_db.rs` whose names contain `shrink`, `clean` or
`ancient`.

A verifying follower that **bootstraps from someone else's snapshots and never
serves its own** does not need that machinery. MDBX bounds growth by reusing
pages; there are no append-vecs to shrink, no ancient storages to combine, and
no snapshot archive to produce. That removes most of the hard half of
accounts-db from scope, and it is a property of the product, not a shortcut:
a follower is not a snapshot source.

What this repo already has maps onto route 2 directly:

- `colored-index` + `state-store` replace the index, the storage files and both
  caches — the four things `AccountsDb` actually holds.
- `accounts-lt-hash` serves
  `calculate_accounts_lt_hash_at_startup_from_index`, which is literally one of
  the 24 seam methods, and already computes the same value Agave does.
- `snapshot-reader` serves `initialize_storages` / `generate_index`, the
  startup path.
- `svm-runtime` stops being the integration path and becomes what it is good
  at: a harness for exercising the store against the real SVM in isolation.
  That is ~270 lines, and its tests remain useful.

So nothing substantial is thrown away by choosing route 2, and the `svm-runtime`
work is what proved the store can serve the SVM at all.

## Where the store actually goes: tier three

`AccountsDb::load` is not one lookup, it is three tiers, and knowing which one
`state-store` replaces settles most of the design:

| tier | what it is | fork-aware? |
| --- | --- | --- |
| 1 | `accounts_cache.load_latest(pubkey, ancestors)` — the write cache, holding unrooted slots | **yes**, walks `ancestors` |
| 2 | `read_only_accounts_cache.load(pubkey, ..)` — newest-in-storage, hot reads | by an ancestor check |
| 3 | `accounts_index.get_with_and_then(..)` → `get_account_accessor` → storage | no, it is the durable state |

**`state-store` replaces tier three, and only tier three.** That has three
consequences worth stating plainly, because each removes a problem that looked
hard:

* **Forks are not our problem.** Tier 1 keeps holding unrooted slots and
  answering per-fork, which is exactly what the shadow store cannot do — it
  holds the rooted frontier by design. Replay of unrooted slots reads its own
  writes out of the write cache, above us.
* **Tier 3 is the only read-path consumer of Agave's in-memory accounts
  index.** Agave keeps that index in memory by default
  (`--accounts-index-limit unlimited`, `IndexLimit::InMemOnly`), which the
  design note estimates at ~100–150 GB at ~1B accounts — an estimate, not a
  measurement, and `--accounts-index-limit` already bounds it without replacing
  anything. Displacing tier three is where a replacement's saving would come
  from, so
  displacing tier 3 is precisely where the RAM win comes from — not from
  anything in tiers 1 and 2.
* **Tier 3 is what returns the slot.** It answers `(account, slot)`, the slot
  coming from the index's slot list, and callers use it — address-lookup-table
  deactivation among them.

That last point is why `AccountRecord` now carries `slot`, the slot an account
was last written at, distinct from the store's global checkpoint slot. It costs
eight bytes per record (104 B → 112 B) and a codec version bump, which refuses
a store written by the previous build rather than misreading its records. It is
deliberately **not** part of the accounts lattice hash, because Agave does not
hash it — so adding it changed no hash, which the real-snapshot test confirms.

The read seam in the fork (`patches/route2-read-seam`) now sits at tier three,
below both caches. It first hooked `AccountsDb::load`, the whole path — the
right place to *verify* against all three tiers, and the wrong place to *serve*
from, because serving there answers unrooted reads out of rooted state. Moving
it also improved the comparison: the answer handed over now comes from storage
rather than from state up to ~32 slots ahead, so disagreements that were
unavoidable skew are gone.

Verifying and serving are exclusive per read, because they cannot both happen:
comparing needs the authoritative answer and serving means not computing one.
With `is_serving()` false the index and storage answer and `observe()` checks
against it; with it true, `serve()` answers and **the index is not consulted** —
which is where the memory saving comes from, since tier three is the index's
only read-path consumer.

One precondition, stated rather than assumed: tier three is ancestor-filtered,
so a source holding one version per account substitutes faithfully only while
storage holds nothing unrooted. Normally true, because the write cache flushes
on root — and it is exactly what observing measures.

## Steps 3 and 4 are one change, not two

I described the remaining work as four steps: observe, serve, stop writing
append-vecs, then stop populating the index. The third and fourth are the same
change, and the reason is a 32-bit struct.

`AccountInfo` is what the accounts index stores as its value:

```rust
pub enum StorageLocation {
    AccountsFile(AccountsFileId, Offset),
}

pub struct AccountInfo {
    store_id: AccountsFileId,
    account_offset_and_flags: PackedOffsetAndFlags,  // 31-bit offset + zero-lamport bit
}
const _: () = assert!(size_of::<AccountInfo>() == 8);
```

One variant. No `Cached`, no `External`, nowhere to say "this account lives in
another store" — and a static assertion pinning the size so adding one is a
deliberate change to the index's wire shape, not an oversight to patch around.

So the index's only vocabulary for an account is *a file and an offset into
it*. Stop writing the append-vec and there is no offset to record; the
`AccountInfo` is meaningless. Keep the index and you must keep writing
append-vecs. **There is no halfway: either Agave's index and its storage files
both stay, or they both go.**

Which means the current arrangement is not a stepping stone toward the memory
win. It is a stable, useful configuration — the store writes alongside and
checks itself — and it is not one step away from anything.

### What going the whole way requires

Removing the index means taking over its consumers. Measured, by call site:

| consumer | needed by a follower? |
| --- | --- |
| `clean_accounts` → `accounts_index.scan` (`accounts_db.rs:1500`) | **No.** MDBX reuses pages; there are no append-vecs to clean or shrink |
| snapshot generation → `get_storages` | **No**, for a follower that bootstraps from others' snapshots and serves none |
| `update_secondary_indexes` | **No**, when `account_indexes` is empty, which is a follower's default |
| `scan_accounts` for RPC (`accounts_db.rs:2451`) | **This is the cost.** See below |

### The capability that was given up

**Decided: yes, give it up — and the door was left open.** Authoritative mode
is implemented and off by default; what follows is why the cost was accepted
and what reversing it would take.

> **Correction, 2026-12-08.** Everything below about the *store* still holds:
> `ColoredIndex` is keyed by pubkey and an owner-keyed scan is a full pass. The
> *consequence* does not. At the pinned Agave (`27e36ed`),
> `getProgramAccounts`, `getTokenAccountsByOwner`,
> `getTokenAccountsByDelegate`, `getTokenLargestAccounts`, `getLargestAccounts`
> and `getSupply` have all been removed from the validator's RPC — a grep of
> `rpc/src/rpc.rs` finds none of them. So no RPC method asks this store for a
> scan, and `--full-rpc-api` no longer implies one. The capability is still
> absent; nothing on the RPC surface exercises it. The three places that stated
> the old consequence have been corrected. See
> [token-account-balance-rpc.md](token-account-balance-rpc.md).

`getProgramAccounts` and friends resolve through Agave's *secondary* index:
owner → accounts. `ColoredIndex` is a hash index keyed by pubkey and nothing
else. `AccountRecord` carries an `owner`, but there is no index on it.

So those calls degrade from an indexed lookup to a **full scan of the store** —
every account in MDBX, per call. At an assumed 500M accounts and 165 B mean
size, roughly 160 GB of reads, on the order of 50 s. Not impossible; not a
serving path.

For a verifying follower — replay, verify, point lookups — that is an
acceptable trade, and it is now stated as one in three places rather than
implied: `--full-rpc-api` has been **removed** from
`dist/config.lowmem.json` (with a test in `follower-config` that fails if it
comes back), and authoritative mode refuses to turn on unless
`AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS=1` says so out loud. For anything
serving general RPC the trade is wrong, which is why that variable exists
instead of a default.

**Reversing it costs little, later.** A second MDBX table,
`(owner ‖ pubkey) → ()`, turns `getProgramAccounts` into a range scan over a
contiguous prefix. Maintaining it needs the account's *old* owner at write
time, to delete the stale entry — which is exactly the read `write_batch`
already does to compute the lattice-hash delta. One extra put and one extra
delete inside a transaction that is already open. It is unbuilt because nothing
queries it yet, not because it got harder.

That was a product decision, not an implementation detail, and it was made
before the work rather than discovered partway through.

### The safe ordering

1. **Observe.** `diverged=0` sustained. Nothing below is safe without it, and
   it has never been run.
2. **Serve reads.** Reads come from the store; the index is still built, so
   this is reversible by unsetting one variable.
3. **Then, as one change (now implemented):** stop writing append-vecs, stop
   calling `accounts_index.upsert`, and disable the consumers above. This is where the
   memory is reclaimed and where the project stops being able to fall back.

   This step turned out to have **two** halves rather than one. The write path
   was the expected half. The other is `generate_index_from`, which builds the
   index at startup by scanning the storage files — a path that has nothing to
   do with the write path, and that would have rebuilt the whole index from the
   snapshot before replay even began. Without that second bypass, step 3 saves
   no memory at all on a node that bootstraps from a snapshot. It is answered
   from the store now: hash, capitalization, data length, and the stake/vote
   owner lists, from one MDBX pass.

   The consequence is a prerequisite the first two states do not have: **the
   store must already hold the state before the node starts**, because the
   append-vecs are no longer what the index is derived from.

Doing 3 before 1 would mean removing the fallback before establishing that the
replacement answers reads correctly.

## First milestone, if route 2 is taken

Narrow and falsifiable: **a forked `agave-validator` that replays mainnet
blocks with `AccountsDb`'s read and write path served by `state-store`, and
whose accounts lattice hash matches the cluster's.**

That requires, in order:

1. A machine that can hold mainnet state and ledger. Everything below is
   blocked on this; the current box has 32 GB of RAM against the 128–192 GB
   this needs.
2. A real snapshot, read by `snapshot-reader`, to stand up
   `initialize_storages` and `generate_index` — plus parsing the bank, which is
   where the cluster's own lattice hash lives.
3. The `Accounts` load/store/lock path backed by `state-store`, with the
   lifecycle methods (`add_root`, `purge_slot`,
   `add_root_and_flush_write_cache`) mapped onto flush and checkpoint.
4. Replay, and then the comparison that makes all of it mean something: our
   hash against the bank's.

Step 4's *algorithm* half is already done, and earlier than this plan assumed:
the hash this repo computes over a real validator's snapshot equals the hash
that validator recorded, so the hash function and the account input are
confirmed correct rather than merely self-consistent — see
[accounts-lattice-hash.md](accounts-lattice-hash.md). What step 4 still has to
show is that *replay* keeps it correct slot by slot, which is the part that
needs the fork running.

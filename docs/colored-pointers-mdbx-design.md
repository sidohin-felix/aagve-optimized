# Full-state Solana follower: colored-pointer cache over an MDBX store

As of 28 Nov 2026 · Agave reference: `anza-xyz/agave` commit `27e36ed`

> **Measured since this was written.** See
> [colored-pointers-measurements.md](colored-pointers-measurements.md) for the
> numbers and [../crates/colored-index](../crates/colored-index) for a working
> implementation of the index described below.
>
> * **Risk 1 (write volume) was overstated by ~150×.** The arithmetic here is
>   right; the input was wrong by one flush interval. This document assumes
>   50,000 distinct accounts change *per slot*. Measured over 150 consecutive
>   mainnet slots, about 1,100 change per slot, and about 50,000 accumulate per
>   **150** slots. With the ~150-slot flush interval proposed here, that is
>   292 GB/day at 400 ms slots, not 43 TB/day — about 11 years on a 1200 TBW
>   drive. Cold state in sorted immutable files is not needed to make this work.
> * **The interior-page claim holds, and is conservative.** Branch pages
>   measure ~1.04% of tree pages, extrapolating to ~3.3 GB for a billion
>   accounts rather than the 5–6 GB estimated here.
> * **"~4 KB per distinct changed account" is correct**, measured at 4,030 B
>   (0.98 pages). But an 8 KB program account takes 3 overflow pages and so
>   costs 3 pages per change.
> * **Deduplication is worth ~3.2×, not the 100×+ the hot-account framing
>   implies.** Most accounts mainnet touches in a minute are touched once.
> * **The epoch-boundary write spike remains unmeasured** and is now the main
>   open risk to write volume.

## Summary

Keep the **full account state locally in an MDBX B+tree on NVMe**, and keep only the **active set in RAM**, indexed by a hash table of **8-byte colored pointers**. Changes are held in RAM and **flushed to MDBX in batches**; a crash replays blocks from the last checkpoint. Every block is still fully verified locally against the finalized bank hash. No witnesses, no remote state.

Estimated result (to be measured): **~16–32 GB RAM, ~1 TB NVMe, 8 fast cores**, versus 256 GB+ RAM for an Agave validator.

Scope: a non-voting, non-producing node that verifies mainnet and feeds the ZMQ transfer stream (see `solana-follower-plan.md`).

## Why this combination

| Problem | Solved by |
| --- | --- |
| Agave keeps an index entry for every account in RAM (~100–150 GB at ~1B accounts, estimate) | MDBX is the index for cold state; its interior pages (~5–6 GB) stay in page cache |
| Most accounts are idle (est. 75% not accessed for 6+ months) | Only the active set lives in RAM |
| An index entry needs its full pubkey (32 B) plus metadata | Colored pointer: 8 B, pubkey kept only in the record |
| B+tree write amplification: every changed account rewrites a 4 KB page | Dirty accounts batched in RAM; one write per account per flush interval, not per slot |
| Startup rebuilds Agave's index from a snapshot | MDBX reopens instantly; replay only from the last checkpoint |

## Architecture

```
            shreds/entries (Turbine)
                     │
          ┌──────────▼──────────┐
          │ Prefetcher           │  reads account lists as blocks arrive,
          │                      │  loads misses from MDBX before replay
          └──────────┬──────────┘
                     │
   ┌─────────────────▼──────────────────┐
   │ Replayer (SVM)                      │ ◄── AccountLoadCallback
   │  per-bank overlays for unrooted     │
   │  blocks; lattice hash; bank hash    │
   └─────────────────┬──────────────────┘
                     │ rooted writes
   ┌─────────────────▼──────────────────┐
   │ RAM tier: active set                │
   │  colored-pointer hash table         │
   │  records (clean / dirty)            │
   └───────┬───────────────────▲────────┘
     flush │ (every N slots)   │ miss → read
   ┌───────▼───────────────────┴────────┐
   │ MDBX on NVMe: full state       │
   │  accounts DB + meta (checkpoint)    │
   └────────────────────────────────────┘
```

## Colored-pointer index

One 8-byte slot per **RAM-resident** account (not per account on chain). Accounts not in the table are looked up in MDBX.

```
63  62 61 60 59 58           48 47                                   0
[tier ][D][R][P][ fingerprint  ][ pointer to in-RAM record (48 bit)  ]
 2 bit  1  1  1     11 bit                     48 bit
```

| Field | Meaning |
| --- | --- |
| `tier` | `00` RAM record · `01` known absent (negative cache) · `10` load in flight · `11` reserved |
| `D` (dirty) | Changed since the last flush; pinned in RAM until flushed |
| `R` (referenced) | Set on access; cleared by the CLOCK eviction sweep |
| `P` (pinned) | Never evict (sysvars, hot programs, stake accounts before an epoch boundary) |
| `fingerprint` | Bits of the pubkey hash not used for the bucket; avoids most full-key compares |
| `pointer` | Address of the in-RAM record, which holds the full 32-byte pubkey |

- Open-addressing table, bucket chosen by pubkey hash. On a fingerprint match, compare the full key in the record.
- Pointer bits are masked before dereferencing; Intel LAM or ARM top-byte-ignore are optional speedups, not requirements.
- Size: 8 B × active accounts. 50M active accounts ≈ 400 MB. **Measured
  correction:** open addressing cannot run at 100% load, and the implementation
  targets ~70% and rounds to a power of two, so 50M active accounts means 2^27
  slots and about **1.07 GB**, not 400 MB. Still small against the ~100 GB an
  Agave accounts index would take, but the naive figure is half the real one.
  See [../crates/colored-index](../crates/colored-index).
- Updates to an entry are single 64-bit atomic writes (CAS), so readers never see a torn entry.

## MDBX layout

**Engine.** libmdbx, not LMDB: longer keys, on-the-fly geometry (file growth/shrink), better page reclamation. Rust options to evaluate: `libmdbx`/reth's bindings for MDBX, `heed` (LMDB) only as a fallback.

**Databases inside one environment**

| DB | Key | Value |
| --- | --- | --- |
| `accounts` | pubkey (32 B) | lamports u64, owner (32 B), executable, data |
| `meta` | fixed keys | checkpoint slot, bank fields at checkpoint (incl. accounts lattice hash, epoch stakes), schema version |
| `stake_index` | pubkey | empty (set of stake accounts, for epoch-boundary prefetch) |

**Settings**

- 4 KB pages (larger pages raise write amplification for random keys).
- `MDBX_NOMETASYNC`-style relaxed sync is acceptable: durability comes from checkpoint + replay, not from each commit.
- Large values (programs up to 10 MB) go to overflow pages. Alternative if this fragments: store blobs above a threshold in an append-only side file and keep only an offset in MDBX.
- Read transactions must be short (per transaction batch). A long-lived reader pins old pages and makes the file grow.
- Single writer: the flush thread.

## Read path

1. Look up the pubkey in the colored-pointer table.
   - `tier=RAM` → set `R`, return record.
   - `tier=absent` → return `None`.
   - `tier=in flight` → wait for the prefetch.
2. Not in table → short MDBX read transaction → insert into RAM (`tier=RAM`, clean) or as `absent` → return.
3. Unrooted blocks first check their bank overlay (writes from that fork), then the table.

The replayer hands accounts to the SVM through `AccountLoadCallback::get_account_shared_data` (`svm-callback/src/lib.rs`).

## Write path

1. Executed block results go into that bank's overlay (one overlay per unrooted bank; few under Alpenglow's ~150 ms finality).
2. The lattice hash update needs each account's previous value; it was already loaded for execution.
3. On root (finalization): merge the overlay into the RAM table, set `D` on every changed entry. Abandoned forks drop their overlay.
4. Closed accounts (lamports 0) become `tier=absent`, dirty, and are deleted from MDBX at the next flush.

## Flush and checkpoint

- Trigger: every N rooted slots (start with ~150 slots ≈ 1 minute) or when dirty bytes exceed a limit.
- One MDBX write transaction:
  1. Put all dirty records, sorted by pubkey (better page locality).
  2. Delete closed accounts.
  3. Write `meta`: checkpoint slot, bank fields, lattice hash at that slot.
  4. Commit.
- Clear `D` on flushed entries; they become evictable.
- A hot account changed 1,000 times in the interval is written once. Accounts touched once still cost one leaf page each.

## Crash recovery

1. Open MDBX, read `meta` → checkpoint slot S and its bank fields.
2. Replay blocks S+1 … tip from the local ledger window, rebuilding the RAM tier.
3. Requirement: the ledger window (`--limit-ledger-size` equivalent) must cover well over one flush interval.

No full-state rebuild, no index generation: restart time ≈ replaying a minute or two of blocks.

## Prefetching

- Every transaction lists all its accounts up front (address lookup tables are accounts, usually active). The prefetcher reads account keys from entries as shreds arrive, before replay of that block starts.
- Misses are read from MDBX in parallel (NVMe random read ~100 µs vs a 400 ms → 200 ms slot).
- Epoch boundary: rewards touch every stake account. Use `stake_index` to load and pin stake accounts during the last slots of the epoch, unpin after rewards are paid.

## Bootstrap

1. Download one full snapshot (+ incremental) from a snapshot source.
2. Stream its account storage files; keep the newest version of each pubkey.
3. External sort by pubkey, then bulk load with MDBX's append mode (much faster than random inserts).
4. Recompute the accounts lattice hash from the loaded state; compare it, and the resulting bank hash, with the snapshot's bank fields and the finalized block footer at that slot. Anchor trust in a recent finalized bank hash from a source you trust.
5. Write `meta` with that slot as the first checkpoint; start replay.

## Sizing (estimates, to be measured)

| Resource | Estimate | Driver |
| --- | --- | --- |
| RAM | ~16–32 GB | MDBX interior pages ~5–6 GB + active set + dirty records + program cache + colored index |
| Disk | ~1 TB NVMe | MDBX full state ~500–750 GB (B+tree fill factor) + ledger window + headroom |
| CPU | 8 fast cores | Replay is unchanged; Agave's clean/shrink/flush jobs disappear |
| Network | Turbine block feed | Unchanged |
| Writes | depends on distinct accounts per flush | ~4 KB per distinct changed account per flush |

Interior-page estimate: ~495 GB state / ~1B accounts ≈ 500 B per account ≈ 8 per 4 KB leaf ≈ 125M leaves; upper levels ≈ 5–6 GB.

## Risks

1. **Write volume.** ~~If many distinct accounts change per flush interval, page rewrites dominate. Illustration at an assumed 50,000 distinct accounts per slot with no repeats: ~500 MB/s at 400 ms slots.~~ **Measured and downgraded:** ~1,100 distinct accounts change per slot and ~50,235 per 150-slot flush interval, at a measured 4,030 B written per distinct changed account — 292 GB/day at 400 ms slots, 583 GB/day at 200 ms. A single 1200 TBW NVMe lasts 11 years and 5.6 years respectively. The Erigon-3-style mitigation (cold state in sorted immutable files with background merges) is not required. Two caveats survive: flushing every slot rather than every 150 raises this to 1.9 TB/day at 200 ms slots, which is a drive every 1.7 years, so the flush interval is load-bearing; and the epoch-boundary spike, where rewards touch every stake account, is still unmeasured.
2. **Active-set size unknown.** RAM budget depends on accounts touched per hour/day/week.
3. **Integration size.** Agave's `Bank` is tightly coupled to its `accounts-db` crate. Two routes:
   - New replayer on `solana-svm` (accounts via `AccountLoadCallback`). Cleanest storage layer, but bank-level logic (sysvars, fees, rewards, epoch transitions, feature activation, lattice hash) must be reimplemented and kept in sync with Agave. This is what Mithril did in Go.
   - Replace `accounts-db` behind Agave's `Bank`. Reuses all bank logic, but touches a very large API.
4. **Consensus-critical correctness.** Any divergence shows up as a bank-hash mismatch and halts the follower; it cannot publish wrong data, but it can stall.

## Measure first

- [x] Distinct writable accounts per slot, and repeats across 10, 100, 150 slots → flush interval and write volume (`scripts/measure_account_churn.py`; 1,086/slot, dedup 0.308 at 150 slots)
- [ ] Active-set size (accounts + bytes) over the last hour, day, week → RAM budget. **Still the most important unmeasured number**: it is what decides whether the 16–32 GB estimate holds. Needs the Tier 1 follower with Geyser account notifications; RPC cannot answer it.
- [ ] Cold misses per block (accounts not touched in the last day) → prefetch load
- [ ] Stake account count and bytes → epoch-boundary pinning, and the write spike that goes with it
- [x] Prototype: bulk-load mainnet-shaped keys/values into MDBX; measure write rate, file growth, drive wear at 400 ms and 200 ms slots (`crates/mdbx-bench`; 4,030 B per changed account, ~1.04% branch pages)

All of these can come from logging account keys per slot on the tier 1 follower (Geyser account notifications or the transaction stream).

## Code pointers (Agave `27e36ed`)

| Path | Relevance |
| --- | --- |
| `svm-callback/src/lib.rs` | `AccountLoadCallback`, `TransactionProcessingCallback`: how the SVM loads accounts |
| `runtime/src/bank.rs` | `hash_internal_state`: bank hash = parent hash, signature count, last blockhash, accounts lattice hash |
| `runtime/src/bank/accounts_lt_hash.rs` | Lattice hash updates need `prev_account` for every write |
| `entry/src/block_component.rs` | `BlockFooterV1`: footer bank hash and finalization certificate |
| `accounts-db/src/accounts_db.rs` | Agave's current store (write cache 15 GB, read cache ~3 GB defaults) |
| `accounts-db/src/accounts_index/` | Agave's per-account in-RAM index being replaced |
| `svm/src/transaction_balances.rs` | Pre/post balance collection used by the ZMQ plugin |

# A low-memory follower, and what it is not

This is the configuration to ship and test. Read the second half before
drawing conclusions from it, because what it does is narrower than the design's
eventual claim.

## What the binary contains

- The **Tier 2 follower patches**: `--follower` skips the TPU and the
  `BlockCreationLoop`, `--follower-no-serve-repair` also skips serving repair.
  No voting, no block production, no repair service for others.
- The **tier-three seam**: `state-store` wired into `accounts-db`'s durable
  read and write path, verifying itself. Off unless
  `AGAVE_STATE_STORE_PATH` is set.
- The **authoritative switch**: `AGAVE_STATE_STORE_AUTHORITATIVE=1` makes the
  store the durable tier outright — no append-vec written, no index entry made.
  This is the one that frees the memory, it is **off**, and it refuses to turn
  on without two further variables. See "Running it" below. Nothing in this
  bundle has run against a validator in any of the three states.

## Where the memory actually goes

Measured defaults, not estimates:

| | default | this config |
| --- | --- | --- |
| accounts-db write cache | **15 GB** (`WRITE_CACHE_LIMIT_BYTES_DEFAULT`) | 2 GB |
| accounts index | **`unlimited` — the entire index in RAM** (`--accounts-index-limit` default; `IndexLimit::InMemOnly`) | `25GB`, the most aggressive supported value |
| our store, 33.5 M resident accounts | — | ~9 GB (`cargo run --example budget -p shadow-store`) |

Both are one flag each, and together they are the whole supported saving.

`--accounts-index-limit` is the important one and it is easy to get wrong. The
default is `unlimited`, which keeps **every index entry in memory** — the disk
index exists but is only created for `IndexLimit::Threshold(_)`, never for
`InMemOnly`. Setting a limit caps index RAM and spills the remainder to the
disk-backed index, at lower read performance. The available values run
25GB/50GB/100GB/200GB/400GB/800GB, and that ceiling is itself informative about
the real scale.

So the design note's "~100–150 GB at ~1B accounts" — which it labelled an
estimate — is about the right shape for a default-configured validator, and
`--accounts-index-limit` is the supported way to bound it today without
replacing anything.

## What this does NOT do

**It does not stop Agave populating its accounts index.** That was the goal
behind shipping this, and it is not in here, because the index is not only read
by tier three. Measured: 30 call sites in `accounts_db.rs` alone, including
`upsert` (the write path), `scan` and `scan_accounts` (RPC and clean),
`handle_dead_keys` and `delete` (cleaning), `update_secondary_indexes`,
`latest_slot` and `contains`. Removing it means reimplementing clean, shrink,
snapshot generation and account scans on top of `state-store` — the
"replace accounts-db" end state, not a configuration change.

Doing it before the seam has been *observed* would also be backwards: nothing
has yet confirmed `state-store` answers tier-three reads correctly on a real
workload. That measurement is one run away and it gates everything after it.

**So this binary runs MDBX alongside accounts-db, not instead of it.** It costs
more memory than a stock validator, not less. The saving above comes from the
write cache and from follower mode, not from the new store.

## Running it

```bash
# Verify only: index and storage still answer, our store checks itself.
AGAVE_STATE_STORE_PATH=/data/solana/state-store \
AGAVE_STATE_STORE_ACTIVE_ACCOUNTS=33554432 \
AGAVE_STATE_STORE_RECORD_CAPACITY=67108864 \
AGAVE_STATE_STORE_REPORT_EVERY=1000000 \
  agave-validator --config /data/solana/config.json ...
```

The config is checked against the real schema, not hand-written and hoped for:

```bash
cargo run --example check_config -p follower-config -- dist/config.lowmem.json
```

That is worth doing after any edit. It caught two mistakes in this file's first
draft — `--no-voting` and `--private-rpc` emitted twice, because the
`validator` section already adds them, and `--no-os-network-limits-test`, which
is not a flag this build has.

Watch for `state-store source:` lines. The field that matters is `diverged`:

- `diverged=0` sustained across a replay is what justifies the next step.
- anything else names the accounts that differed and which field differed.
- `trustworthy=false` means our store lost a write and has stopped reporting —
  that is a bug here, not a consensus divergence, and they must not be confused.

Only once `diverged` holds at zero is `AGAVE_STATE_STORE_SERVE=1` reasonable.
That stops the index being *consulted* on reads. It does not stop it being
*built* — that is the third state:

```bash
AGAVE_STATE_STORE_SERVE=1 \
AGAVE_STATE_STORE_AUTHORITATIVE=1 \
AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS=1 ...
```

**That is the one that frees the memory**, and it took two separate bypasses to
get there.

The obvious one is the write path: stop writing append-vecs and index entries
as accounts are flushed. That cannot be split in two — the index's only way to
describe an account is a file and an offset into it
(`StorageLocation::AccountsFile`, one variant, inside an 8-byte `AccountInfo`
with a static size assert), so an entry cannot point outside the append-vecs.
Both go, or neither does.

The one that is easy to miss is **startup**. `generate_index_from` is a
separate path: it scans every storage file and inserts every account into the
index directly, before replay begins. With only the write bypass, a node
bootstrapping from a snapshot builds the *entire* index once and then merely
never adds to it — the RAM is spent either way. So in authoritative mode that
function is answered from the store instead: the lattice hash it already
maintains, the sums of lamports and data lengths, and the stake/vote owner
lists, all from one pass over MDBX.

That pass replaces a scan of every append-vec, so it is comparable startup
work, not extra. But it means the store **must already hold the state** — see
the prerequisite in `state-store.env`.

Three things about it, in order of how much they will hurt:

1. **It is not reversible by restarting.** From the first flush onwards the
   append-vecs no longer hold current state. Going back means re-bootstrapping
   from a snapshot. Treat enabling it as a destructive change to the accounts
   directory.
2. **Owner-keyed scans cannot be served.** This store is keyed by pubkey
   alone, with no secondary owner map. Hence the third variable, which exists
   so this cannot be switched on without saying so.
   `patches/route2-read-seam/README.md` describes the secondary MDBX table that
   would bring it back, and why deferring it costs nothing.

   This item used to say `getProgramAccounts` stops working, and gave that as
   the reason the config no longer passes `--full-rpc-api`. At the pinned Agave
   that method — and every other scan-shaped one — has been removed from the
   validator's RPC, so the flag no longer implies a store scan. It is still
   omitted, for the smaller reason given in
   `docs/token-account-balance-rpc.md`.
3. **There is no fallback left.** In the first two states a hole in the store is
   survivable: the append-vecs still hold the truth. Here they do not, so the
   source drops out of authoritative mode the moment it loses a write, and the
   node fails loudly instead of answering from a store with a gap in it.

Enabling it without `AGAVE_STATE_STORE_SERVE=1` is refused rather than
honoured, because reads would still go to an index nothing is writing — which
reports *every account as absent*.

## What to expect to go wrong

- **Memory.** Two stores at once. On anything under ~128 GB, expect the node
  to struggle on mainnet regardless of the write-cache setting.
- **`diverged` climbing immediately.** Most likely the store was bootstrapped
  from a different slot than the validator booted at, or not bootstrapped at
  all. A store built by `snapshot-reader` from the same snapshot the validator
  loads is the only configuration where zero is expected.
- **Replay stalling after a clean start.** The known risk in the follower
  patches: skipping the `BlockCreationLoop` means `PohRecorder` never enters
  Alpenglow mode or gets its initial reset. Unproven either way — no node has
  finished syncing with these patches.
- **The RAM tier filling.** `trustworthy=false` with a `RamFull` message means
  `active_accounts` is too small for the real active set, which nothing has
  measured yet.

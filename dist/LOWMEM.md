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

## Where the memory actually goes

Measured defaults, not estimates:

| | default | this config |
| --- | --- | --- |
| accounts-db write cache | **15 GB** (`WRITE_CACHE_LIMIT_BYTES_DEFAULT`) | 2 GB |
| accounts index | already **disk-backed** in 5.0 — `drives` is set unconditionally and `is_disk_index_enabled()` is `disk.is_some()` | unchanged |
| our store, 33.5 M resident accounts | — | ~9 GB (`cargo run --example budget -p shadow-store`) |

The write cache is the single biggest supported saving available, and it is one
flag. The index being disk-backed by default is worth knowing: a good deal of
the "Agave keeps 100+ GB of index in RAM" framing in this project's own design
note predates that and overstates the in-memory part.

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
That stops the index being *consulted* on reads. It still does not stop it
being *built*.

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

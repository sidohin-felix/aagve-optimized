# Deploying to a production-grade box

One file to upload. Everything else is in it.

## Which file

```
dist/follower-lowmem-<date>-auth.tar.gz
```

**Not** `solana-follower-linux-x86_64-ubuntu2404-*.zip`. That is the older
ZMQ-transfer-stream bundle: it has no state-store seam in its binary, and its
plugin is `libzmq_transfers.so`, a different thing entirely. It is kept only so
the earlier track can still be reproduced.

Check what you have before uploading:

```bash
sha256sum -c follower-lowmem-20261129-auth.tar.gz.sha256
```

`MANIFEST.txt` inside the archive records the binary's own sha256, the commits
it was built from, and which switches are set. If the manifest and the file you
have disagree, the file is not the one that was tested.

## Requirements

**Ubuntu 23.10 or newer.** The binaries need `GLIBC_2.38` / `GLIBCXX_3.4.30`;
they were built on 24.04 (glibc 2.39) and will **not** run on 22.04
(glibc 2.35). `ldd --version | head -1` to check. For 22.04, build from source
with `build-2204.sh`.

Nothing needs installing to run it. The plugin links only `libc` and
`libgcc_s`; MDBX is compiled in statically, so there is no libmdbx package to
find.

**RAM.** With `--accounts-index-limit 25GB`, a 2 GB write cache and a 33.6M
account RAM tier, plan on a **64 GB** host. The shipped sizing does not fit in
16 GB — see the table in `state-store.env` and lower
`AGAVE_STATE_STORE_ACTIVE_ACCOUNTS` if the box is smaller.

**Disk.** Mainnet accounts plus ledger plus the MDBX store. 2 TB NVMe is the
realistic floor; the store is additional to Agave's own accounts directory,
not a replacement for it, until state 3.

## Install

```bash
sudo useradd -r -m -d /data/solana -s /bin/bash solana 2>/dev/null || true
sudo mkdir -p /data/solana && sudo chown solana:solana /data/solana
```

```bash
tar xzf follower-lowmem-20261129-auth.tar.gz
sudo -u solana cp -r follower-lowmem-20261129-auth/* /data/solana/
```

Then the host setup in `INSTALL.md` — kernel tuning and file descriptors. Both
are mandatory; Agave refuses to start without the first and dies minutes in
without the second.

```bash
sudo cp /data/solana/solana-follower.service /etc/systemd/system/
sudo systemctl daemon-reload
```

The identity keypair is not in the bundle and must not be:

```bash
sudo -u solana solana-keygen new -o /data/solana/identity.json --no-bip39-passphrase
```

A follower never votes, so this identity holds nothing and stakes nothing. It
is a network identity, not a validator key.

## The configs, and which one does what

| File | What it controls |
| --- | --- |
| `config.json` | The validator's whole command line, as data. Paths, entrypoints, the index limit, the write cache. `bin/follower-args` turns it into argv, so no flag list exists in a script to drift. |
| `state-store.env` | **Which of the three seam states the node runs in.** Read by systemd. This is the only file to edit when changing state. |
| `solana-follower.service` | The unit. File descriptor limits, a clean `ExecStop` through the admin socket, and `EnvironmentFile=` pointing at the above. |

Two things in `config.json` worth knowing rather than discovering:

* `--accounts-index-limit 25GB` is the most aggressive value Agave accepts. The
  default is `unlimited`, meaning the entire index in RAM.
* There is **no `--full-rpc-api`**, deliberately — though not for the reason
  this line used to give. It said the store cannot answer `getProgramAccounts`.
  At the pinned Agave that method, and every other scan-shaped one, **no longer
  exists in the validator's RPC at all**, so the flag no longer implies a store
  scan. What it does still register is `rpc_bank` and `rpc_full`: block and
  transaction history methods on a node with a pruned ledger and no Bigtable,
  and `simulateTransaction`, which spends replay CPU this node has none of to
  spare. That is a smaller reason than the old one, and it is the real one.
  See [../docs/token-account-balance-rpc.md](../docs/token-account-balance-rpc.md).
  `--private-rpc` is emitted by the config builder already.

## Start it

```bash
sudo systemctl enable --now solana-follower
```

```bash
sudo journalctl -u solana-follower -f
```

Then watch the seam, which logs to the validator's own log:

```bash
sudo tail -f /data/solana/logs/validator.log | grep -E "state-store source:"
```

## What you are looking for

The line to watch:

```
state-store source: serving=false authoritative=false stored=N observed=N served=0 diverged=0 trustworthy=true
```

* **`diverged` must stay 0.** It is the only number that means something is
  wrong with the store's answers. Anything else names the accounts that
  differed and which field differed on each.
* **`trustworthy=false`** means the store lost a write and stopped reporting.
  That is a bug on our side, not a consensus divergence. Do not read the two as
  the same thing.
* `served=0` is correct in state 1. The store is not answering reads yet.

**This has never run.** Not on mainnet, not on a test cluster, in none of the
three states. The store itself has been exercised — the Geyser-plugin path,
same store and no Agave changes, tracked a live validator through 102 slots and
932 replay writes and matched — but that is evidence about the store, not about
this seam inside `accounts-db`. Expect the first run to find something, and
treat `diverged > 0` as information rather than as failure.

## Bootstrapping the store, for state 3

### First, the dataset it lands on

On ZFS the store needs **its own dataset, created before the bootstrap**,
because `recordsize` only applies to newly written data -- getting this wrong
costs a full re-bootstrap to fix, not a property change:

```bash
sudo zfs create -o recordsize=32K -o compression=lz4 -o primarycache=all -o atime=off data/solana/state-store
```

`primarycache=all` is the one that matters -- `metadata` forbids ARC from
retaining a single data page of an `mmap`-backed store, and flipping it was
worth 26% of replay throughput. Do **not** set it on the parent dataset: the
snapshot archives beside the store are read sequentially and the ledger is
rocksdb.

`recordsize=32K` is the inherited default, and stating it is documentation
rather than tuning. Matching `StoreConfig::page_size` with `4K` looks obvious
and was measured: replay came out even to within 1%, while the bootstrap got
13% slower, the first-start scan 2.82x slower, the store 2.06x larger, and lz4
fell from 2.32x to 1.06x because a 4 KB record on an `ashift=12` pool is a
single sector. The 8x read amplification is real and ARC absorbs ~97% of it.

Verify it is a dataset and not a directory that silently inherited the parent:

```bash
zfs list -o name,recordsize,primarycache data/solana/state-store
```

See `docs/zfs-store-tuning.md` for the measurements, and for the two traps that
follow from this -- `zfs snapshot data/solana@x` no longer covers the store, and
ARC is capped at 8G.

### Then the bootstrap

Authoritative mode answers Agave's startup index generation from the store, so
the store must already hold the state. There is a tool for it, and it is the
only thing that puts state in:

```bash
sudo systemctl stop solana
```

**Stop the validator first, and mean it.** A running Agave creates and removes
append-vecs continuously as it flushes, shrinks and cleans, so reading its
accounts directory races against it and dies on a vanished file.

**And check the snapshot load actually finished.** If the node was stopped
while `snapshot_storage_rebuilder` was still logging `rebuilt storages for N
slots`, `accounts/run/` is a partial image — bootstrapping from it would load
state that was never consistent. Confirm with:

```bash
sudo grep -c "rebuilt storages" /data/solana/log/validator.log
```

If in doubt, bootstrap from the **archive** instead. It cannot change under you
and its filename carries the checksum to verify against:

```bash
sudo mkdir -p /data/solana/extracted
sudo tar --use-compress-program=unzstd \
  -xf /data/solana/snapshots/remote/snapshot-<SLOT>-<CHECKSUM>.tar.zst \
  -C /data/solana/extracted
```

Either way, `store-bootstrap` finds the storage files itself — `accounts/run/`
for a node's own directory, `accounts/` for an extracted archive:

```bash
sudo /data/solana/bin/store-bootstrap \
  --snapshot /data/solana/extracted \
  --store /data/solana/state-store \
  --active-accounts 8388608 \
  --streaming
```

`--streaming` is not optional at mainnet size: the sorted path holds every
account in memory at once. The streaming path reads storage files in ascending
slot order and lets later writes override earlier ones, which is what makes
the newest version of a duplicated pubkey win.

Pass `--expect-hash <CHECKSUM>` — the checksum in a snapshot archive's
filename — to have the result verified rather than reported. It refuses to load
into a store that already has a checkpoint, because loading twice would
overwrite records replay had advanced past, which corrupts silently.

Then start again. The log should say `store is bootstrapped to slot N` and
`serving=true authoritative=true`.

## Upgrading an existing store

One upgrade costs a single slow start, and it is worth knowing before it
surprises you.

The store now records which owners its index actually covers
(`META_INDEXED_OWNERS`), because the fast path's precondition is a property of
the store rather than of whoever opened it. A store bootstrapped before that
change has no such record, so the first start after upgrading cannot take the
fast path and rescans every record instead -- about 37 minutes on a mainnet
store. That scan writes the record, and every start after it is fast again.

Nothing is wrong during that start. The log says which path was taken:

```
state-store source: supplying index generation from the store -- ... live accounts
```

Appearing within a second or two means the fast path; appearing half an hour
after `Building accounts index...` means the scan. A store bootstrapped by a
current `store-bootstrap` builds the index during the load and never pays it,
because `--indexed-owners` now defaults to the stake and vote programs.

## Changing state

Edit `/data/solana/state-store.env`, then:

```bash
sudo systemctl restart solana-follower
```

One state at a time. State 3 is not reversible by restarting — read the warning
in that file before uncommenting it.

## Backing out

States 0 to 2 back out by editing `state-store.env` and restarting; the
append-vecs and the index are intact the whole time.

From state 3 there is no restart that undoes it. Wipe the accounts directory
and re-bootstrap:

```bash
sudo systemctl stop solana-follower
sudo -u solana rm -rf /data/solana/accounts/* /data/solana/state-store
# then comment out AUTHORITATIVE in state-store.env and start again; it will
# fetch a snapshot and rebuild both.
```

## Clearing a dead slot

A slot the node marked dead stays dead. The mark lives in the blockstore, not
in memory, so a later run does not re-execute the slot -- it skips it and votes
`Skip` on everything after it, which looks exactly like being block-starved on
repair. A fix for a divergence at that slot cannot be tested until the mark is
cleared, and nothing in the validator clears it.

```bash
sudo systemctl stop solana
sudo prlimit --nofile=1000000 /data/solana/bin/agave-ledger-tool \
    -l /data/solana/ledger blockstore dead-slots
sudo prlimit --nofile=1000000 /data/solana/bin/agave-ledger-tool \
    -l /data/solana/ledger blockstore remove-dead-slot <slot>
sudo systemctl start solana
```

`prlimit` is not optional. Over SSH the tool inherits a 1024 file-descriptor
limit, cannot raise it itself, and exits with `Nofile { desired: 1000000,
current: 1024 }` before opening the blockstore -- which it reports as an error
about descriptors, not about the ledger, so it reads like a broken tool rather
than a missing ulimit. `--ignore-ulimit-nofile-error` makes it continue
instead, but a blockstore is better opened with the descriptors it wants.

Stop the node first: the writing subcommands need the blockstore lock, and
`dead-slots` otherwise opens RocksDB read-only and disables its compactions
while it looks.

## Re-bootstrapping from the tip

When the store's checkpoint falls below the oldest slot the blockstore still
holds, the node is **stuck, not behind**: replay needs blocks that have been
deleted, repair cannot reach back that far, and no restart changes it. See
`docs/replay-outran-its-ledger.md` for how that happens. The only way out is a
fresh snapshot near the cluster tip, which discards the store.

Check first, because the two numbers are the whole diagnosis:

```bash
sudo /data/solana/bin/follower-up /data/solana/config.json --status
```

```bash
sudo prlimit --nofile=1000000 /data/solana/bin/agave-ledger-tool -l /data/solana/ledger bounds
```

If `checkpoint_slot` is below the lower bound, the gap is unbridgeable.

### Keep the evidence

A re-bootstrap destroys the only copy of the state that failed, and cluster
snapshot archives age out, so the archive the store was bootstrapped from is
not re-downloadable. Move it aside rather than wiping in place -- a rename
inside the dataset is instant, whatever the size:

```bash
sudo mkdir -p /data/solana/evidence && sudo mv /data/solana/state-store /data/solana/ledger /data/solana/evidence/
```

Move the stale archive out of `snapshots/remote/` too. `follower-up` picks the
**newest** archive by slot, so leaving it there is harmless -- but leaving it
where Agave can also see it is not worth the thought.

### The five things that are not obvious

1. **`systemctl start solana` cannot do the fetch.** The unit runs
   `follower-up` first, which refuses when there is no archive to bootstrap
   from -- the situation a re-bootstrap starts in. The fetch phase runs the
   validator directly, with `tools/fetch-phase-run.sh`.
2. **A manual run switches the seam off for free.** Every
   `AGAVE_STATE_STORE_*` variable is read by systemd's `EnvironmentFile=` and
   by nothing else, so a validator started from a shell has none of them set.
   Nothing creates a store and nothing writes shadow records into the one
   `store-bootstrap` is about to load. That is not cosmetic: stray
   pre-bootstrap records would be hashed along with the archive's and the load
   would fail its hash check. **Do not edit `state-store.env` for this.**
3. **`--no-snapshot-fetch` must go back on before the final start.** The
   bootstrap takes over an hour, and Agave re-downloads any local snapshot
   older than `--maximum-local-snapshot-age` (2500 slots). Leave fetching
   enabled and the node boots a bank at a *newer* slot than the store's
   checkpoint -- reintroducing the mismatch this whole procedure exists to
   cure.
4. **Wipe `accounts/` and `snapshots/snapshots/` before the final start.** A
   clean stop writes a fastboot bank snapshot at whatever slot replay reached,
   which is *above* the archive slot. The final start must rebuild the bank
   from the archive, so the bank and the store's checkpoint are the same slot.
5. **Delete any `incremental-snapshot-*` archive before the final start** --
   unless `follower-up` is new enough to pair it, see below.
   The fetch phase downloads one whether you want it or not, and **you want
   it.** `follower-up` loads the incremental on top of the full archive and
   the store ends up at the incremental's slot -- `newest_incremental_for`
   pairs them on Agave's own rule, `full.slot() == incremental.base_slot()`,
   so a leftover from an earlier bootstrap is ignored. That is tens of
   thousands of slots of replay saved, and on a chain that this node only
   just keeps pace with, it is the difference between starting an hour
   behind and starting twelve.

   **This paragraph used to say the opposite.** It told you to delete the
   incremental, because at the time `follower-up` ignored it -- `parse_archive`
   stripped the prefix `snapshot-`, which `incremental-snapshot-` does not
   have -- so the store would be bootstrapped to the full archive's slot while
   Agave booted the bank from full *plus* incremental, putting the bank tens of
   thousands of slots above the checkpoint. Observed on the 2026-11-30
   re-bootstrap: full at 475587729, incremental at 475630137, a gap of 42,408
   slots. That was fixed; this instruction was not, and following it would now
   throw away the thing it was written to protect. `scripts/fetch-stopper.sh`
   has waited for the incremental since its first version for exactly this
   reason, which is how the contradiction was noticed.

### The procedure

```bash
sudo systemctl stop solana-fastboot.timer && sudo systemctl disable solana-fastboot.timer
```

```bash
sudo systemctl stop solana
```

Turn fetching on, regenerate argv, and run the validator directly:

```bash
sudo python3 -I -c 'import json;p="/data/solana/config.json";d=json.load(open(p));d["validator"]["no_snapshot_fetch"]=False;json.dump(d,open(p,"w"),indent=2)'
```

```bash
sudo /data/solana/bin/follower-args /data/solana/config.json | sudo tee /tmp/argv-fetch.txt >/dev/null
```

```bash
sudo sh -c 'nohup setsid /data/solana/bin/fetch-phase-run /tmp/argv-fetch.txt </dev/null >/data/solana/log/fetch-phase.log 2>&1 &'
```

Watch for `Highest available snapshot slot is N`, then wait for
`snapshots/remote/snapshot-N-<checksum>.tar.zst` to appear. Stop as soon as it
does -- everything the validator does after that is work the real start
redoes:

```bash
sudo /data/solana/bin/agave-validator --ledger /data/solana/ledger exit --force --skip-health-check --skip-new-snapshot-check
```

Then undo the fetch flag, clear what must be rebuilt from the archive, and
hand the rest to the unit:

```bash
sudo python3 -I -c 'import json;p="/data/solana/config.json";d=json.load(open(p));d["validator"]["no_snapshot_fetch"]=True;json.dump(d,open(p,"w"),indent=2)'
```

Keep the incremental. `follower-up` loads it and the store lands at its slot;
deleting it costs tens of thousands of slots of replay.

```bash
sudo rm -rf /data/solana/accounts/* /data/solana/snapshots/snapshots/*
```

```bash
sudo systemctl start solana
```

`follower-up` now finds the new archive, extracts it, loads it into a fresh
store, verifies the result against the checksum in the archive's filename, and
execs the validator in whatever state `state-store.env` asks for. Expect
roughly an hour and a half at mainnet size. What to see at the end:

```
follower-up [bootstrap] hash matches the archive filename
state-store source: opened ..., checkpoint Some(N), serving=true authoritative=true
```

**Do not re-enable the fastboot timer.** This instruction used to say to turn
it back on once the node was replaying, and that is now wrong twice over.
`0041` replaced the timer with a flush every 3,000 roots, so leaving both
enabled re-adds a 5-minute trigger that defeats the slot cadence -- and
`OnUnitActiveSec` is a systemd *list*, so the shortest interval wins and the
unit's own `5min` keeps firing whatever a drop-in says.

Worse, since `0043` the timer is not merely redundant but destructive. The
seam takes its cut at the boundary of the slot `0041` told it to expect, and
holds it. A timer-driven request names whatever slot ABS happens to be at, so
`settle_through` finds a cut tagged for a different slot, **hands it back**,
takes a fresh one, and has it refused by `flush_write` for reaching past the
label. The node would settle nothing and log a discard every five minutes.

Check it is off before the final start, and check with `systemctl show`
rather than by reading the drop-in:

```bash
systemctl is-enabled solana-fastboot.timer; systemctl show solana-fastboot.timer -p OnUnitActiveSec
```

### Pairing the incremental instead of deleting it

A `follower-up` built with incremental pairing does trap 5 for you: it finds
the newest incremental whose base slot equals the full archive's slot, extracts
both, loads them together, and verifies the result against the **incremental's**
checksum. The store then ends up at the incremental's slot. Check before you
decide to delete anything:

```bash
sudo /data/solana/bin/follower-up /data/solana/config.json --check
```

It says which pair it found and what the pairing is worth:

```
follower-up [check] archive: slot 475587729 checksum Dmnaozuk...
follower-up [check] incremental: slot 475630137 checksum 3FAWv2Fz... -- the store
                    would end up at 475630137, saving 42408 slots of replay
```

`incremental: none based on that archive` means there is nothing to pair and
the store ends up at the full archive's slot, which is the old behaviour.

Why this is safe rather than merely faster: both kinds of archive carry the
whole-state accounts lattice hash at their own slot, so the composed load is
checked against a hash covering the whole result -- not against the base. A
pair that composed wrongly fails the same hash check a corrupt full archive
would. The pairing rule is Agave's own: an incremental belongs to the full
snapshot whose slot equals its base slot, and one left over from an earlier
bootstrap is ignored rather than mistaken for this one's.

## The `src:` stamp goes stale, and it lies quietly

`cargo build --release --bin agave-validator` does **not** re-run
`solana-version`'s build script when the change is in another crate. The
binary is new, the code is in it, and `--version` reports the commit of
whenever that crate was last compiled.

Observed building `0036`: the code change was present (sha256 `19bb0ba4`
against `0035`'s `190c8e13`) while `--version` still said `src:66d444a3`,
the previous commit. The only reason earlier builds were stamped correctly is
that their changes happened to touch something the version crate depended on.

So a release build must force it:

```bash
cargo clean -p solana-version && cargo build --release --bin agave-validator
```

Then check, rather than assume:

```bash
./target/release/agave-validator --version   # src: must match git rev-parse --short HEAD
```

This matters more here than in upstream Agave. Every diagnosis in `docs/` is
tied to a binary by that stamp, and a stale one silently attributes a
measurement to the wrong patch.

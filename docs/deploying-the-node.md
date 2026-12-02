# Deploying the node

A verifying Solana follower whose accounts live in an MDBX store instead of
Agave's append-vecs and 25 GB in-memory index. It replays mainnet, verifies
bank hashes, and streams transfers over ZMQ. It does not vote.

Everything below is what a mainnet node actually did, with the numbers it
produced. Where something is reasoned rather than measured, it says so.

## What you get

| | measured |
|---|---|
| replay throughput | 12–14 slots/s (mainnet runs at 4.87) |
| catch-up from behind | 18.3 slots/s through repair |
| startup to live | ~280–400 s |
| `generate_index` | ~8 s (Agave's own scan: 2,095 s) |
| store size | 187 GB on disk for 1.24 billion accounts, 2.33x compressed |
| bootstrap | ~80 min at ~86 MB/s |
| resident memory | ~19–20 GB |

Bank hashes are bit-identical to a stock replay: 679 consecutive slots
compared, zero disagreements.

## Hardware

- **Disk**: NVMe. The store is 187 GB and grows; the ledger and snapshot
  archives need another ~400 GB. Budget 1 TB, more if you keep archives.
- **Memory**: ~20 GB resident in steady state, but **32 GB of anonymous
  memory at startup** when the blockstore holds a large backlog to replay.
  Measured: a 28,013-slot catch-up replay climbed to 32 GB and was OOM-killed
  nine times in a row on a 61 GB box shared with other services. The resident
  set in the seam's RAM tier has no bound until the first settle, and startup
  is the one phase with no snapshot requests — see
  `docs/the-ram-tier-lost-its-bound.md`. Until that is fixed, size for the
  startup peak and not the steady state: 48 GB to the validator alone, or 64 GB
  on a shared box, and check the backlog before starting (below).
- **Swap**: real swap, and keep it free. The same box ran with 44 of 46 GB of
  swap consumed by the neighbours, which cost days of chasing phantom
  performance problems; and when swap reached 350 MB free the OOM killer had
  nowhere to go.
- **Cores**: 8+. Replay uses `--replay-transactions-threads 8`.

## Filesystem

The store lives on its own ZFS dataset:

```bash
zfs create -o recordsize=32K -o compression=lz4 -o atime=off data/solana/state-store
```

`recordsize=32K` is measured, not guessed. 4K was tried first on the theory
that it would reduce read amplification for an 8 KB page store; it was 23%
slower on the bootstrap and cost 1.4x the space. See
`docs/zfs-for-the-state-store.md`.

Size `zfs_arc_max` for the store's working set, not modestly. **16 GiB is the
knee on a 190 GB store**; see `docs/the-settle-is-the-constraint.md`.

| `zfs_arc_max` | demand-data hit rate | result |
| --- | --- | --- |
| 8 GiB | 75% | node falls behind the cluster ~1.7 slots/s |
| 16 GiB | 99% | converges at +2.17 slots/s |
| 20 GiB | 97.6% | worse — evicts the validator's heap to swap |

An earlier version of this file said "8 GB was enough for a 96.9% ARC hit
rate". That number is *overall* ARC hits including metadata. The figure that
governs replay is `demand_data_hits` against `demand_data_misses`, and at 8 GiB
that is 75% — one read in four going to disk. A node sized by the 96.9% figure
runs below cluster pace with nothing visibly wrong.

Persist it in `/etc/modprobe.d/zfs.conf` (`dist/zfs.conf`), not just at
runtime: a runtime write reverts on reboot and the regression is silent.

ARC is also the emergency lever when startup is short of memory: it gives the
whole cap back within seconds and costs only cache.

```bash
# free 6 GB now; restore it once the node is past startup
echo $((2*1024*1024*1024)) | sudo tee /sys/module/zfs/parameters/zfs_arc_max
echo $((8*1024*1024*1024)) | sudo tee /sys/module/zfs/parameters/zfs_arc_max
```

Restoring it is not optional — the flush reads its pre-images from ARC, and the
difference between a warm and a cold cache there is 42.4 vs 723.7 µs per
record.

Raise the file-descriptor limit — Agave wants 1,000,000:

```bash
sysctl -w fs.nr_open=1000000
```

and `LimitNOFILE=1000000` in the unit.

## Layout

```
/data/solana/
  bin/            agave-validator, follower-up, follower-args, store-meta
  config.json     one file describing the validator, the plugin, the store
  state-store.env EnvironmentFile for the seam
  state-store/    the MDBX store (own ZFS dataset)
  ledger/         blockstore
  snapshots/
    remote/       snapshot archives, fetched from the cluster
    snapshots/    bank snapshots, written by the node
  log/validator.log
```

## Configuration

`state-store.env`, read by the validator through `EnvironmentFile`:

```
AGAVE_STATE_STORE_PATH=/data/solana/state-store
AGAVE_STATE_STORE_ACTIVE_ACCOUNTS=8388608
AGAVE_STATE_STORE_RECORD_CAPACITY=16777216
AGAVE_STATE_STORE_SERVE=1
AGAVE_STATE_STORE_AUTHORITATIVE=1
AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS=1
```

`AUTHORITATIVE=1` means the store *is* the durable tier: no append-vec is
written and no index entry is made. It is refused unless `SERVE=1` and the
capability loss is accepted, because without `serve` every read would go to
an empty index and answer "no such account" for everything — a node that has
lost its state while believing it is fine.

`config.json` needs, in the validator section:

```json
"no_snapshot_fetch": true,
"snapshots_on_request_only": true,
"accounts_index_limit": "25GB",
"replay_transactions_threads": 8,
"follower": true,
"follower_no_serve_repair": true,
"no_voting": true
```

`snapshots_on_request_only` is load-bearing. `no_snapshots` sets both archive
intervals to Disabled, which lands on `SnapshotUsage::LoadOnly`, which makes
`should_generate_snapshots()` false — and that gate stops *every* snapshot,
including one asked for over the admin socket. A node in that state is
unrestartable from its first flush onwards.

## Bootstrapping

Three steps, in order. `follower-up` does the second and third; it
deliberately does not download.

**1. Fetch a snapshot.** Agave does this well and `follower-up` does not
duplicate it. Run the validator once with snapshot fetching on and the seam
off, and kill it as soon as the archives land — before it starts building
its own 25 GB index, which is the thing this project exists to avoid:

```bash
/data/solana/bin/follower-args /data/solana/config.json | grep -v '^--no-snapshot-fetch$'
```

Run that argv with the `AGAVE_STATE_STORE_*` variables unset. Watch
`snapshots/remote/` and stop the process when `snapshot-<slot>-<hash>.tar.zst`
appears without a `tmp-` prefix.

**2. Bootstrap the store.**

```bash
/data/solana/bin/follower-up --no-exec /data/solana/config.json
```

~80 minutes for a 187 GB store. It extracts the archive, buckets the accounts
in key order so MDBX can append rather than split pages, loads them, and
verifies the composed lattice hash against the archive's checksum. The state
file reports progress:

```bash
/data/solana/bin/follower-up --status /data/solana/config.json
```

`phase=verified` means the store matches the archive. Check it:

```bash
/data/solana/bin/store-meta --store /data/solana/state-store
```

You want `fast path: SATISFIED`, `indexed_owners` listing Stake and Vote, and
`owner_index` with entries — around 1.37 million. If `owner_index` is 0 and
`indexed_owners` reads ABSENT, startup will rescan every account and take 40
minutes instead of 5. That was a real bug (`follower-up` passed
`StoreConfig::default()`); if you see it, the store was built by an old
binary.

**3. Snapshot the clean store**, so a mistake costs seconds instead of 80
minutes:

```bash
zfs snapshot data/solana/state-store@bootstrap-<slot>
```

Do this before anything opens the store. It costs nothing — it shares every
block with the live dataset — and it is the difference between a bad
experiment costing a rollback and costing a rebuild.

### The bootstrap has a usable window

The cluster moves 4.87 slots/s. Fetch plus bootstrap is ~2 hours, so the node
starts ~35,000 slots behind, and it closes that at `replay − cluster` ≈ 8
slots/s net, about 70–80 minutes. That works.

What does not work is letting hours pass between the snapshot and the start.
At ~111,000 slots behind, repair asked for shreds and got nothing for 15
minutes — peers appear not to retain them that far back. If you lose a day to
a problem, fetch a new snapshot rather than trying to catch up from the old
one.

### The blockstore must not overlap the checkpoint

If the ledger holds slots at or above the store's checkpoint, startup replays
them before `ReplayStage` comes up. That is usually good — local blocks replay
at 27.8 slots/s, far faster than repair — but it has two sharp edges, both of
which cost an hour:

- A **corrupt block** wedges it. One block failing entry-hash verification was
  retried 1,229 times over 21 minutes without being condemned, while the gap
  grew at the full cluster rate.
- A **partial copy of the root slot** makes Alpenglow try to complete it
  instead of advancing, and it never can.

If the node was crash-killed before, purge above the checkpoint first:

```bash
ulimit -n 1000000
agave-ledger-tool --ledger /data/solana/ledger purge <checkpoint> <ledger_max>
```

Purge the checkpoint slot itself too — a partial copy of it is worse than none.

## Starting

```bash
systemctl start solana.service
```

`ExecStart` is `follower-up`, which checks the store, prints the environment
it will use, and `exec`s the validator. Expect:

```
snapshot untar took ~240s
generate_index: supplied by the shadow source in ~8s
ReplayStage has started
```

If the untar dominates, that is Agave rebuilding its storages from the archive
on a cold start; a fastboot bank snapshot avoids it on later starts.

## The invariant that matters

**The store's checkpoint must equal the slot of a bank snapshot on disk.**

The store is a collapsed view keyed by pubkey. It cannot be rolled back. A
bank carries the capitalization, lattice hash and blockhash queue of one
moment; the store holds the accounts of one moment. A bank from any other slot
disagrees with it, in one direction or the other, and Agave refuses to start:

```
capitalization mismatch: expected 638407310879519670,
                        calculated 638407349506301848
```

Check it at any time:

```bash
/data/solana/bin/store-meta --store /data/solana/state-store | grep checkpoint_slot
ls /data/solana/snapshots/snapshots/
```

Those two numbers should be the same. Two things keep them that way.

**The fastboot timer must be enabled.** It is what makes a bank snapshot exist
at all:

```bash
systemctl enable --now solana-fastboot.timer
```

Every ~5 minutes it asks the validator for a fastboot snapshot. The seam
settles the store inside bank serialization — the one moment both halves can
be pinned to the same slot — and the bank is written there. Without the timer
nothing ever asks, the store advances on every flush, and the node is
unrestartable from its first flush onwards.

**`TimeoutStopSec` must cover a settle.** 300 s in the unit. A settle takes
140–170 s for a quarter-million records, and the exit path waits up to 240 s
for the snapshot it requests. Cut either and the stop kills the node
mid-settle, which is how the checkpoint ends up past every bank.

## Stopping

```bash
systemctl stop solana.service
```

This can take up to four minutes and that is correct: `ExecStop` asks the
validator to exit, which requests a final fastboot snapshot and waits for it,
so the checkpoint and the bank land on the same slot.

**Do not `kill -9` unless you have to.** It is survivable — the store is
transactional and the checkpoint simply stays at the last settle, which has a
bank — but it risks leaving a partially written block in the blockstore, and
`--wal-recovery-mode skip_any_corrupted_record` will happily keep the garbage.
That is what produced the wedge described above.

After a stop, before starting again:

```bash
/data/solana/bin/store-meta --store /data/solana/state-store | grep checkpoint_slot
ls /data/solana/snapshots/snapshots/ | sort -n | tail -1
```

Equal: start normally. Not equal: see recovery.

## Recovery

`follower-up` repairs both kinds of incoherence on its own, so in most cases
you just start the service and read the log.

**Store ahead of every bank.** It drops the store and re-execs into its own
bootstrap path, rebuilding from the archives on disk. ~80 minutes, unattended.
It only does this when a full archive is present; without one there is nothing
to rebuild from and it refuses, which is the honest answer.

**A bank ahead of the store.** It removes those bank snapshots. They cannot be
loaded with this store and the store cannot roll forward to meet them, so
nothing is lost. This is reachable by anything that moves the store backwards
while banks remain — a rebuild, a ZFS rollback, a store restored by hand.

**Rolling back to your own snapshot** is the fastest recovery when you have
one:

```bash
systemctl stop solana.service
zfs rollback -r data/solana/state-store@bootstrap-<slot>
rm -rf /data/solana/snapshots/snapshots/*
systemctl start solana.service
```

Remove the bank snapshots too, or the node fastboots from one that is ahead of
the rolled-back store. (It will now drop them itself, but do it anyway if your
binary predates that.)

## Monitoring

What is worth watching, and what each thing means when it moves:

**Count per run, not per file.** Every `grep -c` below is over a log that
Agave appends to across restarts, so the counts only ever rise and a restart
loop reads as one long run making steady progress. That cost three hours
once. Start from the last start marker:

```bash
L=/data/solana/log/validator.log
echo "starts: $(grep -c 'Starting validator with' $L)"      # rising = looping
sed -n "$(grep -n 'Starting validator with' $L | tail -1 | cut -d: -f1),\$p" $L > /tmp/run
dmesg -T | grep -i 'Killed process'                          # why it looped
```

and watch the *highest frozen slot*, not the count: a count that climbs while
the maximum stands still is restarts being counted again, not progress.

```bash
# correctness -- should always be zero
grep -ci "bank hash mismatch" /data/solana/log/validator.log
grep -c "marked.*dead" /data/solana/log/validator.log

# the invariant
store-meta --store /data/solana/state-store | grep checkpoint_slot
ls /data/solana/snapshots/snapshots/

# are settles producing banks? these two must stay equal
grep -c "settled through slot" /data/solana/log/validator.log
grep -c "wrote fastboot bank snapshot" /data/solana/log/validator.log

# progress against the cluster
grep -oE "bank frozen: [0-9]+" log | awk '{print $3}' | sort -n | tail -1
grep -oE "First shred [0-9]+" log | tail -200 | grep -oE "[0-9]+" | sort -n | tail -1

# flush cost
grep -oE "flushed [0-9]+ records .* \([0-9.]+ us/record" /data/solana/log/validator.log

# the seam's own report
grep -oE "state-store source: serving=.*" /data/solana/log/validator.log | tail -1
```

`settled through slot` without a matching `wrote fastboot bank snapshot` is
the warning sign: the next stop will leave the pair incoherent.

The seam refuses to serve stale state rather than guess. If it loses track it
says so and stops answering, which surfaces as a halted node rather than a
diverged one. That is deliberate.

## Known limits

- **Startup has no memory bound.** The seam's resident set is bounded only by
  the eviction pass inside the settle, and nothing requests a snapshot during
  startup ledger replay, so a long catch-up climbs without limit — 32 GB of
  anonymous memory over 28,013 slots, nine OOM kills in a row.
  `docs/the-ram-tier-lost-its-bound.md` has the mechanism and the fix. Until it
  is fixed: size for the startup peak, keep ARC small while starting, and do
  not let the blockstore backlog grow to tens of thousands of slots.
- **Settling stalls replay.** A flush holds the store's write lock, and while
  it runs replay stops. Measured at ~150 s per settle on a 5-minute timer —
  roughly 44% of wall time, taking sustained throughput from ~16 slots/s down
  to ~7. Still above the cluster's 4.87, so the node keeps up, but it lags in a
  sawtooth of up to ~500 slots. The cost is random reads of each dirty
  record's previous value, needed for the lattice-hash delta: 3.3 reads per
  record, issued serially at queue depth ~1, with the device only 35% busy. A
  parallel prefetch is in the tree; its effect is not yet measured.
- **The node does not vote**, so it cannot contribute to or wait on skip
  certificates. If it decides a slot should be skipped and the cluster
  finalized it, the node waits for a certificate that will not come.
- **Repair is single-threaded** and its per-iteration cost grows with the
  unrepaired span — `get-best-orphans-us` fell 601 ms → 85 ms as a gap closed.
  Arriving far behind is therefore worse than linearly bad.
- **A corrupt block is not condemned.** Agave retries it rather than marking it
  dead and repairing it, so a single bad block in the blockstore wedges the
  node until someone purges it.

## Not yet validated

Stated plainly so nobody relies on it:

- **No complete clean lifecycle has been observed end to end** — bootstrap,
  sync, settle, graceful stop, restart — in one unbroken run. The pieces have
  each been validated separately.
- **The graceful-stop fix** (240 s exit wait) is deployed and argued, not
  measured. The reasoning: the exit flag is set only after the wait returns,
  and the packager checks it at the top of its loop, so a bank write in flight
  finishes.
- **The flush prefetch** is deployed and unmeasured.
- **No soak.** The longest observed run is a few hours. Memory stability over
  days, epoch boundaries, and stake changes are untested.

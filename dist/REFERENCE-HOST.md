# The reference host, exactly

Everything needed to reproduce the configuration the measurements in `docs/`
were taken on. Two hosts, identical hardware, running as mainnet followers in
authoritative mode on 2026-12-05.

Addresses, hostnames and the validator identity are deliberately absent: this
repository is public. Everything here is shape, not access.

## Hardware

Both hosts are the same Hetzner model, and that matters for the measurements
more than anything else in this file, because the whole system is bounded by
cache size against working set.

```text
CPU     AMD Ryzen 7 PRO 8700GE (8 cores / 16 threads, 1 socket)
RAM     61 GiB usable
Disks   3 x NVMe:
          nvme0n1  477 GB   boot pair, RAID1 with nvme1n1
          nvme1n1  477 GB   boot pair
          nvme2n1  7.0 TB   the ZFS pool, single vdev
```

No rotational disks. `ROTA=0` on every device, which is worth stating because
the swap analysis below depends on it.

## Disk layout

The boot pair is partitioned identically and mirrored with `md`:

```text
nvme{0,1}n1p1   256 MB   /boot/efi (p1 of nvme0n1 only)
nvme{0,1}n1p2    31 GB   md0  -> swap partition
nvme{0,1}n1p3     1 GB   md1  -> /boot
nvme{0,1}n1p4   445 GB   md2  -> /  (ext4), and the 100 GB swap FILE
nvme2n1           7 TB   zpool "data", single vdev, ashift=12
```

So **the store and the swap are on different physical devices.** Swap I/O lands
on the boot pair; the store lives on `nvme2n1`. This is why heavy swapping does
not contend with MDBX for device bandwidth, and it is a property of the layout
rather than luck -- a single-disk host would behave very differently.

## ZFS

```text
zfs 2.2.2-0ubuntu9.1 on Ubuntu 24.04.1 LTS, kernel 6.8.0-51-generic
pool: data   6.98T   single vdev nvme2n1, ashift=12
```

`ashift` is **12** (4 KiB sectors), from `zdb -C data`. Do not read it from
`zpool get ashift`, which returns `0` on both hosts -- that reports whether the
property was set explicitly, not the vdev's actual value, and `0` there has
misled at least one reading of this pool. The 4 KiB sector size is why a
`recordsize=4K` store loses lz4 entirely: one record is one sector.

Datasets, with the properties that were measured rather than guessed:

| dataset | recordsize | compression | primarycache |
|---|---|---|---|
| `data/solana` | 32K | lz4 | all |
| `data/solana/state-store` | **32K** | lz4 | **all** |
| `data/solana/ledger` | 16K | lz4 | all |

Three of those are load-bearing and each has a measurement behind it:

- **`primarycache=all` on the store** is the single most important property.
  `metadata` forbids ARC from retaining a data page of an `mmap`-backed store
  and costs 26% of replay throughput. Do not set it on the parent dataset: the
  snapshot archives beside the store are read sequentially and the ledger is
  rocksdb.
- **`recordsize=32K` on the store** is the pool's inherited default, and
  `4K` -- which matches `StoreConfig::page_size` and looks obvious -- was
  measured and is worse: replay even to within 1%, bootstrap 13% slower, the
  first-start scan 2.82x slower, the store 2.06x larger, and lz4 falling from
  2.32x to 1.06x because a 4 KB record on `ashift=12` is a single sector. The
  8x read amplification is real; see the ARC note below for when it stops being
  absorbed. `docs/zfs-store-tuning.md` has the numbers.
- **`recordsize=16K` on the ledger** came from `dist/tools/node-diagnostics/rstest.sh`,
  which creates scratch datasets at 4K/8K/16K/32K to measure read amplification.

**The store must be its own dataset, created before the bootstrap**, because
`recordsize` applies only to newly written data. Getting it wrong costs a full
re-bootstrap, not a property change:

```bash
sudo zfs create -o recordsize=32K -o compression=lz4 -o primarycache=all -o atime=off data/solana/state-store
```

Verify it is a dataset and not a directory that silently inherited the parent:

```bash
zfs list -o name,recordsize,primarycache data/solana/state-store
```

### ARC

```text
/etc/modprobe.d/zfs.conf:  options zfs zfs_arc_max=10737418240   # 10 GiB
```

**This number is not a constant and must not be copied blindly.** It is what is
genuinely spare on the host, and it has been wrong in both directions: 8 GiB
left 12+ GB of the box idle with the store missing cache a quarter of the time;
20 GiB was measurably worse than 16 because ARC grew by pushing the validator's
own anonymous pages into swap; 24 GiB became right only once an ~18 GB JVM was
stopped. Both reference hosts run at **10 GiB** because they also run an Erigon
node and a JVM.

Watch for the recorded failure mode: if the validator's `VmSwap` climbs, or
swap-in returns to megabytes per second, or the demand-data hit rate falls
below ~99%, ARC is being fed from the validator's pages and this must come
down. `dist/tools/node-diagnostics/arc.sh` samples all three.

ARC size is also what sets the settle's cost, which is the single most
surprising measured result in this repository -- see "What the configuration
implies" below.

## Swap

54 GiB was not enough; 130 GiB is the reference. Two areas, deliberately:

```text
/dev/md0   31 GiB  partition, RAID1 across the boot pair   priority -2
/swap     100 GiB  file on the ext4 root (md2)             priority -3
```

`/etc/fstab`:

```text
UUID=<boot-pair-swap-uuid>  none  swap  sw            0 0
/swap                       none  swap  sw,pri=-3     0 0
```

The partition takes priority (`-2` beats `-3`) so the file is only used once it
is full. Both areas sit on the boot pair, not on the store's device.

Growing the file on a live host has two traps, both hit in practice, and
`prod-install/README.md` has the two orderings that work. In short: you cannot
`swapoff` a file whose pages do not fit elsewhere, and **you cannot rename or
unlink an active swap file** -- the kernel returns `EPERM`, which will stop a
`mv` halfway through and leave `fstab` naming a path that no longer exists.

Note on wear: swap is RAID1, so every swapped page is written to both boot
NVMes. The reference hosts have moved ~99 TiB and ~1.5 TiB of swap-in
respectively; that asymmetry is a load difference, not a configuration one.

## Validator configuration

From `/data/solana/config.json`. The authoritative-mode settings are the first
three and none of them is optional:

```text
[shadow]
  store_path                      /data/solana/state-store
  snapshot_archives_dir           /data/solana/snapshots/remote
  active_accounts                 8388608        (16777216 on the other host)
  record_capacity                 16777216       (33554432 on the other host)

[validator]
  snapshots_on_request_only       true     <- no snapshot on an interval
  no_incremental_snapshots        true
  no_snapshot_fetch               true     <- flipped to false only to fetch
  accounts_db_write_cache_limit   2GB
  accounts_index_limit            25GB
  replay_transactions_threads     8
  tpu_sigverify_threads           1
  limit_blockstore_size           100000000
  log_messages_bytes_limit        1024
  wal_recovery_mode               skip_any_corrupted_record
  follower                        true
  follower_no_serve_repair        true
  no_voting                       true
  private_rpc                     true
  rpc_bind_address                127.0.0.1
  no_xdp                          true
  dynamic_port_range              8000-8030
```

Environment, set by the unit and reported by `follower-up` on every start:

```text
AGAVE_STATE_STORE_PATH
AGAVE_STATE_STORE_ACTIVE_ACCOUNTS
AGAVE_STATE_STORE_RECORD_CAPACITY
AGAVE_STATE_STORE_SERVE=1
AGAVE_STATE_STORE_AUTHORITATIVE=1
AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS=1
```

`SERVE` and `AUTHORITATIVE` are refused together unless
`ACCEPT_NO_PROGRAM_SCANS` is also set, on purpose: a collapsed view keyed by
pubkey cannot answer an owner-keyed scan through a secondary owner map, and the
acknowledgement stops that capability disappearing silently. The variable keeps
its name, but at the pinned Agave `getProgramAccounts` and the other
scan-shaped methods no longer exist in the validator's RPC, so no RPC call
exercises the missing capability — see `docs/token-account-balance-rpc.md`.

### Two settings that look like tuning and are not

- `snapshots_on_request_only` makes both periodic snapshot intervals
  **Disabled**, which the startup line confirms. Snapshot requests then come
  only from our own fastboot requesters: `FLUSH_EVERY_ROOTS = 3_000` in
  `core/src/replay_stage.rs` during live replay, and
  `FASTBOOT_REQUEST_EVERY_ROOTS = 5_000` in `ledger/src/blockstore_processor.rs`
  during startup replay. Those two constants set the snapshot interval, and
  since `0050` they also set the accounts-cache ceiling.
- `accounts_db_write_cache_limit = 2GB` gates nothing except Agave's unbounded
  excess flush, because every production caller is `force_flush_accounts_cache`
  and so always forced. `0050` makes it inert for a node with an alternative
  store. It was briefly raised to 48GB and put back; raising it is not a lever.

## Restart policy

`Restart=on-failure`, `RestartSec=30s`, `StartLimitBurst=5`,
`StartLimitIntervalUSec=1h`. `0048` is worthless without `Restart=on-failure`
in effect -- check `systemctl show solana -p Restart`, not the unit file,
because a leftover `99-no-restart.conf` drop-in from a supervised debugging run
defeats it and that has happened.

## What the configuration implies, measured

The reason this file leads with hardware: on this host the settle's cost is set
by ARC size against the prefetch's working set, and nothing else comes close.

A settle prefetches one MDBX key per record. At `recordsize=32K` each random
4 KB page read pulls a 32 KB record, so a prefetch of N keys moves `N x 32 KB`
through ARC. With `zfs_arc_max=10 GiB` the knee is at about **330,000 keys**,
and the per-key cost steps by 4-7x when a prefetch crosses it. Measured, from
the per-decile timings the settle logs itself:

| prefetch keys | prefetch time | us/key | deciles |
|---|---|---|---|
| 232,740 | 53.8 s | 231 | flat ~185, last two 769/756 |
| 266,765 | 60.3 s | 226 | flat ~130, last three ~640 |
| 554,085 | 396.0 s | 715 | climbs from decile 4 |
| 955,392 | 560.3 s | 586 | climbs from decile 3 |

In every case the climb begins at roughly **200,000-290,000 cumulative keys**,
which is `10 GiB / 32 KB` -- the prefetch evicting its own earlier pages. Below
the knee, ~90-230 us/key; above it, ~620-880. Two settles of nearly equal size
measured 52.5 s and 281.5 s depending on which side of it they fell.

So reproducing the *performance* needs the RAM and the ARC budget, not just the
software. A host with the same disks and half the spare memory will show
settles several times slower, and the failure modes in
`docs/a-slow-settle-kills-the-node.md` follow from slow settles.

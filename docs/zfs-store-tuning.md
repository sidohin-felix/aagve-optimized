# Configuring the ZFS dataset the store lives on

The store is a ~190 GB MDBX file read by `mmap` with 4 KB pages, in a random
access pattern, on a box shared with two other chains. Three ZFS properties
decide most of its read cost, and the defaults inherited from a general-purpose
dataset are wrong for all three. One of them cost a measured 26% of replay
throughput for months.

All numbers below were measured on mainnet on 2026-11-30, on a single 7 TB
Samsung PM9A3 (`ashift=12`) with 61 GB of RAM and `zfs_arc_max=8G`.

## The short version

Give the store **its own dataset**, created before the bootstrap:

```bash
zfs create -o recordsize=32K \
           -o compression=lz4 \
           -o primarycache=all \
           -o atime=off \
           data/solana/state-store
```

Then bootstrap into it. Do not set these on the parent dataset.

## Why each one

### `primarycache=all`, not `metadata`

This was set to `metadata` -- **locally, on the Solana dataset only**, while
`data/eth` and `data/tron` both inherited the `all` default. The effect is that
ARC may cache metadata for `mdbx.dat` and **must not retain a single data
page**, so every page fault re-reads from disk no matter how hot the page is.

`primarycache=metadata` is correct tuning for a database with its own buffer
pool, which is presumably why it was set. It is close to worst-case for an
`mmap`-backed store, because `mmap` *has* no buffer pool -- it relies entirely
on the OS keeping pages resident. The store's RAM tier caches **decoded
records**, not pages, so it is a complementary layer rather than a duplicate of
ARC; there is no double-caching to avoid.

Measured, changing nothing else:

| configuration | replay |
| --- | --- |
| no read cache (patch `0017` absent) | 0.248 slots/s |
| `0017` read cache | 1.164 slots/s |
| `0017` + `primarycache=all` | **1.465 slots/s** |

Mainnet runs at 4.87 slots/s, so this is a necessary condition and not a
sufficient one. It is also instant and reversible, which makes it the first
thing to check on a new box.

### `recordsize=4K`, matching the MDBX page size

`StoreConfig::page_size` is **4096** (`crates/state-store/src/lib.rs`), and the
pool's `ashift` is **12**, so a 4 KB record is exactly one MDBX page and
exactly one device sector.

At the inherited `recordsize=32K`, a 4 KB random read fetches and decompresses a
32 KB record: **8x read amplification**, confirmed directly -- `iostat` reported
`rareq-sz 21.61 KB` while serving 4 KB pages. It also costs on the write path,
where a 4 KB page write forces a 32 KB read-modify-write.

**Set this before bootstrapping.** `recordsize` applies only to newly written
data, so changing it on a populated store does nothing until the store is
rewritten -- which for this store means a full re-bootstrap, roughly 70 minutes
for 1.25 billion records.

Honest caveat on how much it buys. After `primarycache=all`, the device is
nearly idle during replay:

```
Device      r/s    rkB/s   r_await  rareq-sz  aqu-sz  %util
nvme2n1   354.60  7661.60     0.12     21.61    0.04    3.50
```

At 1.465 slots/s and ~7,100 account lookups per slot we issue ~10,400 lookups/s
against **354 disk reads/s** -- about 97% never reach the disk.

So the amplification is real and almost entirely absorbed by ARC, which is why
**`recordsize` is not worth changing.** This section originally predicted that
`4K` would help the bootstrap scan and the write path more than steady-state
replay. That prediction was tested and was wrong in both directions it claimed:

| | `recordsize=32K` | `recordsize=4K` |
|---|---|---|
| replay, matched warm-up depth | 1.465 slots/s | 1.48 slots/s |
| bootstrap | baseline | **+13% slower** |
| first-start scan | baseline | **2.82x slower** |
| store size on disk | 187 GB | **2.06x larger** |
| `compressratio` | **2.32x** | 1.06x |

Replay came out even -- within 1% of the 32K figure, which is noise at this
sample size. An earlier reading that showed 4K losing 27% was an artefact of
comparing a store at ~4,100 banks of warm-up against one at ~2,700; at matched
depth the difference disappears.

Everything else got worse, and the compression column explains why. At `4K`
with `ashift=12` a record is one sector, so lz4 has nothing to work with and
returns 1.06x; at `32K` it returns 2.32x. Smaller records do not just compress
less, they make every sequential read -- the bootstrap's and the scan's --
physically larger. **Use `32K`.** It is also what a general-purpose parent
dataset already hands you, so the correct action here is to leave it alone.

### `compression=lz4` and `atime=off`

Keep both. At the recommended `recordsize=32K`, `lz4` returns a measured
**2.32x** on this store -- 435 GB of logical account data in 187 GB on disk --
which cuts physical bytes read and more than doubles what the 8 GB ARC
effectively holds. `atime=off` avoids a metadata write per read.

The ratio is a property of the record size, not of the data: the same accounts
at `recordsize=4K` compress to 1.06x, because a 4 KB record on an `ashift=12`
pool is a single sector and there is nothing to squeeze.

## Traps

* **`primarycache` must be set on the store's own dataset.** The same tree
  holds ~128 GB of snapshot archives, read sequentially, and a rocksdb ledger.
  The property that mattered was set *locally* on the Solana dataset, which is
  why a separate dataset for the store is what makes it fixable without
  arguing about the neighbours.

  Note that with `recordsize` settled at `32K` -- the inherited default -- the
  dataset earns its keep for the other three reasons, not that one: it isolates
  `primarycache`, it makes `logicalused` and `compressratio` readable for the
  store alone (which is how every number in this document was measured), and it
  lets the store be snapshotted or cloned without the 128 GB of archives.

* **A wiped store takes its dataset with it, and a directory silently inherits
  the parent.** If the dataset is destroyed, or the store is recreated as a
  plain directory, it picks up the parent's `recordsize` with no error and no
  log line. Verify rather than assume:

  ```bash
  zfs list -o name,recordsize,primarycache data/solana/state-store
  ```

  If that errors, the store is a directory, not a dataset, and is misconfigured.

* **Snapshots no longer include the store.** `zfs snapshot data/solana@x` does
  not cover a child dataset. The diagnostic workflow depends on cloning the
  store -- an instant copy-on-write copy of a 190 GB store is how a slot's
  lattice hash gets checked against the store's own records -- so use `-r`, or
  snapshot the child explicitly:

  ```bash
  zfs snapshot data/solana/state-store@probe
  zfs clone data/solana/state-store@probe data/solana-probe
  ```

  Destroy the clone before the snapshot; the snapshot cannot go while a clone
  references it.

* **ARC is capped well below what the store would use.** `zfs_arc_max=8G`
  against a ~190 GB store on a 61 GB box, with ~27 GB held by the two
  neighbouring chains. `primarycache=all` is capacity-bound until that cap
  rises, and raising it is the obvious companion change.

* **`recordsize=4K` multiplies ZFS metadata** -- roughly 50M records instead of
  ~6M for the same store -- which competes for the same ARC. If 4K disappoints,
  `redundant_metadata=most` and `recordsize=8K` are the next two knobs, in that
  order.

# `IndexFull` is not a memory problem

The RAM index refused an insert three times, and each refusal ended
authoritative mode for the life of the process. The first two looked like
memory pressure and were treated as such. They were not.

```
run 1   8,388,608 entries   failed after ~17 min of catch-up
run 2  16,777,216 entries   failed after ~100 min
run 3  16,777,216 entries   failed after ~2.5 h, with 0031's retry in place
```

Run 3 is the informative one, because the back-pressure path fired and still
lost the write:

```
put failed at slot 476626496 after evicting 0 entries:
  the index is full: TableFull. Grow or compact at a quiesce point.
```

## Why eviction cannot help

`colored-index::evict` skips dirty and pinned entries by design, and says so:
"everything left is dirty or pinned and no amount of sweeping will help." So
when the tier is dirty, eviction frees nothing, and `0031`'s retry had nothing
to retry into. `0031` also compacted only when eviction freed something, so
with `freed == 0` it did nothing at all.

The arithmetic says eviction was never the answer:

| | |
| --- | --- |
| `ACTIVE_ACCOUNTS` | 16,777,216 |
| index slots (`active × 100/TARGET_LOAD`, rounded up) | 33,554,432 |
| residency ceiling (`bound_residency`, 75% of active) | ~12,582,912 |
| **load at the moment of failure** | **~37%** |
| `needs_growth` threshold | 55% — **false** |
| `needs_compaction` threshold | tombstones > slots/4 — **false** |

At 37% occupancy with both maintenance thresholds unmet, the settle's
`maintain()` had nothing to do either. The refusal is **probe-length
exhaustion from clustering**, not occupancy. An open-addressed table refuses an
insert when every slot in the probe window is taken, and `colored-index`
records the same pathology from the other side: "inserts failed with the table
72% empty".

## The remedy already existed, in the other consumer

`StateStore::grow_index` is documented as being "for a caller that has hit
`StoreError::IndexFull` and wants to carry on rather than fail", and states
that rebuilding "is the one response that always helps". The store's own error
message says "Grow or compact at a quiesce point."

And `crates/shadow-store` — the Geyser-plugin consumer of the same store — has
handled it that way all along: on `IndexFull`, grow, log the new slot count,
retry, count it. Two consumers of one store, and only the seam treated the
error as fatal. The correct handling was sitting in the less-exercised path.

`0032` mirrors it and keeps apart the two failures `0031` conflated:

- **`IndexFull`** → `grow_index()` and retry. Eviction bounds *memory*; it is
  not a remedy for a refused insert.
- **`RamFull`** → the slab is genuinely exhausted and the arena is sized on
  purpose, so evict and retry, which is what `serve` already does.

`shrink` now compacts unconditionally, since tombstones affect probe length
whether or not a pass freed anything, and `report()` carries `index_grown`
beside `ram_full_fallbacks`.

## What the run achieved before it failed

Worth recording, because the failure was the last event rather than the whole
story:

```
banks frozen      38,067      (476588493 -> 476626575)
roots advanced    33,976      from Alpenglow certificates
settles           27, each with a bank snapshot at its slot
bank hash mismatches   0
```

So authoritative mode served 38,000 slots of mainnet replay with no accounts
index and no append-vec fallback, and `checkpoint == newest bank` held 27 times.
The store was coherent after the failure — checkpoint 476625391 equal to the
newest bank — and needed no rebuild.

It also never closed the gap: ~92,000 slots at the start, ~97,000 at the end.
That is the settle cost, not the index, and it is
`docs/the-settle-is-the-constraint.md`'s subject.

## The lesson worth keeping

Three fixes were written for this failure before one was right, and the first
two were wrong in the same way: they reasoned about *what the failure looked
like* rather than reading what the component said about itself. `grow_index`'s
doc comment, the error message's own wording, and a working call site in a
sibling crate all pointed at growth. Eviction was an inference from the word
"full".


## Postscript: the bank snapshots were never bootable

Stopping the node to deploy `0032` turned up something larger. The graceful exit
worked — `0027` completed the fastboot snapshot at 476625391 and the node
restarted from it, the first restart today that cost nothing. But comparing that
snapshot with the 26 written by settles and the five-minute timer:

```
476624088 (settle)   476624088, status_cache, version
476625391 (exit)     + fastboot_version, storages_list,
                       obsolete_accounts, startup_hints
```

Only the exit-completed one is loadable. `0026` passes `should_finalize: false`,
and finalizing is what writes those files and pins the storages; without the
version file `is_bank_snapshot_loadable` returns false and startup skips the
snapshot entirely.

So `checkpoint == newest bank` has been holding by slot number while every bank
but the last was unusable — which is exactly why the SIGKILL earlier today left
the store ahead of every *bootable* bank and cost a re-bootstrap. And it means
`solana-fastboot.timer`, whose unit file exists because an OOM-killed node
"never wrote one, and came back replaying everything since its last archive",
has been producing unbootable snapshots for its whole life.

`0033` passes `true`. In authoritative mode that is nearly free, for the same
reason `0026` gives for serializing at settle: the storages the bank references
are the ones the snapshot was loaded from, because the write path creates none.

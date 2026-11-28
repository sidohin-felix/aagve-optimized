# Bootstrapping from an Agave snapshot

This is what the store had been missing. Without real state in it, the lattice
hash has nothing true to hash, the SVM has nothing true to execute, and every
size figure in this repo is an extrapolation from a churn script rather than a
measurement of the thing itself.

`crates/snapshot-reader` reads the account state out of an Agave snapshot and
loads it into [`StateStore`](../crates/state-store).

## What a snapshot holds

```text
version                     the snapshot format version
snapshots/<slot>/<slot>      the serialised bank, including the storage manifest
accounts/<slot>.<id>         the account storage files -- the actual state
```

The account files are what this reads. Their names carry the slot, which is
what makes latest-slot-wins possible without parsing the bank.

## The record layout

An account storage file in AppendVec format is a flat run of 8-byte-aligned
records:

```text
offset  size  field
     0     8  write_version_obsolete   (ignored; Agave is removing it)
     8     8  data_len
    16    32  pubkey
    48     8  lamports
    56     8  rent_epoch
    64    32  owner
    96     1  executable, then 7 bytes of padding
   104    32  an obsolete account hash (ignored)
   136        data, data_len bytes, then padding to a multiple of 8
```

`AccountMeta` is 56 bytes rather than 49 because it is `#[repr(C)]` with 8-byte
alignment, so the `executable` bool carries seven bytes of padding. Getting that
wrong shifts every field after it — which is why the layout is checked against a
file Agave wrote, not against this table.

## The two things that decide whether a reader is correct

**How much of each file is real.** This was an open question, and the answer
turns out to be the simple one: **the file's size on disk is the written
length.** Agave 5.0's `AppendVec::new_for_startup` sets
`current_len = file_info.size`, and the snapshot manifest's `StorageListItem`
carries only `{ id, slot }` — no length — because none is needed. (Older
snapshots carried a populated storage-entry map with an `accounts_current_len`
per file; 5.0 reads that field with `DiscardSeq`, throwing it away.)

So reading an account storage file to EOF is exactly correct. The reader's
guard — stopping at the first all-zero record header — is a safety net for a
file that was *not* truncated, such as one copied out of a live validator's
directory rather than out of an archive. No real account can produce an
all-zero header: it would need a zero pubkey, a zero owner, no data and no
lamports, which is Agave's own definition of an absent account.

**Which copy of a pubkey wins.** A pubkey can appear in several storage files,
one per slot it was written in, and the highest slot is the live one. Both load
paths resolve this, and `the_sorted_load_agrees_with_the_streaming_load` checks
they agree.

## Verified against Agave, not against this document

`crates/snapshot-reader/tests/fixtures/accounts/777.1` was written by
`AppendVec::append_accounts` in Agave 5.0.0-alpha.1, and `manifest.txt` beside
it was printed by Agave from the same accounts. The fixture is deliberately
adversarial: data lengths of 0, 1, 7, 8, 9, 36, 128, 165 and 10,240 bytes to
exercise the alignment arithmetic, `executable` set, both extremes of
`rent_epoch`, and a closed account.

Each manifest line carries that account's own accounts-lattice-hash checksum,
which covers lamports, data, executable, owner and pubkey *together*. So one
comparison per account validates every hashed field at once, and is sensitive to
field order: a reader that swapped `owner` and `pubkey` would decode
plausible-looking accounts and still fail.

Regenerate with `accounts-db/examples/gen_appendvec.rs` in an Agave checkout:

```bash
cargo run --release -p solana-accounts-db --example gen_appendvec \
    --features dev-context-only-utils,agave-unstable-api -- /tmp/av-fixture 777
```

That generator is in this repo's history only as the snippet above plus the
fixture it produced; it lives in the Agave tree because it uses Agave's writer.

## Three things the fixture taught us

**A closed account is not stored as it was handed over.** Agave's
`account_default_if_zero_lamport` substitutes a *default* account, keeping only
the pubkey — so a zero-lamport record's owner, data and `rent_epoch` are gone
from the file. The fixture's written length gave this away before any test did:
11,976 bytes where the ten accounts as specified would have needed 12,040. The
64 bytes of data on the closed account were never written. A loader that
expected the original owner back would be wrong about what a closed account
looks like on disk.

**`AppendVec` deletes its own file when dropped.** The first fixture run
reported success and left an empty directory. Agave's storages are transient and
`Drop` removes the file unless it was reopened read-only, so a generator has to
copy the bytes out while the `AppendVec` is still alive.

**A real defect in the store, found by loading real bytes.**
`StateStore::get` returned a zero-lamport record as if the account existed, and
only stopped once the record happened to be evicted from RAM — so whether an
account existed depended on cache state. The existing closed-account test passed
only because it evicted first. A replayer whose view of an account's existence
depends on eviction timing is not deterministic, and nothing else would have
caught it. Fixed in both `get` and `get_uncached`, and `flush` now actually
creates the negative-cache entry its comment had been claiming, so a closed
account is answered without a disk read. Two regression tests pin it.

## Measured cost of a load

`cargo run --release --example load_cost -p snapshot-reader`, two million
accounts with a mean data length of 165 bytes:

| | on disk | MDBX overhead | rate (EPYC-Genoa) | rate (M1) |
| --- | --- | --- | --- | --- |
| `load_sorted_in_memory`, key order | **319 B/account** | 104 B/account | 550,000/s | 258,000/s |
| `load`, slot order (streaming) | 671 B/account | 456 B/account | 82,000/s | 71,000/s |

**A key-sorted bootstrap is 2.1x smaller on disk and up to 6.7x faster.** The
streaming path hands MDBX random key insertions, so it splits leaf pages it
could have filled and leaves the tree half empty. The bytes-per-account figures
are identical on both machines, as they should be — that is page structure, not
hardware — and both machines produce the same lattice hash, which is a useful
determinism check.

The size mix is **assumed, not measured**: nothing here has yet read a real
mainnet snapshot. `examples/scan.rs` measures a real one's size histogram
without needing room to store it, and the 319 B/account figure should be
recomputed from that before anyone extrapolates it.

## What is not done

1. **It has not been run against a *mainnet* snapshot.** It has now been run
   against a real one: a `solana-test-validator 5.0.0-alpha.1` single-node
   cluster's snapshot, whose recorded accounts lattice hash this repo
   reproduces exactly (see `tests/real_snapshot.rs` and
   [accounts-lattice-hash.md](accounts-lattice-hash.md)). What is still
   untested is scale — 349 accounts rather than hundreds of millions, and
   storage files of 1.5 MB rather than hundreds of megabytes.
2. ~~**Only AppendVec is read.**~~ **No Split reader is needed for bootstrap.**
   Agave 5.0 defaults to `Split` for its *live* storage, but snapshot archives
   are always AppendVec: `snapshots/src/archive.rs` builds each entry through
   `AccountStorageReader`, which writes its output with
   `AppendVecAccountWriter` and sizes it with `AppendVec::calculate_stored_size`
   — it converts on the way into the archive. Confirmed empirically too: the
   fixture cluster ran with the default Split live format and its archive
   contains AppendVec records. A Split reader would only be needed to read a
   running validator's storage directory directly, which a bootstrap does not
   do.
3. **The bank is not parsed**, so nothing reads its fields — slot, blockhash,
   epoch, fee rate, or the recorded accounts lattice hash. That last one is
   what would let this repo finally *compare* its hash against a real validator's
   instead of only checking it against itself.

   Worth recording what that would take, since it is not what it looks like.
   Agave 5.0 serialises the bank with **`wincode`** (published as `wincode`
   0.6.3, with a `derive` feature), not plain bincode, and the layout has
   custom adapters — `DiscardSeq`, `DefaultOnEmptyRead`, `BincodeLen`.
   Reproducing it means faithfully redeclaring `SerializableVersionedBank`'s 34
   fields and their nested types, in order, because the stream is sequential and
   the hash sits after all of them in an extra-fields section
   (`accounts_lt_hash: Option<SerdeAccountsLtHash>`, which a 5.0 snapshot always
   populates — the loader does `.expect("snapshot must have accounts_lt_hash")`).

   Under [route 2](storage-integration-route.md) that work is unnecessary: the
   follower *is* a forked Agave, so Agave parses its own snapshots. The
   comparison only needs the recorded hash printed out, and `Bank` keeps
   `accounts_lt_hash` private with no public accessor — a one-line read-only
   accessor in the fork, which is what the fork is for.
4. **No archive reading.** The snapshot must already be extracted;
   `.tar.zst` is not streamed.
5. **No incremental snapshots.** A full snapshot only.
6. **No external sort**, so the cheap load path is bounded by RAM. At mainnet
   scale the right shape is: one pass writing `(key, slot, file, offset)`
   tuples, an external sort, then a second pass appending in key order.

//! The two-tier store: RAM over MDBX.

use accounts_lt_hash::LtHash;
use colored_index::{AccountRecord, Pubkey};
use state_store::{StateStore, StoreConfig, StoreError, SCHEMA_VERSION};

fn key(n: u64) -> Pubkey {
    let mut k = [0u8; 32];
    let mut h = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 29;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 32;
    k[0..8].copy_from_slice(&h.to_le_bytes());
    k[8..16].copy_from_slice(&h.rotate_left(17).to_le_bytes());
    k[16..24].copy_from_slice(&n.to_le_bytes());
    k
}

fn record(n: u64, lamports: u64) -> AccountRecord {
    let mut r = AccountRecord::empty(key(n), lamports);
    r.data = std::sync::Arc::new(vec![(n & 0xff) as u8; 64]);
    r
}

struct TempStore(std::path::PathBuf);

impl TempStore {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "state-store-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn small() -> StoreConfig {
    StoreConfig {
        active_accounts: 4096,
        record_capacity: 8192,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Persistence: the point of having a store at all
// ---------------------------------------------------------------------------

#[test]
fn a_negative_cache_entry_does_not_leak_its_slot() {
    // A read for an account that does not exist yet is negative-cached, and
    // that entry owns an arena slot because it has to carry the key for the
    // match to be exact. Creating the account afterwards replaces the index
    // entry -- and that replacement is the last thing that references the
    // placeholder, so whoever does it has to retire the slot.
    //
    // Nothing else can: `reclaim` only returns slots that were retired, and
    // eviction only retires what the index still points at. So a slot missed
    // here is missed forever, once per account that was read before it
    // existed. That is most new accounts on a replaying node -- every new
    // token account is looked up before it is created -- and the arena fills
    // monotonically until `put` fails with `RamFull`, which the seam reports
    // as a lost write and stops serving over.
    //
    // This matters only because serving reads go through `get`. While `serve`
    // used `get_uncached`, nothing on the read path ever made one of these.
    let dir = TempStore::new("negative-cache-slot");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    let k = key(7);
    assert!(
        store.get(&k).expect("get").is_none(),
        "the account does not exist yet"
    );
    assert_eq!(
        store.record_slots_live(),
        1,
        "the negative-cache entry costs one slot, which is the price of an \
         exact key match"
    );
    assert_eq!(
        store.resident(),
        1,
        "`resident` counts index entries, and an absent entry is one of them -- \
         which is why the arena count, not this one, is what shows the leak"
    );

    // Now it exists.
    store.put(record(7, 500)).expect("put");
    assert_eq!(store.resident(), 1, "and the read sees it");
    assert_eq!(
        store.get(&k).expect("get").expect("exists").lamports,
        500,
        "the negative entry must not outlive the account's creation"
    );

    // The placeholder was retired by the replacement, so the next quiesce
    // point gives the slot back.
    store.maintain();
    assert_eq!(
        store.record_slots_live(),
        1,
        "one account, one slot: the placeholder's slot came back"
    );

    // The same key, many times over, must not drift upwards.
    for n in 0..200u64 {
        let fresh = key(1_000 + n);
        assert!(store.get(&fresh).expect("get").is_none());
        store.put(record(1_000 + n, n + 1)).expect("put");
    }
    store.maintain();
    assert_eq!(
        store.record_slots_live(),
        201,
        "201 accounts, 201 slots -- not 402, which is what leaking every \
         placeholder would cost"
    );
}

#[test]
fn a_flushed_account_survives_reopening() {
    let dir = TempStore::new("reopen");
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        assert_eq!(store.checkpoint().unwrap(), None, "a fresh store has none");
        for n in 0..200u64 {
            store.put(record(n, n + 1)).expect("put");
        }
        assert_eq!(store.dirty_len(), 200);
        let report = store.flush(1_234).expect("flush");
        assert_eq!(report.written, 200);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.checkpoint_slot, 1_234);
        assert_eq!(store.dirty_len(), 0, "flushing clears the dirty set");
    }

    // A new process, a new RAM tier, the same files.
    let store = StateStore::open(dir.path(), small()).expect("reopens");
    assert_eq!(
        store.checkpoint().unwrap().map(|c| c.slot),
        Some(1_234),
        "replay has to know where to resume"
    );
    assert_eq!(store.resident(), 0, "the RAM tier starts empty");
    for n in 0..200u64 {
        let got = store.get(&key(n)).expect("get").expect("account exists");
        assert_eq!(got.lamports, n + 1);
        assert_eq!(got.key, key(n));
        assert_eq!(got.data.len(), 64, "the data came back too");
    }
    assert_eq!(store.resident(), 200, "reads made them resident");
    let s = store.stats();
    assert_eq!(s.store_reads, 200, "each was a cold read");
    assert_eq!(s.ram_hits, 0);
}

#[test]
fn an_unflushed_change_does_not_survive() {
    // Not a bug, the design: durability comes from the checkpoint plus
    // replaying blocks after it, not from every put reaching disk.
    let dir = TempStore::new("unflushed");
    {
        let store = StateStore::open(dir.path(), small()).expect("opens");
        store.put(record(1, 42)).expect("put");
        assert_eq!(store.dirty_len(), 1);
        // No flush.
    }
    let store = StateStore::open(dir.path(), small()).expect("reopens");
    assert!(
        store.get(&key(1)).unwrap().is_none(),
        "an unflushed change is expected to be lost and replayed"
    );
    assert_eq!(store.checkpoint().unwrap(), None);
}

// ---------------------------------------------------------------------------
// The two tiers
// ---------------------------------------------------------------------------

#[test]
fn ram_serves_the_second_read_and_the_store_serves_the_first() {
    let dir = TempStore::new("tiers");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    for n in 0..50u64 {
        store.put(record(n, 100 + n)).unwrap();
    }
    store.flush(1).unwrap();
    store.evict(usize::MAX);
    store.age();
    store.evict(usize::MAX);
    assert_eq!(store.resident(), 0, "nothing left in RAM");

    let before = store.stats();
    let _ = store.get(&key(7)).unwrap().unwrap();
    let after_first = store.stats();
    assert_eq!(after_first.store_reads, before.store_reads + 1, "cold read");

    let _ = store.get(&key(7)).unwrap().unwrap();
    let after_second = store.stats();
    assert_eq!(
        after_second.store_reads, after_first.store_reads,
        "the second read must not touch MDBX"
    );
    assert_eq!(after_second.ram_hits, after_first.ram_hits + 1);
}

#[test]
fn eviction_does_not_lose_data_because_the_store_still_has_it() {
    // The RAM tier is a cache over the store, so dropping a clean account from
    // RAM must be invisible apart from the cost of the next read.
    let dir = TempStore::new("evict");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    for n in 0..300u64 {
        store.put(record(n, n * 3 + 1)).unwrap();
    }
    store.flush(10).unwrap();

    store.age();
    let dropped = store.evict(usize::MAX);
    assert!(
        dropped > 0,
        "clean accounts should be evictable after a flush"
    );
    assert!(store.resident() < 300);

    for n in 0..300u64 {
        let got = store.get(&key(n)).unwrap().expect("still in the store");
        assert_eq!(got.lamports, n * 3 + 1, "evicted then reloaded intact");
    }
}

#[test]
fn a_dirty_account_is_never_evicted_before_it_is_flushed() {
    // Its record is the only copy of the change.
    let dir = TempStore::new("dirty-evict");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    for n in 0..100u64 {
        store.put(record(n, n + 1)).unwrap();
    }
    store.age();
    assert_eq!(store.evict(usize::MAX), 0, "all 100 are dirty");
    assert_eq!(store.resident(), 100);
    assert_eq!(store.dirty_len(), 100);

    store.flush(5).unwrap();
    for n in 0..100u64 {
        let got = store.get(&key(n)).unwrap().unwrap();
        assert_eq!(got.lamports, n + 1, "nothing was lost");
    }
}

#[test]
fn the_negative_cache_stops_a_repeated_miss_hitting_the_store() {
    let dir = TempStore::new("negative");
    let store = StateStore::open(dir.path(), small()).expect("opens");
    let missing = key(999_999);

    assert!(store.get(&missing).unwrap().is_none());
    let first = store.stats();
    assert_eq!(first.store_reads, 1);
    assert_eq!(first.store_misses, 1);

    for _ in 0..20 {
        assert!(store.get(&missing).unwrap().is_none());
    }
    let after = store.stats();
    assert_eq!(
        after.store_reads, 1,
        "20 further misses must not become 20 read transactions"
    );
    assert_eq!(after.negative_hits, 20);
}

#[test]
fn a_tier_full_of_cached_absences_still_shrinks_to_the_floor() {
    // The whole eviction policy is a fraction of `active_accounts` applied to
    // `resident()`, which is `ColoredIndex::len()` -- and that counts negative
    // cache entries. The sweep used to skip them, so a node whose negative
    // cache had grown past the trigger swept the whole table on every check,
    // freed nothing, and never got back under it. blockchain3 spent two spells
    // of 2026-12-18 doing exactly that, losing 1.4 slots/s to the cluster each
    // time, until the gap watchdog restarted it.
    //
    // This is that shape through the real store: nothing resident at all, every
    // entry an absence with its own placeholder record in the arena.
    let dir = TempStore::new("absence-shrink");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    let active = store.config().active_accounts;
    let floor = active / 2;

    let mut n = 0u64;
    while store.resident() <= active * 3 / 4 {
        n += 1;
        assert!(
            store.get(&key(500_000 + n)).unwrap().is_none(),
            "these keys must all miss",
        );
    }
    let before = store.resident();
    assert!(before > floor, "the tier has to start over the floor");

    let freed = store.evict(before - floor);

    assert!(freed > 0, "the sweep took nothing from {before} absences");
    assert!(
        store.resident() <= floor,
        "{before} -> {} (freed {freed}) did not reach the floor {floor}",
        store.resident(),
    );
    // And the absences are still absences: what was evicted goes back to the
    // store on the next read, which is what makes them safe to drop.
    assert!(store.get(&key(500_001)).unwrap().is_none());
}

// ---------------------------------------------------------------------------
// Flush semantics
// ---------------------------------------------------------------------------

#[test]
fn a_closed_account_is_deleted_from_the_store() {
    // Zero lamports means closed. Leaving it behind would accumulate husks
    // forever, and the whole point of this store is bounded state.
    let dir = TempStore::new("closed");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    store.put(record(1, 500)).unwrap();
    store.flush(1).unwrap();
    assert!(store.get(&key(1)).unwrap().is_some());

    // Close it.
    store.put(AccountRecord::empty(key(1), 0)).unwrap();
    let report = store.flush(2).unwrap();
    assert_eq!(report.deleted, 1, "a zero-lamport account is deleted");
    assert_eq!(report.written, 0);

    // Drop it from RAM so the answer has to come from MDBX.
    store.age();
    store.evict(usize::MAX);
    store.age();
    store.evict(usize::MAX);
    assert!(
        store.get(&key(1)).unwrap().is_none(),
        "a closed account must be gone from the store too"
    );
}

#[test]
fn the_checkpoint_and_the_records_land_together() {
    // They are written in one transaction, so the store is never consistent
    // with a slot whose records it has not fully written.
    let dir = TempStore::new("atomic");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    for n in 0..20u64 {
        store.put(record(n, 1)).unwrap();
    }
    store.flush(7).unwrap();
    assert_eq!(store.checkpoint().unwrap().unwrap().slot, 7);

    for n in 20..40u64 {
        store.put(record(n, 2)).unwrap();
    }
    store.flush(9).unwrap();
    assert_eq!(store.checkpoint().unwrap().unwrap().slot, 9);

    // Reopen: everything up to slot 9 is there.
    drop(store);
    let store = StateStore::open(dir.path(), small()).expect("reopens");
    assert_eq!(store.checkpoint().unwrap().unwrap().slot, 9);
    for n in 0..40u64 {
        assert!(store.get(&key(n)).unwrap().is_some(), "record {n} missing");
    }
}

#[test]
fn an_empty_flush_is_cheap_and_still_moves_the_checkpoint() {
    let dir = TempStore::new("empty-flush");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    let report = store.flush(100).unwrap();
    assert_eq!(report.written, 0);
    assert_eq!(report.checkpoint_slot, 100);
    // A slot with no account changes is normal; the checkpoint should still
    // advance so replay does not redo work. It is recorded on the next real
    // flush, since writing meta alone would be a transaction per empty slot.
    assert_eq!(
        store.checkpoint().unwrap(),
        None,
        "an empty flush writes no transaction at all"
    );
}

#[test]
fn a_hot_account_is_written_once_per_flush_not_once_per_change() {
    // This is where the design's batching earns its keep.
    let dir = TempStore::new("hot");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    for i in 0..1_000u64 {
        store.put(record(1, i)).unwrap();
    }
    assert_eq!(store.dirty_len(), 1, "one account, however many changes");
    let report = store.flush(1).unwrap();
    assert_eq!(report.written, 1, "and one write");
    assert_eq!(
        store.get(&key(1)).unwrap().unwrap().lamports,
        999,
        "the last value wins"
    );
}

// ---------------------------------------------------------------------------
// Bootstrap and schema
// ---------------------------------------------------------------------------

#[test]
fn bulk_load_appends_when_sorted_and_says_so_when_not() {
    let dir = TempStore::new("bulk");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    let mut sorted: Vec<AccountRecord> = (0..500u64).map(|n| record(n, n + 1)).collect();
    sorted.sort_by_key(|r| r.key);
    let report = store.bulk_load(7, sorted.clone()).expect("bulk load");
    assert_eq!(report.loaded, 500);
    assert_eq!(
        report.out_of_order, 0,
        "a sorted load must be able to append throughout"
    );

    for r in &sorted {
        let got = store.get(&r.key).unwrap().expect("loaded");
        assert_eq!(got.lamports, r.lamports);
    }

    // Unsorted input still works, but is reported, because it is much slower
    // and the design's bootstrap depends on sorting first.
    let dir2 = TempStore::new("bulk-unsorted");
    let mut store2 = StateStore::open(dir2.path(), small()).expect("opens");
    let unsorted: Vec<AccountRecord> = (0..100u64).rev().map(|n| record(n + 10_000, 1)).collect();
    let report = store2.bulk_load(7, unsorted).expect("bulk load");
    assert_eq!(report.loaded, 100);
    assert!(
        report.out_of_order > 0,
        "out-of-order input should be reported, not silently slow"
    );
}

#[test]
fn a_store_from_another_schema_version_is_refused() {
    let dir = TempStore::new("schema");
    {
        let store = StateStore::open(dir.path(), small()).expect("opens");
        drop(store);
    }
    // Rewrite the schema version behind the store's back, the way an older or
    // newer build would have left it.
    {
        use libmdbx::{Database, DatabaseOptions, NoWriteMap, WriteFlags};
        // max_tables must be set or named tables cannot be opened at all.
        let opts = DatabaseOptions {
            max_tables: Some(4),
            ..Default::default()
        };
        let db: Database<NoWriteMap> =
            Database::open_with_options(dir.path(), opts).expect("reopen raw");
        let txn = db.begin_rw_txn().unwrap();
        let meta = txn.open_table(Some("meta")).unwrap();
        txn.put(
            &meta,
            b"schema_version",
            (SCHEMA_VERSION + 1).to_le_bytes(),
            WriteFlags::UPSERT,
        )
        .unwrap();
        txn.commit().unwrap();
    }
    match StateStore::open(dir.path(), small()) {
        Err(StoreError::Schema { found }) => assert_eq!(found, SCHEMA_VERSION + 1),
        other => panic!("a mismatched schema must be refused, got {other:?}"),
    }
}

#[test]
fn record_capacity_below_active_accounts_is_refused() {
    // The slab has to hold at least as many records as the index has entries,
    // plus slack for retired-not-yet-reclaimed slots.
    let dir = TempStore::new("badconfig");
    let cfg = StoreConfig {
        active_accounts: 1000,
        record_capacity: 500,
        ..Default::default()
    };
    assert!(matches!(
        StateStore::open(dir.path(), cfg),
        Err(StoreError::BadConfig { .. })
    ));
}

// ---------------------------------------------------------------------------
// Maintenance
// ---------------------------------------------------------------------------

#[test]
fn maintain_grows_the_index_when_the_active_set_outgrows_it() {
    let dir = TempStore::new("maintain");
    let cfg = StoreConfig {
        active_accounts: 64,
        record_capacity: 40_000,
        ..Default::default()
    };
    let mut store = StateStore::open(dir.path(), cfg).expect("opens");

    // Push past the growth threshold, maintaining as we go, which is what a
    // node does between flushes.
    let mut inserted = 0u64;
    for n in 0..5_000u64 {
        match store.put(record(n, n + 1)) {
            Ok(()) => inserted += 1,
            Err(StoreError::IndexFull(_)) => {
                let m = store.maintain();
                assert!(m.index_grew || m.index_compacted, "maintain should act");
                store.put(record(n, n + 1)).expect("after growing");
                inserted += 1;
            }
            Err(e) => panic!("unexpected {e:?}"),
        }
        if n % 500 == 0 {
            store.maintain();
        }
    }
    assert_eq!(inserted, 5_000);
    store.flush(1).unwrap();

    for n in 0..5_000u64 {
        assert!(
            store.get(&key(n)).unwrap().is_some(),
            "growth must not lose account {n}"
        );
    }
}

#[test]
fn ram_usage_counts_the_slab_chunks_that_exist_rather_than_the_capacity() {
    let dir = TempStore::new("ram");
    let capacity = 1 << 17;
    let cfg = StoreConfig {
        active_accounts: 1 << 16,
        record_capacity: capacity,
        ..Default::default()
    };
    let store = StateStore::open(dir.path(), cfg).expect("opens");

    // The index is allocated up front and stays that way on purpose: it is
    // probed at random, so a tenth of its entries still touch nearly every
    // page, and lazy allocation would buy residency nothing while adding an
    // indirection to the hottest path. The record slab is the opposite --
    // slots come off a bump pointer, so the untouched part is a contiguous
    // tail and allocating it up front only dirtied pages the kernel then had
    // to swap.
    let empty = store.ram_bytes();
    assert!(empty > 0, "the index is there even when nothing is stored");
    let eager_slab = capacity * std::mem::size_of::<Option<AccountRecord>>();
    assert!(
        empty < eager_slab / 4,
        "a store with no records must not be carrying its slab capacity: \
         {empty} bytes against {eager_slab} for the slab alone"
    );

    for n in 0..1_000u64 {
        store.put(record(n, n + 1)).expect("put");
    }
    let filled = store.ram_bytes();
    assert!(
        filled > empty,
        "storing records must show up in ram_bytes: {empty} -> {filled}"
    );
    assert!(
        filled < eager_slab,
        "and a thousand records must still cost less than the whole capacity: \
         {filled} against {eager_slab}"
    );
}

// ---------------------------------------------------------------------------
// The accounts lattice hash
// ---------------------------------------------------------------------------

/// The invariant the whole thing rests on: the hash maintained incrementally
/// from per-flush deltas must equal the hash of a full scan of the store.
///
/// If these ever disagree, the incremental path has a bug and the follower
/// would report a wrong state hash while believing it was right.
#[test]
fn the_incremental_hash_equals_a_full_rescan() {
    let dir = TempStore::new("lthash-rescan");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    assert_eq!(
        *store.lt_hash(),
        LtHash::identity(),
        "an empty store hashes to the identity"
    );

    // Several flushes, with creations, updates and deletions mixed in, so the
    // incremental path has to get every case right.
    for round in 0..5u64 {
        for i in 0..40u64 {
            let n = round * 40 + i;
            store.put(record(n, 1_000 + n)).expect("put");
        }
        if round > 0 {
            // Update accounts written in an earlier round, which by now are
            // only on disk for some of them -- the case `put` alone cannot see.
            for i in 0..10u64 {
                let n = (round - 1) * 40 + i;
                store.put(record(n, 5_000_000 + n)).expect("update");
            }
        }
        if round > 1 {
            for i in 20..25u64 {
                let n = (round - 2) * 40 + i;
                store.put(record(n, 0)).expect("close");
            }
        }
        let report = store.flush(100 + round).expect("flush");
        assert!(report.lt_hash_changes > 0, "round {round} changed nothing");

        let scanned = store.recompute_lt_hash().expect("rescan");
        assert_eq!(
            *store.lt_hash(),
            scanned,
            "after flushing slot {}, the incremental hash diverged from a rescan",
            100 + round
        );
    }
}

#[test]
fn the_hash_survives_a_reopen() {
    let dir = TempStore::new("lthash-reopen");
    let expected;
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        for n in 0..50u64 {
            store.put(record(n, 7_000 + n)).expect("put");
        }
        store.flush(42).expect("flush");
        expected = store.lt_hash().clone();
        assert_ne!(expected, LtHash::identity());
    }
    let store = StateStore::open(dir.path(), small()).expect("reopens");
    assert_eq!(
        *store.lt_hash(),
        expected,
        "the hash must come back from the checkpoint, not start over"
    );
    assert_eq!(store.recompute_lt_hash().expect("rescan"), expected);
}

/// Closing every account must return the hash to the identity, because a
/// zero-lamport account hashes to the identity and so contributes nothing.
#[test]
fn emptying_the_store_returns_the_hash_to_the_identity() {
    let dir = TempStore::new("lthash-empty");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    for n in 0..30u64 {
        store.put(record(n, 1_000 + n)).expect("put");
    }
    store.flush(1).expect("flush");
    assert_ne!(*store.lt_hash(), LtHash::identity());

    for n in 0..30u64 {
        store.put(record(n, 0)).expect("close");
    }
    let report = store.flush(2).expect("flush");
    assert_eq!(report.deleted, 30);
    assert_eq!(
        *store.lt_hash(),
        LtHash::identity(),
        "a store with no live accounts must hash to the identity again"
    );
}

/// The order accounts are written in, and how they are split across flushes,
/// must not change the result. This is the homomorphic property doing its job.
#[test]
fn the_hash_is_independent_of_write_order_and_flush_boundaries() {
    let one = TempStore::new("lthash-order-a");
    let other = TempStore::new("lthash-order-b");

    // All in one flush, ascending.
    let mut a = StateStore::open(one.path(), small()).expect("opens");
    for n in 0..60u64 {
        a.put(record(n, 2_000 + n)).expect("put");
    }
    a.flush(9).expect("flush");

    // Descending, split across three flushes.
    let mut b = StateStore::open(other.path(), small()).expect("opens");
    for chunk in [40..60u64, 20..40u64, 0..20u64] {
        for n in chunk.rev() {
            b.put(record(n, 2_000 + n)).expect("put");
        }
        b.flush(9).expect("flush");
    }

    assert_eq!(*a.lt_hash(), *b.lt_hash());
}

/// Rewriting a record with identical hashed fields is not a change. Only
/// `rent_epoch` differs here, and Agave does not hash it.
#[test]
fn rewriting_identical_state_does_not_count_as_a_change() {
    let dir = TempStore::new("lthash-noop");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    let mut rec = record(1, 500);
    store.put(rec.clone()).expect("put");
    store.flush(1).expect("flush");
    let before = store.lt_hash().clone();

    rec.rent_epoch = rec.rent_epoch.wrapping_add(1);
    store.put(rec).expect("put again");
    let report = store.flush(2).expect("flush");

    assert_eq!(report.written, 1, "it is still written to disk");
    assert_eq!(
        report.lt_hash_changes, 0,
        "but rent_epoch is not hashed, so the hash did not move"
    );
    assert_eq!(*store.lt_hash(), before);
}

/// A store built without the hash can adopt one by scanning.
#[test]
fn a_rescanned_hash_can_be_adopted_and_then_maintained() {
    let dir = TempStore::new("lthash-adopt");
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        for n in 0..20u64 {
            store.put(record(n, 3_000 + n)).expect("put");
        }
        store.flush(1).expect("flush");

        // Pretend the hash was never maintained.
        store.adopt_lt_hash(LtHash::identity()).expect("clobber");
        assert_eq!(*store.lt_hash(), LtHash::identity());

        let scanned = store.recompute_lt_hash().expect("rescan");
        store.adopt_lt_hash(scanned.clone()).expect("adopt");
        assert_eq!(*store.lt_hash(), scanned);

        // And it stays correct from here on.
        store.put(record(99, 12_345)).expect("put");
        store.flush(2).expect("flush");
        assert_eq!(*store.lt_hash(), store.recompute_lt_hash().expect("rescan"));
    }
    // It was persisted, not just held in memory.
    let reopened = StateStore::open(dir.path(), small()).expect("reopens");
    assert_eq!(
        *reopened.lt_hash(),
        reopened.recompute_lt_hash().expect("rescan")
    );
}

/// A hash that cannot be decoded must stop the store from opening. Starting
/// over from the identity would look fine and be wrong.
#[test]
fn an_unreadable_stored_hash_is_refused_rather_than_ignored() {
    use libmdbx::{Database, DatabaseOptions, NoWriteMap, WriteFlags};
    let dir = TempStore::new("lthash-corrupt");
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        store.put(record(1, 100)).expect("put");
        store.flush(1).expect("flush");
    }
    {
        let db: Database<NoWriteMap> = Database::open_with_options(
            dir.path(),
            DatabaseOptions {
                max_tables: Some(4),
                ..Default::default()
            },
        )
        .expect("reopen raw");
        let txn = db.begin_rw_txn().expect("rw");
        let meta = txn.open_table(Some("meta")).expect("meta");
        txn.put(&meta, b"accounts_lt_hash", b"short", WriteFlags::UPSERT)
            .expect("corrupt");
        txn.commit().expect("commit");
    }
    let Err(err) = StateStore::open(dir.path(), small()) else {
        panic!("opening must fail rather than silently start from the identity");
    };
    assert!(
        matches!(err, StoreError::BadLtHash(_)),
        "unexpected error: {err}"
    );
}

/// Bulk load is the bootstrap path and must maintain the hash too, including
/// when its append fast path falls back.
#[test]
fn bulk_load_maintains_the_hash() {
    let dir = TempStore::new("lthash-bulk");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    let mut sorted: Vec<AccountRecord> = (0..100u64).map(|n| record(n, 4_000 + n)).collect();
    sorted.sort_by_key(|r| r.key);
    let report = store.bulk_load(11, sorted).expect("bulk load");
    assert_eq!(report.loaded, 100);
    assert_eq!(report.lt_hash_changes, 100);
    assert_eq!(
        *store.lt_hash(),
        store.recompute_lt_hash().expect("rescan"),
        "after a sorted bulk load"
    );

    // Load some of the same keys again with different balances: these go down
    // the overwrite path, which must mix the old state out.
    let mut again: Vec<AccountRecord> = (0..30u64).map(|n| record(n, 9_000_000 + n)).collect();
    again.sort_by_key(|r| r.key);
    store.bulk_load(12, again).expect("second bulk load");
    assert_eq!(
        *store.lt_hash(),
        store.recompute_lt_hash().expect("rescan"),
        "after overwriting keys that were already stored"
    );
}

/// A closed account must read as absent immediately, not once it happens to be
/// evicted.
///
/// This was a real defect: `get` returned the zero-lamport record while it was
/// still resident, so whether an account "existed" depended on cache state.
/// The original closed-account test only passed because it evicted first.
#[test]
fn a_closed_account_reads_as_absent_without_waiting_for_eviction() {
    let dir = TempStore::new("closed-resident");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    store.put(record(1, 500)).unwrap();
    store.flush(1).unwrap();
    assert!(store.get(&key(1)).unwrap().is_some());

    // Close it. No flush yet: within a slot, a closed account is closed.
    store.put(AccountRecord::empty(key(1), 0)).unwrap();
    assert!(
        store.get(&key(1)).unwrap().is_none(),
        "closed before the flush must already read as absent"
    );
    assert!(store.get_uncached(&key(1)).unwrap().is_none());
    assert_eq!(store.resident(), 1, "the record is still in RAM, though");

    // And after the flush, still absent -- now from the negative cache.
    store.flush(2).unwrap();
    assert!(store.get(&key(1)).unwrap().is_none());
    assert!(store.get_uncached(&key(1)).unwrap().is_none());

    // The negative-cache entry means no disk read. Prove it by counting.
    let before = store.stats().negative_hits;
    assert!(store.get(&key(1)).unwrap().is_none());
    assert!(store.get_uncached(&key(1)).unwrap().is_none());
    assert_eq!(
        store.stats().negative_hits,
        before + 2,
        "a closed account should be answered from the negative cache, \
         not by reading MDBX"
    );
}

/// Reopening the store, where nothing is resident, must agree with the
/// in-memory answer.
#[test]
fn a_closed_account_is_still_absent_after_a_reopen() {
    let dir = TempStore::new("closed-reopen");
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        store.put(record(1, 500)).unwrap();
        store.put(record(2, 600)).unwrap();
        store.flush(1).unwrap();
        store.put(AccountRecord::empty(key(1), 0)).unwrap();
        store.flush(2).unwrap();
    }
    let store = StateStore::open(dir.path(), small()).expect("reopens");
    assert!(store.get(&key(1)).unwrap().is_none(), "closed stays closed");
    assert!(store.get(&key(2)).unwrap().is_some(), "the other survives");
}

/// `bulk_load` commits state, so it must record the slot that state belongs
/// to. It writes straight to MDBX without marking the index dirty, so a
/// following `flush` finds nothing to do and returns early — meaning a
/// bootstrapped store used to report no checkpoint at all, leaving replay with
/// nowhere to resume from.
#[test]
fn bulk_load_records_the_checkpoint_it_loaded() {
    let dir = TempStore::new("bulk-checkpoint");
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        assert_eq!(store.checkpoint().unwrap(), None);

        let mut records: Vec<AccountRecord> = (0..40u64).map(|n| record(n, 500 + n)).collect();
        records.sort_by_key(|r| r.key);
        store.bulk_load(4_242, records).expect("bulk load");

        assert_eq!(
            store.checkpoint().unwrap().map(|c| c.slot),
            Some(4_242),
            "the slot must be persisted by bulk_load itself"
        );
        // A flush with nothing dirty must not disturb it.
        store.flush(4_242).expect("flush");
        assert_eq!(store.checkpoint().unwrap().map(|c| c.slot), Some(4_242));
    }
    let store = StateStore::open(dir.path(), small()).expect("reopens");
    assert_eq!(store.checkpoint().unwrap().map(|c| c.slot), Some(4_242));
    assert_eq!(*store.lt_hash(), store.recompute_lt_hash().expect("rescan"));
}

/// The slot an account was last written at has to survive the codec, the
/// flush and a reopen.
///
/// It exists because Agave's read path returns `(AccountSharedData, Slot)` and
/// its callers use that slot — address-lookup-table deactivation checks among
/// them. A store that loses it can verify Agave's answers but cannot replace
/// them, which is the whole point of carrying it.
#[test]
fn the_write_slot_survives_the_codec_and_a_reopen() {
    let dir = TempStore::new("write-slot");
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        for n in 0..40u64 {
            let mut rec = record(n, 1_000 + n);
            rec.slot = 500 + n;
            store.put(rec).expect("put");
        }
        // Read back from RAM first.
        let hot = store.get(&key(7)).expect("read").expect("present");
        assert_eq!(hot.slot, 507, "the RAM tier must carry it");
        store.flush(900).expect("flush");
    }
    let store = StateStore::open(dir.path(), small()).expect("reopens");
    for n in 0..40u64 {
        let rec = store.get_uncached(&key(n)).expect("read").expect("present");
        assert_eq!(
            rec.slot,
            500 + n,
            "account {n}'s write slot did not survive MDBX"
        );
    }
    // Not the checkpoint slot, which is a different thing entirely.
    assert_eq!(store.checkpoint().unwrap().map(|c| c.slot), Some(900));
}

/// Rewriting an account moves its slot forward, and the hash does not move:
/// Agave does not hash the slot, so neither does this.
#[test]
fn rewriting_moves_the_slot_without_moving_the_hash() {
    let dir = TempStore::new("slot-vs-hash");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    let mut rec = record(1, 777);
    rec.slot = 10;
    store.put(rec.clone()).expect("put");
    store.flush(10).expect("flush");
    let hash_at_10 = store.lt_hash().clone();
    assert_eq!(store.get(&key(1)).unwrap().unwrap().slot, 10);

    rec.slot = 20;
    store.put(rec).expect("put again");
    let report = store.flush(20).expect("flush");
    assert_eq!(
        store.get(&key(1)).unwrap().unwrap().slot,
        20,
        "slot advanced"
    );
    assert_eq!(
        report.lt_hash_changes, 0,
        "the slot is not hashed, so the hash must not have moved"
    );
    assert_eq!(*store.lt_hash(), hash_at_10);
}

/// A store written by the previous codec must be refused, not misread. The
/// slot added eight bytes to every record, so a v1 value decoded as v2 would
/// read its data as part of the header.
#[test]
fn a_store_from_the_previous_codec_is_refused() {
    use libmdbx::{Database, DatabaseOptions, NoWriteMap, WriteFlags};
    let dir = TempStore::new("old-codec");
    {
        let mut store = StateStore::open(dir.path(), small()).expect("opens");
        store.put(record(1, 100)).expect("put");
        store.flush(1).expect("flush");
    }
    {
        let db: Database<NoWriteMap> = Database::open_with_options(
            dir.path(),
            DatabaseOptions {
                max_tables: Some(4),
                ..Default::default()
            },
        )
        .expect("reopen raw");
        let txn = db.begin_rw_txn().expect("rw");
        let meta = txn.open_table(Some("meta")).expect("meta");
        txn.put(
            &meta,
            b"schema_version",
            1u64.to_le_bytes(),
            WriteFlags::UPSERT,
        )
        .expect("downgrade");
        txn.commit().expect("commit");
    }
    let Err(err) = StateStore::open(dir.path(), small()) else {
        panic!("a store from the previous schema must not open");
    };
    assert!(
        matches!(err, StoreError::Schema { found: 1 }),
        "unexpected error: {err}"
    );
}

// ---------------------------------------------------------------------------
// Bootstrap info: what replaces Agave's index generation
// ---------------------------------------------------------------------------

/// A record with a chosen owner, so owner grouping can be tested.
fn owned(n: u64, lamports: u64, owner: Pubkey) -> AccountRecord {
    let mut r = record(n, lamports);
    r.owner = owner;
    r
}

#[test]
fn the_bootstrap_scan_agrees_with_the_maintained_hash() {
    // The incremental hash and a full rescan are supposed to be the same
    // number. If they ever diverge, every claim about this store's
    // correctness is void -- so this is the assertion that matters most.
    let dir = TempStore::new("bootstrap-hash");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    for n in 0..200u64 {
        store.put(record(n, 1_000 + n)).unwrap();
    }
    store.flush(7).unwrap();

    let info = store.scan_for_bootstrap(&[]).expect("scans");
    assert_eq!(
        &info.lt_hash,
        store.lt_hash(),
        "the scanned hash must equal the one maintained incrementally"
    );
    assert_eq!(info.live_accounts, 200);
}

#[test]
fn capitalization_and_data_len_are_the_sums_over_live_accounts() {
    let dir = TempStore::new("bootstrap-sums");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    let mut lamports = 0u64;
    let mut data = 0u64;
    for n in 0..100u64 {
        let r = record(n, 1_000 + n);
        lamports += r.lamports;
        data += r.data.len() as u64;
        store.put(r).unwrap();
    }
    store.flush(1).unwrap();

    let info = store.scan_for_bootstrap(&[]).expect("scans");
    assert_eq!(info.capitalization, lamports);
    assert_eq!(info.accounts_data_len, data);
}

#[test]
fn a_zero_lamport_record_counts_toward_nothing() {
    // `get` already treats a zero-lamport record as absent. The aggregates
    // have to agree with that, or the capitalization handed to Agave would
    // include accounts the store itself says do not exist -- and Agave
    // compares it against the bank's own figure.
    // It has to arrive via bulk_load, which is the authoritative-mode
    // bootstrap path and the only way such a record reaches the table.
    // put + flush cannot produce one: flush *deletes* a closed account and
    // leaves a negative-cache entry instead. bulk_load does not filter,
    // because snapshot-reader feeds it append-vec contents and append-vecs
    // genuinely do store zero-lamport accounts. So this skip is not
    // defensive dead code -- it is load-bearing exactly where authoritative
    // mode gets its initial state.
    let dir = TempStore::new("bootstrap-zero");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    let mut recs = vec![record(1, 500), record(2, 0)];
    recs.sort_by_key(|r| r.key); // bulk_load wants ascending keys
    store.bulk_load(1, recs).unwrap();

    let info = store.scan_for_bootstrap(&[]).expect("scans");
    assert_eq!(info.live_accounts, 1, "only the funded account is live");
    assert_eq!(info.zero_lamport_records, 1, "and the other is reported");
    assert_eq!(info.capitalization, 500);
    assert_eq!(
        info.accounts_data_len, 64,
        "the zero-lamport record's data must not be counted"
    );
    assert!(
        store.get(&key(2)).unwrap().is_none(),
        "the store agrees it does not exist"
    );
}

#[test]
fn owners_of_interest_come_back_sorted_and_deduplicated() {
    // Agave documents pubkeys_by_owner as "sorted, no repeats", and builds the
    // stakes cache from it. A different order would make two nodes disagree
    // about nothing at all.
    let dir = TempStore::new("bootstrap-owners");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    let stake = [7u8; 32];
    let vote = [9u8; 32];
    let other = [3u8; 32];

    let mut expect_stake = Vec::new();
    for n in 0..30u64 {
        let owner = match n % 3 {
            0 => stake,
            1 => vote,
            _ => other,
        };
        if owner == stake {
            expect_stake.push(key(n));
        }
        store.put(owned(n, 100 + n, owner)).unwrap();
    }
    store.flush(1).unwrap();

    let info = store.scan_for_bootstrap(&[stake, vote]).expect("scans");
    assert_eq!(info.pubkeys_by_owner.len(), 2, "only what was asked for");

    let got = &info.pubkeys_by_owner[&stake];
    expect_stake.sort_unstable();
    assert_eq!(got, &expect_stake);
    let mut sorted = got.clone();
    sorted.sort_unstable();
    assert_eq!(got, &sorted, "must be sorted");
    assert_eq!(info.pubkeys_by_owner[&vote].len(), 10);
    assert!(
        !info.pubkeys_by_owner.contains_key(&other),
        "an owner not asked about must not appear"
    );
}

#[test]
fn an_unasked_owner_costs_nothing_and_an_empty_request_is_valid() {
    let dir = TempStore::new("bootstrap-empty");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    store.put(record(1, 5)).unwrap();
    store.flush(1).unwrap();

    let info = store.scan_for_bootstrap(&[]).expect("scans");
    assert!(info.pubkeys_by_owner.is_empty());

    // An owner that owns nothing is present but empty, so the consumer does
    // not have to distinguish "not asked" from "owns nothing".
    let nobody = [42u8; 32];
    let info = store.scan_for_bootstrap(&[nobody]).expect("scans");
    assert_eq!(info.pubkeys_by_owner[&nobody], Vec::<Pubkey>::new());
}

#[test]
fn a_closed_account_reads_the_same_cold_and_warm() {
    // The regression this guards: the zero-lamport filter was applied to a
    // resident record but not to a record read from MDBX, so the FIRST read of
    // a closed account returned it and the SECOND returned None. Whether an
    // account exists must not depend on whether it has been read before.
    let dir = TempStore::new("closed-cold-warm");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    let mut recs = vec![record(1, 500), record(2, 0)];
    recs.sort_by_key(|r| r.key);
    store.bulk_load(1, recs).unwrap();

    // Cold: nothing is resident yet, so this goes to the store.
    let cold = store.get(&key(2)).unwrap().cloned();
    // Warm: whatever the cold read cached, ask again.
    let warm = store.get(&key(2)).unwrap().cloned();
    assert_eq!(cold, warm, "cold and warm reads must agree");
    assert!(cold.is_none(), "a closed account does not exist");

    // get_uncached shares read_store, so it has to agree too.
    assert!(store.get_uncached(&key(2)).unwrap().is_none());

    // And the funded account is unaffected by any of this.
    assert_eq!(store.get(&key(1)).unwrap().unwrap().lamports, 500);
    assert_eq!(store.get_uncached(&key(1)).unwrap().unwrap().lamports, 500);
}

// ---------------------------------------------------------------------------
// Space accounting: unbounded growth is a slow outage
// ---------------------------------------------------------------------------

#[test]
fn space_accounting_separates_live_bytes_from_reusable_ones() {
    let dir = TempStore::new("space");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");
    for n in 0..300u64 {
        store.put(record(n, 1_000 + n)).unwrap();
    }
    store.flush(1).unwrap();

    let s = store.space().expect("space");
    assert!(s.page_size >= 512, "a real page size");
    assert!(s.high_water_bytes > 0, "something was written");
    assert!(
        s.map_size_bytes >= s.high_water_bytes,
        "the reserved map cannot be smaller than what is used"
    );
    assert!(s.entries >= 300, "every account is an entry, got {}", s.entries);
    assert!(
        s.live_bytes() <= s.high_water_bytes,
        "live cannot exceed the high-water mark"
    );
    assert!((0.0..=1.0).contains(&s.reusable_fraction()));
}

#[test]
fn deleting_and_rewriting_reuses_pages_instead_of_growing_the_file() {
    // The claim behind the geometry settings: MDBX reuses freed pages, so
    // churn does not grow the file without bound. If that were false, a
    // long-running node would fill its disk for no reason -- and the file
    // being much larger than the data would be a leak rather than a
    // high-water mark.
    let dir = TempStore::new("reuse");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    // Round 1: write a batch with real data so pages are actually consumed.
    let payload = 2_000usize;
    for n in 0..400u64 {
        let mut r = record(n, 1_000 + n);
        r.data = std::sync::Arc::new(vec![(n & 0xff) as u8; payload]);
        store.put(r).unwrap();
    }
    store.flush(1).unwrap();
    let after_first = store.space().expect("space").high_water_bytes;
    assert!(after_first > 0);

    // Delete them all: a zero-lamport record is how a deletion reaches the
    // store, and flush removes the rows.
    for n in 0..400u64 {
        store.put(AccountRecord::empty(key(n), 0)).unwrap();
    }
    store.flush(2).unwrap();
    let after_delete = store.space().expect("space");
    assert!(
        after_delete.reusable_bytes > 0,
        "deleting 400 accounts should have freed pages, got {} free",
        after_delete.reusable_bytes
    );

    // Round 2: write a fresh batch of the same size. If the freed pages are
    // reused, the high-water mark should barely move.
    for n in 1_000..1_400u64 {
        let mut r = record(n, 500 + n);
        r.data = std::sync::Arc::new(vec![(n & 0xff) as u8; payload]);
        store.put(r).unwrap();
    }
    store.flush(3).unwrap();
    let after_second = store.space().expect("space").high_water_bytes;

    assert!(
        after_second < after_first * 2,
        "the file nearly doubled for the same amount of data: {after_first} -> \
         {after_second}. Freed pages are not being reused."
    );
    // And the data really is there, so this is not a test of an empty store.
    assert_eq!(store.get(&key(1_200)).unwrap().unwrap().lamports, 1_700);
    assert!(store.get(&key(200)).unwrap().is_none(), "round 1 is gone");
}

#[test]
fn the_geometry_is_set_rather_than_left_to_a_heuristic() {
    // Left unset, MDBX grew a mainnet store to 133 GB of file for 49 GB of
    // data. The defaults must therefore be explicit, not zero.
    let c = StoreConfig::default();
    assert!(c.growth_step_bytes > 0, "growth step must be set");
    assert!(
        c.shrink_threshold_bytes > c.growth_step_bytes,
        "shrink threshold should exceed the growth step, or a store hovering \
         at a boundary grows and shrinks repeatedly"
    );
}

// ---------------------------------------------------------------------------
// Incremental bootstrap info: the fast path must equal the scan it replaces
// ---------------------------------------------------------------------------

fn with_owners(owners: Vec<Pubkey>) -> StoreConfig {
    StoreConfig {
        active_accounts: 4096,
        record_capacity: 8192,
        indexed_owners: owners,
        ..Default::default()
    }
}

fn assert_same(a: &state_store::BootstrapInfo, b: &state_store::BootstrapInfo, what: &str) {
    assert_eq!(a.capitalization, b.capitalization, "{what}: capitalization");
    assert_eq!(a.accounts_data_len, b.accounts_data_len, "{what}: data_len");
    assert_eq!(a.live_accounts, b.live_accounts, "{what}: live_accounts");
    assert_eq!(&a.lt_hash, &b.lt_hash, "{what}: lattice hash");
    let mut ka: Vec<_> = a.pubkeys_by_owner.keys().collect();
    let mut kb: Vec<_> = b.pubkeys_by_owner.keys().collect();
    ka.sort();
    kb.sort();
    assert_eq!(ka, kb, "{what}: owners");
    for k in ka {
        assert_eq!(
            a.pubkeys_by_owner[k], b.pubkeys_by_owner[k],
            "{what}: list for one owner"
        );
    }
}

#[test]
fn the_fast_path_agrees_with_the_scan_after_writes() {
    // The whole point is to stop scanning 190 GB on every start. That is only
    // acceptable if the cheap answer is the same answer.
    let stake = [7u8; 32];
    let vote = [9u8; 32];
    let dir = TempStore::new("fast-writes");
    let mut store = StateStore::open(dir.path(), with_owners(vec![stake, vote])).expect("opens");

    for n in 0..120u64 {
        let mut r = record(n, 1_000 + n);
        r.owner = match n % 3 {
            0 => stake,
            1 => vote,
            _ => [3u8; 32],
        };
        store.put(r).unwrap();
    }
    store.flush(5).unwrap();

    let fast = store.bootstrap_info(&[stake, vote]).expect("fast");
    let slow = store.scan_for_bootstrap(&[stake, vote]).expect("scan");
    assert_same(&fast, &slow, "after writes");
    assert_eq!(fast.live_accounts, 120);
    assert_eq!(fast.pubkeys_by_owner[&stake].len(), 40);
    assert_eq!(fast.pubkeys_by_owner[&vote].len(), 40);
}

#[test]
fn the_fast_path_agrees_after_deletions_and_owner_changes() {
    // Deletions subtract and an owner change must move the account between
    // lists. Getting either wrong would make the cheap answer drift from the
    // truth silently, which is worse than being slow.
    let stake = [7u8; 32];
    let vote = [9u8; 32];
    let dir = TempStore::new("fast-churn");
    let mut store = StateStore::open(dir.path(), with_owners(vec![stake, vote])).expect("opens");

    for n in 0..60u64 {
        let mut r = record(n, 500 + n);
        r.owner = if n % 2 == 0 { stake } else { vote };
        store.put(r).unwrap();
    }
    store.flush(1).unwrap();

    // Move ten stake accounts to vote.
    for n in (0..20u64).step_by(2) {
        let mut r = record(n, 500 + n);
        r.owner = vote;
        store.put(r).unwrap();
    }
    // And close ten vote accounts.
    for n in (41..61u64).step_by(2) {
        store.put(AccountRecord::empty(key(n), 0)).unwrap();
    }
    store.flush(2).unwrap();

    let fast = store.bootstrap_info(&[stake, vote]).expect("fast");
    let slow = store.scan_for_bootstrap(&[stake, vote]).expect("scan");
    assert_same(&fast, &slow, "after churn");
    assert!(
        !fast.pubkeys_by_owner[&stake].contains(&key(0)),
        "an account that changed owner must leave the old list"
    );
    assert!(fast.pubkeys_by_owner[&vote].contains(&key(0)));
}

#[test]
fn the_fast_path_agrees_after_a_bulk_load() {
    // A freshly bootstrapped store must not need a scan at all: that was the
    // 2,237 seconds this exists to remove.
    let stake = [7u8; 32];
    let dir = TempStore::new("fast-bulk");
    let mut store = StateStore::open(dir.path(), with_owners(vec![stake])).expect("opens");

    let mut recs: Vec<_> = (0..200u64)
        .map(|n| {
            let mut r = record(n, 2_000 + n);
            if n % 4 == 0 {
                r.owner = stake;
            }
            r
        })
        .collect();
    recs.sort_by_key(|r| r.key);
    store.bulk_load(99, recs).unwrap();

    let fast = store.bootstrap_info(&[stake]).expect("fast");
    let slow = store.scan_for_bootstrap(&[stake]).expect("scan");
    assert_same(&fast, &slow, "after bulk load");
    assert_eq!(fast.pubkeys_by_owner[&stake].len(), 50);
}

#[test]
fn an_owner_that_is_not_indexed_falls_back_to_scanning() {
    // Returning an empty list for an un-indexed owner would be a wrong answer
    // delivered quickly. Agave builds the stakes cache from these lists.
    let stake = [7u8; 32];
    let other = [11u8; 32];
    let dir = TempStore::new("fast-unindexed");
    let mut store = StateStore::open(dir.path(), with_owners(vec![stake])).expect("opens");
    for n in 0..30u64 {
        let mut r = record(n, 10 + n);
        r.owner = if n % 2 == 0 { stake } else { other };
        store.put(r).unwrap();
    }
    store.flush(1).unwrap();

    let info = store.bootstrap_info(&[stake, other]).expect("info");
    assert_eq!(
        info.pubkeys_by_owner[&other].len(),
        15,
        "the un-indexed owner must still be answered correctly, by scanning"
    );
    assert_eq!(info.pubkeys_by_owner[&stake].len(), 15);
}

#[test]
fn a_store_without_totals_establishes_them_once() {
    // Any store written before the totals existed has none. It must scan, then
    // persist, so the scan happens once per store rather than once per start.
    let stake = [7u8; 32];
    let dir = TempStore::new("fast-legacy");
    {
        let mut store = StateStore::open(dir.path(), with_owners(vec![stake])).expect("opens");
        for n in 0..40u64 {
            let mut r = record(n, 100 + n);
            r.owner = stake;
            store.put(r).unwrap();
        }
        store.flush(3).unwrap();
        // Simulate a legacy store by clearing the totals.
        store.forget_totals_for_test().unwrap();
        let info = store.bootstrap_info(&[stake]).expect("establishes");
        assert_eq!(info.live_accounts, 40);
    }
    // Reopened: the totals are on disk now, so the fast path answers.
    let mut store = StateStore::open(dir.path(), with_owners(vec![stake])).expect("reopens");
    let fast = store.bootstrap_info(&[stake]).expect("fast");
    assert_eq!(fast.live_accounts, 40);
    assert_eq!(fast.pubkeys_by_owner[&stake].len(), 40);
    assert_eq!(fast, store.scan_for_bootstrap(&[stake]).expect("scan"));
}

#[test]
fn a_store_with_no_owner_index_at_all_is_still_answered_correctly() {
    // The trap this guards: persisting only the totals would leave a store
    // claiming "established" with an empty owner index, and the fast path,
    // trusting the totals, would answer with empty lists. That is a wrong
    // answer delivered quickly, on the lists Agave builds the stakes cache
    // from -- the worst of both.
    let stake = [7u8; 32];
    let dir = TempStore::new("no-owner-index");
    {
        let mut store = StateStore::open(dir.path(), with_owners(vec![stake])).expect("opens");
        for n in 0..50u64 {
            let mut r = record(n, 300 + n);
            r.owner = stake;
            store.put(r).unwrap();
        }
        store.flush(4).unwrap();
        // Exactly the shape of a store bootstrapped before any of this: no
        // totals AND no owner index.
        store.forget_bootstrap_for_test(true).unwrap();

        let info = store.bootstrap_info(&[stake]).expect("scans and persists");
        assert_eq!(info.pubkeys_by_owner[&stake].len(), 50, "the scan sees them");
    }
    // Reopened, the fast path must give the same answer, not an empty list.
    let mut store = StateStore::open(dir.path(), with_owners(vec![stake])).expect("reopens");
    let fast = store.bootstrap_info(&[stake]).expect("fast");
    assert_eq!(
        fast.pubkeys_by_owner[&stake].len(),
        50,
        "the owner index must have been persisted alongside the totals"
    );
    assert_eq!(fast, store.scan_for_bootstrap(&[stake]).expect("scan"));
}

/// A store bootstrapped with no owners configured must not claim coverage.
///
/// This is the shape `store-bootstrap` actually produced: it opened with
/// `StoreConfig::default()`, so `bulk_load` established the totals and built no
/// owner index. The fast path's precondition used to be
/// `self.config.indexed_owners` -- the *opener's* intention -- so the seam,
/// opening with stake and vote configured, satisfied it against its own config
/// and was one step from answering with empty owner lists. Agave builds the
/// stakes cache from those lists, so the quick wrong answer would have been
/// far worse than the slow right one.
///
/// The observable cost of the old behaviour was 37 minutes of scan on the first
/// start after every bootstrap. The hazard was that it might instead have been
/// fast and wrong.
#[test]
fn a_store_bulk_loaded_without_owners_refuses_the_fast_path() {
    let dir = TempStore::new("no-owner-claim");
    let owner = [7u8; 32];
    let keys: Vec<Pubkey> = (0..16u8).map(|i| [i; 32]).collect();

    // Loaded by a tool that configured no indexed owners.
    {
        let mut store = StateStore::open(dir.path(), with_owners(vec![])).unwrap();
        let records = keys.iter().map(|k| AccountRecord {
            pre_image: colored_index::PreImage::Unknown,
            key: *k,
            lamports: 1_000,
            owner,
            executable: false,
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(vec![]),
            slot: 10,
        });
        store.bulk_load(10, records).unwrap();
    }

    // Reopened by something that intends to maintain that owner and asks about
    // it. Its own config is satisfied; the store's coverage is not.
    {
        let mut store = StateStore::open(dir.path(), with_owners(vec![owner])).unwrap();
        let info = store.bootstrap_info(&[owner]).unwrap();
        let listed = info.pubkeys_by_owner.get(&owner).expect("owner present");
        assert_eq!(
            listed.len(),
            keys.len(),
            "the answer must be the complete list, which means it had to scan \
             rather than trust an index that was never built"
        );
    }

    // And having scanned, it has built the index and may now answer quickly --
    // with the same answer.
    {
        let mut store = StateStore::open(dir.path(), with_owners(vec![owner])).unwrap();
        let fast = store.bootstrap_info(&[owner]).unwrap();
        assert_eq!(
            fast.pubkeys_by_owner.get(&owner).map(|v| v.len()),
            Some(keys.len()),
            "the second start must be fast and still complete"
        );
    }
}

/// A bulk load that maintains the owners does claim coverage, so the first
/// start after it is fast -- which is the whole point of the fix.
#[test]
fn a_store_bulk_loaded_with_owners_claims_coverage() {
    let dir = TempStore::new("owner-claim");
    let owner = [9u8; 32];
    let keys: Vec<Pubkey> = (0..8u8).map(|i| [i + 100; 32]).collect();

    {
        let mut store = StateStore::open(dir.path(), with_owners(vec![owner])).unwrap();
        let records = keys.iter().map(|k| AccountRecord {
            pre_image: colored_index::PreImage::Unknown,
            key: *k,
            lamports: 500,
            owner,
            executable: false,
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(vec![]),
            slot: 11,
        });
        store.bulk_load(11, records).unwrap();
    }

    let mut store = StateStore::open(dir.path(), with_owners(vec![owner])).unwrap();
    let info = store.bootstrap_info(&[owner]).unwrap();
    assert_eq!(
        info.pubkeys_by_owner.get(&owner).map(|v| v.len()),
        Some(keys.len()),
        "a load that built the index must leave it usable"
    );
    assert_eq!(info.live_accounts, keys.len() as u64);
}

/// The canonical owner list is the one thing both bootstrap paths must agree
/// on, so it is pinned here rather than trusted to stay right.
///
/// This is the test the bug needed and did not have. The store's own behaviour
/// was covered from both sides -- `a_store_bulk_loaded_without_owners_refuses_\
/// the_fast_path` and `a_store_bulk_loaded_with_owners_claims_coverage` both
/// passed throughout -- because the store was never wrong. The caller was:
/// `follower-up` opened with `StoreConfig::default()`, whose owner list is
/// empty, so every production bootstrap built no index and then narrowed the
/// claim away. Tests that only exercise the store cannot see that; what stops
/// it recurring is that the list now has exactly one definition and both
/// callers import it.
#[test]
fn the_canonical_owner_list_is_the_stake_and_vote_programs() {
    let owners = state_store::index_owners_of_interest();
    assert_eq!(owners.len(), 2, "stake and vote, nothing else");

    // Spelled as bytes, not as the base58 the definition uses, so a typo in
    // the definition cannot be matched by the same typo here.
    let stake: Pubkey = [
        6, 161, 216, 23, 145, 55, 84, 42, 152, 52, 55, 189, 254, 42, 122, 178, 85, 127, 83, 92,
        138, 120, 114, 43, 104, 164, 157, 192, 0, 0, 0, 0,
    ];
    let vote: Pubkey = [
        7, 97, 72, 29, 53, 116, 116, 187, 124, 77, 118, 36, 235, 211, 189, 179, 216, 53, 94, 115,
        209, 16, 67, 252, 13, 163, 83, 128, 0, 0, 0, 0,
    ];
    assert!(
        owners.contains(&stake),
        "the stake program must be covered: Agave's generate_index asks for it"
    );
    assert!(
        owners.contains(&vote),
        "the vote program must be covered: the stakes cache is built from it"
    );

    // And a store loaded with exactly that list answers for exactly those
    // owners without scanning.
    let dir = TempStore::new("canonical-owners");
    {
        let mut store = StateStore::open(dir.path(), with_owners(owners.clone())).unwrap();
        let records = (0..4u8).map(|i| AccountRecord {
            pre_image: colored_index::PreImage::Unknown,
            key: [i + 200; 32],
            lamports: 1,
            owner: if i % 2 == 0 { stake } else { vote },
            executable: false,
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(vec![]),
            slot: 12,
        });
        store.bulk_load(12, records).unwrap();
    }

    let mut store = StateStore::open(dir.path(), with_owners(owners.clone())).unwrap();
    let info = store.bootstrap_info(&owners).unwrap();
    assert_eq!(
        info.pubkeys_by_owner.get(&stake).map(|v| v.len()),
        Some(2),
        "stake accounts must be listed from the index the load built"
    );
    assert_eq!(
        info.pubkeys_by_owner.get(&vote).map(|v| v.len()),
        Some(2),
        "vote accounts must be listed from the index the load built"
    );
}

/// The two read paths must agree, because the serving seam switched from one to
/// the other.
///
/// `serve` used `get_uncached`, which reads without making the record resident,
/// so every served read went past this store's RAM tier to MDBX
/// (read_only_accounts_cache_hits=0 against 1,380,481 misses, measured). It now
/// uses `get`, which makes the record resident -- and that is only safe if the
/// two answer identically, in particular for a closed account. A `get` that
/// resurrected a zero-lamport record would reproduce the slot-475287656
/// failure exactly: an account the cluster had closed, served as live.
#[test]
fn the_resident_and_uncached_reads_agree() {
    let dir = TempStore::new("read-paths-agree");
    let live = key(1);
    let closed = key(2);
    let never = key(3);

    {
        let mut store = StateStore::open(dir.path(), small()).unwrap();
        store.put(record(1, 5_000)).unwrap();
        // Written, then closed: the record exists with zero lamports, which is
        // how a tombstone reaches the store.
        store.put(record(2, 7_000)).unwrap();
        store.flush(10).unwrap();
        store.put(AccountRecord::empty_at(closed, 0, 11)).unwrap();
        store.flush(11).unwrap();
    }

    // A fresh open, so nothing is resident and both paths must go to disk.
    let store = StateStore::open(dir.path(), small()).unwrap();

    for (what, k) in [("live", live), ("closed", closed), ("never written", never)] {
        let uncached = store.get_uncached(&k).unwrap();
        let resident = store.get(&k).unwrap().cloned();
        assert_eq!(
            uncached.as_ref().map(|r| (r.lamports, r.data.len())),
            resident.as_ref().map(|r| (r.lamports, r.data.len())),
            "{what}: the two read paths disagree on the first read"
        );
        // And again, now that the first call may have made it resident or
        // negative-cached it. This is where the earlier cold-path bug showed
        // up: the first read answered, the second did not.
        let uncached2 = store.get_uncached(&k).unwrap();
        let resident2 = store.get(&k).unwrap().cloned();
        assert_eq!(
            uncached2.as_ref().map(|r| r.lamports),
            resident2.as_ref().map(|r| r.lamports),
            "{what}: the two read paths disagree on the second read"
        );
        assert_eq!(
            uncached.as_ref().map(|r| r.lamports),
            uncached2.as_ref().map(|r| r.lamports),
            "{what}: the uncached read is not stable across calls"
        );
    }

    assert!(store.get(&live).unwrap().is_some(), "the live account is served");
    assert!(
        store.get(&closed).unwrap().is_none(),
        "a closed account is not an account, on either path"
    );
    assert!(store.get(&never).unwrap().is_none(), "never written stays absent");
}

// ---------------------------------------------------------------------------
// The settle under a shared borrow
//
// `flush` is three phases so that the long one can run without the store being
// held exclusively. These are the properties that makes sound, exercised
// through the same `RwLock` shape the seam wraps the store in -- the flush and
// the concurrent writer both take read guards, which is the arrangement whose
// safety rests on `RecordSlab::reclaim` needing `&mut self`.
// ---------------------------------------------------------------------------

#[test]
fn the_three_phases_do_what_one_flush_does() {
    let (ta, tb) = (TempStore::new("phases-a"), TempStore::new("phases-b"));
    let mut a = StateStore::open(ta.path(), small()).unwrap();
    let mut b = StateStore::open(tb.path(), small()).unwrap();

    for n in 0..200 {
        a.put(record(n, 1_000 + n)).unwrap();
        b.put(record(n, 1_000 + n)).unwrap();
    }
    // Something to close, so the negative-cache path runs in both.
    a.flush(1).unwrap();
    b.flush(1).unwrap();
    for n in 0..50 {
        a.put(record(n, 0)).unwrap();
        b.put(record(n, 0)).unwrap();
    }

    let one = a.flush(2).unwrap();

    let prepared = b.flush_prepare();
    assert_eq!(prepared.len(), 50, "the dirty set is what was written");
    assert!(!prepared.is_empty());
    let commit = b.flush_write(&prepared, 2).unwrap();
    assert_eq!(commit.report(), &one, "the report is readable before install");
    let three = b.flush_install(commit);

    assert_eq!(one, three);
    assert_eq!(*a.lt_hash(), *b.lt_hash());
    assert_eq!(a.checkpoint().unwrap(), b.checkpoint().unwrap());
    for n in 0..200 {
        assert_eq!(
            a.get_uncached(&key(n)).unwrap(),
            b.get_uncached(&key(n)).unwrap(),
            "account {n}"
        );
    }
}

#[test]
fn an_empty_prepare_commits_nothing_and_leaves_the_hash_alone() {
    let t = TempStore::new("phases-empty");
    let mut s = StateStore::open(t.path(), small()).unwrap();
    s.put(record(1, 500)).unwrap();
    s.flush(7).unwrap();
    let before = s.lt_hash().clone();

    let prepared = s.flush_prepare();
    assert!(prepared.is_empty());
    let commit = s.flush_write(&prepared, 9).unwrap();
    let report = s.flush_install(commit);

    assert_eq!(report.written, 0);
    assert_eq!(report.checkpoint_slot, 9, "the report says what was asked");
    assert_eq!(*s.lt_hash(), before, "an empty flush cannot move the hash");
    assert_eq!(
        s.checkpoint().unwrap().map(|c| c.slot),
        Some(7),
        "and does not advance the checkpoint on disk"
    );
}

#[test]
fn a_read_is_served_while_a_settle_is_in_flight() {
    use std::sync::{Arc, Barrier, RwLock};

    let t = TempStore::new("phases-read");
    let mut s = StateStore::open(t.path(), small()).unwrap();
    for n in 0..500 {
        s.put(record(n, 1_000 + n)).unwrap();
    }
    s.flush(1).unwrap();
    // Dirty again, so there is a real batch to write.
    for n in 0..500 {
        s.put(record(n, 2_000 + n)).unwrap();
    }

    let store = Arc::new(RwLock::new(s));
    let gate = Arc::new(Barrier::new(2));

    let (fs, fg) = (Arc::clone(&store), Arc::clone(&gate));
    let settle = std::thread::spawn(move || {
        let prepared = {
            let guard = fs.read().unwrap();
            guard.flush_prepare()
        };
        // The long phase, under a *read* guard: this is the whole point.
        let guard = fs.read().unwrap();
        fg.wait();
        let commit = guard.flush_write(&prepared, 2).unwrap();
        drop(guard);
        fs.write().unwrap().flush_install(commit)
    });

    // Reads and writes while the settle holds its read guard. If it held the
    // write lock, as it did before, every one of these would block until the
    // transaction committed.
    gate.wait();
    let guard = store.read().unwrap();
    for n in 0..500 {
        let got = guard.get_uncached(&key(n)).unwrap().expect("resident");
        assert_eq!(got.lamports, 2_000 + n, "read during the settle: {n}");
    }
    // A write lands too, into the next dirty set.
    guard.put(record(9_999, 42)).unwrap();
    drop(guard);

    let report = settle.join().unwrap();
    assert_eq!(report.written, 500);

    let mut guard = store.write().unwrap();
    assert_eq!(guard.dirty_len(), 1, "the concurrent write is still dirty");
    guard.flush(3).unwrap();
    assert_eq!(
        guard.get_uncached(&key(9_999)).unwrap().unwrap().lamports,
        42,
        "and reaches the store at the next settle"
    );
}

#[test]
fn a_write_during_a_settle_is_committed_by_the_next_one() {
    use std::sync::{Arc, Barrier, RwLock};

    // What the settle at slot 2 must commit: the 200-state, with nothing of
    // the 300s that land while it is writing. Compared through the lattice
    // hash, which is a hash of everything the store holds -- so it catches a
    // batch that committed even one record from the wrong side of the cut.
    let want = {
        let t = TempStore::new("phases-cut-ref");
        let mut s = StateStore::open(t.path(), small()).unwrap();
        for n in 0..300 {
            s.put(record(n, 100)).unwrap();
        }
        s.flush(1).unwrap();
        for n in 0..300 {
            s.put(record(n, 200)).unwrap();
        }
        s.flush(2).unwrap();
        s.lt_hash().clone()
    };

    let t = TempStore::new("phases-cut");
    let mut s = StateStore::open(t.path(), small()).unwrap();
    for n in 0..300 {
        s.put(record(n, 100)).unwrap();
    }
    s.flush(1).unwrap();
    for n in 0..300 {
        s.put(record(n, 200)).unwrap();
    }

    let store = Arc::new(RwLock::new(s));
    let gate = Arc::new(Barrier::new(2));
    let (fs, fg) = (Arc::clone(&store), Arc::clone(&gate));

    let settle = std::thread::spawn(move || {
        let prepared = {
            let guard = fs.read().unwrap();
            guard.flush_prepare()
        };
        let guard = fs.read().unwrap();
        fg.wait();
        // Give the writer a moment inside the window.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let commit = guard.flush_write(&prepared, 2).unwrap();
        drop(guard);
        fs.write().unwrap().flush_install(commit)
    });

    gate.wait();
    {
        let guard = store.read().unwrap();
        for n in 0..300 {
            guard.put(record(n, 300)).unwrap();
        }
    }
    let report = settle.join().unwrap();
    assert_eq!(report.written, 300);

    {
        let guard = store.read().unwrap();
        // The settle committed the cut it took, not the writes that landed
        // while it was writing. A checkpoint that mixed the two would be a
        // checkpoint of no slot at all.
        assert_eq!(
            *guard.lt_hash(),
            want,
            "the settle committed the state as of its own cut"
        );
        // And the hash it installed describes what is actually on disk.
        assert_eq!(
            *guard.lt_hash(),
            guard.recompute_lt_hash().expect("rescan"),
            "the installed hash matches a rescan of the store"
        );
        // Readers see the newer value, which is only in RAM so far.
        for n in 0..300 {
            assert_eq!(guard.get(&key(n)).unwrap().unwrap().lamports, 300);
        }
        assert_eq!(guard.dirty_len(), 300, "and it is still waiting to settle");
    }

    // It goes out next time, and survives a reopen -- which is the only proof
    // that it reached the store rather than staying in RAM.
    store.write().unwrap().flush(3).unwrap();
    drop(Arc::try_unwrap(store).ok().expect("sole owner").into_inner());
    let reopened = StateStore::open(t.path(), small()).unwrap();
    assert_eq!(reopened.checkpoint().unwrap().map(|c| c.slot), Some(3));
    for n in 0..300 {
        assert_eq!(
            reopened.get_uncached(&key(n)).unwrap().unwrap().lamports,
            300,
            "next settle for {n}"
        );
    }
}

#[test]
fn an_account_reopened_during_a_settle_is_not_left_marked_absent() {
    use std::sync::{Arc, Barrier, RwLock};

    let t = TempStore::new("phases-reopen");
    let mut s = StateStore::open(t.path(), small()).unwrap();
    for n in 0..200 {
        s.put(record(n, 100)).unwrap();
    }
    s.flush(1).unwrap();
    // Close them all: this is the batch whose index entries become
    // negative-cache entries once the transaction commits.
    for n in 0..200 {
        s.put(record(n, 0)).unwrap();
    }

    let store = Arc::new(RwLock::new(s));
    let gate = Arc::new(Barrier::new(2));
    let (fs, fg) = (Arc::clone(&store), Arc::clone(&gate));

    let settle = std::thread::spawn(move || {
        let prepared = {
            let guard = fs.read().unwrap();
            guard.flush_prepare()
        };
        let guard = fs.read().unwrap();
        fg.wait();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let commit = guard.flush_write(&prepared, 2).unwrap();
        drop(guard);
        fs.write().unwrap().flush_install(commit)
    });

    // Create half of them again while the settle is committing their deletion.
    gate.wait();
    {
        let guard = store.read().unwrap();
        for n in 0..100 {
            guard.put(record(n, 777)).unwrap();
        }
    }
    let report = settle.join().unwrap();
    assert_eq!(report.deleted, 200, "every close reached MDBX");

    let guard = store.read().unwrap();
    // The reopened half must still read as live. Labelling their entries
    // absent -- which an unconditional `insert_absent` would have done -- makes
    // the index answer "no such account" for an account that exists.
    for n in 0..100 {
        let got = guard
            .get(&key(n))
            .unwrap()
            .unwrap_or_else(|| panic!("account {n} was reopened and must be live"));
        assert_eq!(got.lamports, 777, "reopened account {n}");
    }
    // The half that stayed closed reads as absent, from the negative cache.
    for n in 100..200 {
        assert!(
            guard.get(&key(n)).unwrap().is_none(),
            "account {n} stayed closed"
        );
    }
    drop(guard);

    // And the reopened half reaches the store at the next settle.
    store.write().unwrap().flush(3).unwrap();
    let guard = store.read().unwrap();
    for n in 0..100 {
        assert_eq!(
            guard.get_uncached(&key(n)).unwrap().unwrap().lamports,
            777,
            "reopened account {n} is durable"
        );
    }
}

#[test]
fn the_prefetch_says_what_it_did_and_the_deciles_add_up() {
    let t = TempStore::new("prefetch-report");
    let mut s = StateStore::open(
        t.path(),
        StoreConfig {
            active_accounts: 65_536,
            record_capacity: 131_072,
            ..Default::default()
        },
    )
    .unwrap();

    // Below MIN_BATCH: the prefetch declines, and says so rather than
    // reporting a successful run over nothing.
    for n in 0..100 {
        s.put(record(n, 10)).unwrap();
    }
    let prepared = s.flush_prepare();
    let commit = s.flush_write(&prepared, 1).unwrap();
    let tm = *commit.timing();
    assert_eq!(tm.prefetch.keys, 0, "declined, so no keys claimed");
    assert_eq!(tm.prefetch.readers_ok, 0);
    assert_eq!(tm.prefetch.readers_failed, 0, "declining is not failing");
    assert_eq!(
        tm.decile_records.iter().map(|n| *n as usize).sum::<usize>(),
        100,
        "every record is counted in exactly one decile"
    );
    s.flush_install(commit);

    // Above MIN_BATCH: it runs, and every thread must get a reader. A
    // non-zero readers_failed here is the silent no-op this reports.
    for n in 0..10_000 {
        s.put(record(n, 20 + n)).unwrap();
    }
    let prepared = s.flush_prepare();
    assert!(prepared.len() >= 8_192, "big enough to trigger the prefetch");
    let commit = s.flush_write(&prepared, 2).unwrap();
    let tm = *commit.timing();
    assert_eq!(
        tm.prefetch.readers_failed, 0,
        "a failed reader means that share of the pre-images was never warmed, \
         and it used to say nothing at all"
    );
    assert_eq!(
        tm.prefetch.readers_ok, 8,
        "every window reader opened a transaction"
    );
    // Not `== prepared.len()`: the readers follow the write cursor and skip
    // whatever it has already passed, so the count is how many they actually
    // warmed in front of it, which is the number worth reporting.
    assert!(
        tm.prefetch.keys > 0,
        "the readers warmed something ahead of the cursor"
    );
    assert!(
        tm.prefetch.keys <= prepared.len(),
        "and never claim more than the batch holds"
    );
    assert_eq!(
        tm.decile_records.iter().map(|n| *n as usize).sum::<usize>(),
        prepared.len(),
        "the deciles partition the batch"
    );
    // The slope is the measurement this exists for; here it only has to be
    // readable, since a temp store is entirely in cache.
    let per = tm.decile_us_per_record();
    assert!(per.iter().all(|v| v.is_finite()));
    let report = s.flush_install(commit);
    assert_eq!(report.written, 10_000);
}

#[test]
fn a_windowed_flush_commits_exactly_what_a_small_one_would() {
    // The window readers race the write cursor by design: eight threads issue
    // `get` on keys the writer is about to read, while the writer holds an open
    // write transaction. That is the whole mechanism, and the thing to prove is
    // that it changes nothing about the result -- same records, same lattice
    // hash, same checkpoint as a batch small enough to take the serial path.
    let cfg = || StoreConfig {
        active_accounts: 131_072,
        record_capacity: 262_144,
        ..Default::default()
    };
    const N: u64 = 12_000; // comfortably over MIN_BATCH

    // Reference: the same writes, but flushed in chunks under MIN_BATCH so the
    // window readers never start.
    let tr = TempStore::new("window-ref");
    let mut r = StateStore::open(tr.path(), cfg()).unwrap();
    for chunk in 0..4 {
        for n in (chunk * 3_000)..((chunk + 1) * 3_000) {
            r.put(record(n, 1_000 + n)).unwrap();
        }
        r.flush(10 + chunk).unwrap();
    }
    // Close a tenth of them, again in small flushes.
    for chunk in 0..4 {
        for n in (chunk * 300)..((chunk + 1) * 300) {
            r.put(record(n, 0)).unwrap();
        }
        r.flush(20 + chunk).unwrap();
    }

    // Subject: every write in one batch, so the window path runs.
    let tw = TempStore::new("window-sub");
    let mut w = StateStore::open(tw.path(), cfg()).unwrap();
    for n in 0..N {
        w.put(record(n, 1_000 + n)).unwrap();
    }
    let prepared = w.flush_prepare();
    assert!(prepared.len() >= 8_192, "big enough for the window readers");
    let commit = w.flush_write(&prepared, 13).unwrap();
    assert_eq!(
        commit.timing().prefetch.readers_ok, 8,
        "the window readers ran, so this test exercised the path it is for"
    );
    w.flush_install(commit);
    for n in 0..1_200 {
        w.put(record(n, 0)).unwrap();
    }
    w.flush(23).unwrap();

    // Same state, computed two different ways.
    assert_eq!(
        *w.lt_hash(),
        *r.lt_hash(),
        "the windowed flush committed the same state as the serial one"
    );
    assert_eq!(
        *w.lt_hash(),
        w.recompute_lt_hash().expect("rescan"),
        "and the hash it installed matches a rescan of the store"
    );
    for n in 0..N {
        assert_eq!(
            w.get_uncached(&key(n)).unwrap(),
            r.get_uncached(&key(n)).unwrap(),
            "account {n}"
        );
    }
    assert_eq!(
        w.checkpoint().unwrap().map(|c| c.slot),
        Some(23),
        "and the checkpoint is where the last flush put it"
    );
}

#[test]
fn a_carried_pre_image_gives_the_same_hash_as_reading_it_back() {
    // The settle needs the previous value of every dirty record. It used to
    // read each one out of MDBX; `put` now carries it forward. If the carried
    // value were ever wrong -- the wrong record, a stale one, or an absent
    // marker for something that exists -- the incrementally maintained lattice
    // hash would silently diverge from the state on disk. `recompute_lt_hash`
    // rescans the store and is the only check that catches that.
    let t = TempStore::new("pre-image");
    let mut s = StateStore::open(t.path(), small()).unwrap();

    // First flush: nothing was resident beforehand, so every pre-image is
    // Unknown and the settle reads. This is the old behaviour, measured.
    for n in 0..300 {
        s.put(record(n, 1_000 + n)).unwrap();
    }
    let prepared = s.flush_prepare();
    let commit = s.flush_write(&prepared, 1).unwrap();
    let first = *commit.timing();
    s.flush_install(commit);
    assert_eq!(first.pre_image_hits, 0, "a cold store knows no pre-images");
    assert_eq!(first.pre_image_reads, 300, "so it reads all of them");
    assert_eq!(*s.lt_hash(), s.recompute_lt_hash().expect("rescan"));

    // Second flush: every key is resident and clean, so every pre-image is
    // carried and the settle reads nothing.
    for n in 0..300 {
        s.put(record(n, 2_000 + n)).unwrap();
    }
    let prepared = s.flush_prepare();
    let commit = s.flush_write(&prepared, 2).unwrap();
    let second = *commit.timing();
    s.flush_install(commit);
    assert_eq!(second.pre_image_reads, 0, "nothing had to be read back");
    assert_eq!(second.pre_image_hits, 300, "all of it was carried");
    assert_eq!(
        *s.lt_hash(),
        s.recompute_lt_hash().expect("rescan"),
        "the carried pre-images produced the same hash as the store holds"
    );

    // Rewritten several times within one cycle: the chain must collapse to the
    // disk value, not to the previous RAM value, or the delta double-counts.
    for pass in 0..4 {
        for n in 0..300 {
            s.put(record(n, 3_000 + n + pass * 10_000)).unwrap();
        }
    }
    let prepared = s.flush_prepare();
    assert_eq!(prepared.len(), 300, "deduplicated to one record per key");
    let commit = s.flush_write(&prepared, 3).unwrap();
    let third = *commit.timing();
    s.flush_install(commit);
    assert_eq!(third.pre_image_reads, 0, "the chain kept the disk value");
    assert_eq!(
        *s.lt_hash(),
        s.recompute_lt_hash().expect("rescan"),
        "four writes in one cycle still hash to one delta from disk"
    );

    // Closed, then created again, which is the case the negative cache and the
    // Absent pre-image both have to get right.
    for n in 0..150 {
        s.put(record(n, 0)).unwrap();
    }
    s.flush(4).unwrap();
    assert_eq!(*s.lt_hash(), s.recompute_lt_hash().expect("rescan"));
    for n in 0..150 {
        s.put(record(n, 7_777)).unwrap();
    }
    let prepared = s.flush_prepare();
    let commit = s.flush_write(&prepared, 5).unwrap();
    let fourth = *commit.timing();
    s.flush_install(commit);
    assert_eq!(
        fourth.pre_image_reads, 0,
        "an account known absent needs no read either"
    );
    assert_eq!(
        *s.lt_hash(),
        s.recompute_lt_hash().expect("rescan"),
        "re-creating a closed account hashes correctly from the Absent marker"
    );
    for n in 0..150 {
        assert_eq!(s.get_uncached(&key(n)).unwrap().unwrap().lamports, 7_777);
    }
}

// ---------------------------------------------------------------------------
// The settle runs for minutes while replay keeps writing
// ---------------------------------------------------------------------------

#[test]
fn a_write_during_a_flush_is_not_committed_under_that_flush_s_checkpoint() {
    // `flush_write` holds only a read guard and ran for 217 s on the node,
    // while replay kept writing. The batch holds arena *slots* rather than
    // values, so whether this is sound rests entirely on a retired slot
    // staying readable: `put` inserts the new value at a fresh slot and only
    // `retire`s the old one, and `reclaim` takes `&mut self` so it cannot run
    // while the write phase holds `&self`.
    //
    // That invariant spans three files and is load-bearing for the store's
    // bootability -- a settle that committed a later value under this
    // checkpoint would leave an authoritative store that cannot be booted at
    // all. It was briefly believed to be broken, which is why these tests
    // exist; they passed unmodified, which is what disproved it. See
    // `docs/the-settle-commits-content-above-its-checkpoint-label.md`.
    let dir = TempStore::new("midflush-write");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    // V0, settled, so the pre-images below come from a real disk value.
    for n in 0..50u64 {
        store.put(record(n, 1_000 + n)).expect("put");
    }
    store.flush(10).expect("flush");

    // V2: what slot 20 is being settled for.
    for n in 0..50u64 {
        store.put(record(n, 2_000 + n)).expect("put");
    }

    // The settle starts. This is where the batch is taken, and where
    // `take_dirty` clears every dirty mark -- so from here every one of these
    // records looks clean to `put`.
    let prepared = store.flush_prepare();
    assert_eq!(prepared.len(), 50, "all fifty are in this batch");

    // V3 lands while the write phase is still running. In production this is
    // replay on another thread under the same read guard; doing it on one
    // thread makes the same interleaving deterministic rather than hoping a
    // sleep lands in the window.
    for n in 0..50u64 {
        store.put(record(n, 3_000 + n)).expect("put during the flush");
    }

    let commit = store.flush_write(&prepared, 20).expect("write");
    store.flush_install(commit);

    // What slot 20 committed must be V2. Scanned from MDBX, not read through
    // the RAM tier, which still holds V3 and would answer for it.
    let info = store
        .scan_for_bootstrap(&[])
        .expect("scan what is on disk");
    let expected: u64 = (0..50u64).map(|n| 2_000 + n).sum();
    assert_eq!(
        info.capitalization, expected,
        "the store committed values from after its own checkpoint -- the \
         capitalization mismatch that makes it unbootable"
    );
    assert_eq!(info.live_accounts, 50);

    // And the hash has to describe those same records. This is the half that
    // never announces itself: a mid-flush `put` saw a clean entry, took the
    // uncommitted value as its pre-image, and the lattice delta was computed
    // from the wrong baseline. Nothing logs it and no bank hash mismatches.
    let scanned = store.recompute_lt_hash().expect("rescan");
    assert_eq!(
        *store.lt_hash(),
        scanned,
        "the committed hash does not describe the committed records"
    );
    assert_eq!(
        store.checkpoint().unwrap().map(|c| c.slot),
        Some(20),
        "and it is still slot 20 that was claimed"
    );
}

#[test]
fn a_write_during_a_flush_is_settled_by_the_next_flush_not_lost() {
    // The other half: pinning the old value must not drop the new one. The
    // mid-flush write re-marks the entry dirty, so the following settle owes
    // it to disk.
    let dir = TempStore::new("midflush-next");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    for n in 0..50u64 {
        store.put(record(n, 1_000 + n)).expect("put");
    }
    store.flush(10).expect("flush");
    for n in 0..50u64 {
        store.put(record(n, 2_000 + n)).expect("put");
    }
    let prepared = store.flush_prepare();
    for n in 0..50u64 {
        store.put(record(n, 3_000 + n)).expect("put during the flush");
    }
    let commit = store.flush_write(&prepared, 20).expect("write");
    store.flush_install(commit);

    assert_eq!(
        store.dirty_len(),
        50,
        "the writes that landed during the flush are still owed to disk"
    );

    store.flush(30).expect("the next settle");
    let info = store.scan_for_bootstrap(&[]).expect("scan");
    let expected: u64 = (0..50u64).map(|n| 3_000 + n).sum();
    assert_eq!(
        info.capitalization, expected,
        "the next settle has to land the writes the previous one held back"
    );
    let scanned = store.recompute_lt_hash().expect("rescan");
    assert_eq!(
        *store.lt_hash(),
        scanned,
        "and the hash still has to describe what is stored"
    );
}

#[test]
fn a_mid_flush_close_and_recreate_still_commits_the_batch_s_value() {
    // The awkward corners of the same race, because the write path treats
    // zero-lamport records as deletions and takes a different branch for
    // them: closing during a flush, and creating during a flush.
    let dir = TempStore::new("midflush-close");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    for n in 0..30u64 {
        store.put(record(n, 1_000 + n)).expect("put");
    }
    store.flush(10).expect("flush");

    // 0..10 are being closed by this settle; 10..20 updated; 20..30 untouched.
    for n in 0..10u64 {
        store.put(record(n, 0)).expect("close");
    }
    for n in 10..20u64 {
        store.put(record(n, 2_000 + n)).expect("update");
    }
    let prepared = store.flush_prepare();
    assert_eq!(prepared.len(), 20);

    // Mid-flush: the closed ones come back to life, the updated ones move
    // again.
    for n in 0..10u64 {
        store.put(record(n, 9_000 + n)).expect("recreate during the flush");
    }
    for n in 10..20u64 {
        store.put(record(n, 3_000 + n)).expect("update during the flush");
    }

    let commit = store.flush_write(&prepared, 20).expect("write");
    store.flush_install(commit);

    let info = store.scan_for_bootstrap(&[]).expect("scan");
    // 0..10 closed, 10..20 at V2, 20..30 still at V0.
    let expected: u64 = (10..20u64).map(|n| 2_000 + n).sum::<u64>()
        + (20..30u64).map(|n| 1_000 + n).sum::<u64>();
    assert_eq!(
        info.capitalization, expected,
        "the batch's values, including the deletions it was taken for"
    );
    assert_eq!(info.live_accounts, 20, "the ten closed accounts are gone");
    let scanned = store.recompute_lt_hash().expect("rescan");
    assert_eq!(
        *store.lt_hash(),
        scanned,
        "deletion is where the subtractive hash is easiest to get wrong"
    );

    // And the recreations are still owed, then land.
    store.flush(30).expect("the next settle");
    let info = store.scan_for_bootstrap(&[]).expect("scan");
    let expected: u64 = (0..10u64).map(|n| 9_000 + n).sum::<u64>()
        + (10..20u64).map(|n| 3_000 + n).sum::<u64>()
        + (20..30u64).map(|n| 1_000 + n).sum::<u64>();
    assert_eq!(info.capitalization, expected);
    assert_eq!(info.live_accounts, 30, "all ten came back");
    let scanned = store.recompute_lt_hash().expect("rescan");
    assert_eq!(*store.lt_hash(), scanned);
}

#[test]
fn a_settle_labelled_with_an_older_slot_is_refused_not_committed() {
    // The checkpoint label and the committed content are decoupled.
    // `settle_through(X)` passes X to `flush_write` as the checkpoint, where X
    // is the bank slot of the snapshot request that asked for the settle, while
    // `flush_prepare` takes the *whole* dirty set -- every write applied since
    // the last settle, including those for slots above X. Replay keeps rooting
    // slots into the store between the request being created and the flush
    // starting, so the batch routinely reaches past the label.
    //
    // A collapsed view keyed by pubkey holds only the newest value per key, so
    // once a write above X has been applied the store *cannot* produce a
    // consistent image of slot X at all. The commit is therefore labelled with
    // a slot its contents do not describe, and in authoritative mode that pair
    // is unbootable -- the exact failure the write path's own comment warns
    // about ("running ahead is not recoverable -- it has to not happen") and
    // the one the node hit on 2026-12-04 with the checkpoint at 477172097 and
    // last_slot at 477172740.
    let dir = TempStore::new("stale-label");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    // Writes that belong to slot 10, the slot a bank snapshot will exist for.
    for n in 0..20u64 {
        let mut r = record(n, 1_000 + n);
        r.slot = 10;
        store.put(r).expect("put at slot 10");
    }
    // Replay carries on and roots slot 20 before the settle starts. These are
    // applied to the arena immediately and join the same dirty set.
    for n in 20..40u64 {
        let mut r = record(n, 5_000 + n);
        r.slot = 20;
        store.put(r).expect("put at slot 20");
    }

    // The settle a snapshot request for bank slot 10 produces. The batch
    // reaches slot 20, so committing it under slot 10 would leave the store
    // holding state from after the slot it claims.
    let err = store.flush(10).expect_err("must refuse, not commit");
    match err {
        StoreError::BatchAboveCheckpoint {
            checkpoint,
            batch_reaches,
        } => {
            assert_eq!(checkpoint, 10);
            assert_eq!(batch_reaches, 20);
        }
        other => panic!("refused for the wrong reason: {other}"),
    }

    // Nothing was committed, so the store is still bootable at whatever it
    // held before -- here, nothing.
    assert_eq!(
        store.checkpoint().unwrap(),
        None,
        "a refused settle must not move the checkpoint"
    );
    let info = store.scan_for_bootstrap(&[]).expect("scan");
    assert_eq!(info.capitalization, 0, "and must not write records either");

    // And the writes are not lost: the marks were restored, so the settle the
    // caller asks for next picks all of them up.
    assert_eq!(
        store.dirty_len(),
        40,
        "refusing has to restore the dirty marks or the writes are dropped"
    );
    let report = store.flush(20).expect("settling at the slot it reaches");
    assert_eq!(report.checkpoint_slot, 20);
    let info = store.scan_for_bootstrap(&[]).expect("scan");
    let both: u64 =
        (0..20u64).map(|n| 1_000 + n).sum::<u64>() + (20..40u64).map(|n| 5_000 + n).sum::<u64>();
    assert_eq!(
        info.capitalization, both,
        "all forty land once the label matches the content"
    );
}

#[test]
fn a_held_cut_survives_a_reclaim_that_frees_its_arena_slots() {
    // The property that makes a cut holdable. A cut taken and written in one
    // go can point at arena slots, because `reclaim` needs `&mut self` and so
    // cannot run while the write phase holds `&self`. A cut held until a bank
    // snapshot is written for its slot has no such protection: the
    // `settle_budget` escape hatch reaches `flush_through` straight from the
    // write path, and `flush_install` plus the eviction after it both reclaim.
    //
    // So the cut owns copies. Here the records are rewritten and a full
    // flush/install cycle -- which reclaims -- runs underneath the held cut
    // before it is finally written.
    let dir = TempStore::new("held-cut-reclaim");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    for n in 0..30u64 {
        let mut r = record(n, 1_000 + n);
        r.slot = 10;
        store.put(r).expect("put at slot 10");
    }

    // The cut for slot 10, taken at the boundary and held.
    let held = store.flush_prepare();
    assert_eq!(held.cut_at(), Some(10), "the cut ends at slot 10");
    assert_eq!(held.len(), 30);

    // Replay carries on, rewriting every one of those accounts, and a settle
    // for the newer slot lands in between -- installing, reclaiming, and
    // freeing the arena slots the held cut was taken from.
    for n in 0..30u64 {
        let mut r = record(n, 7_000 + n);
        r.slot = 20;
        store.put(r).expect("put at slot 20");
    }
    let interposed = store.flush_prepare();
    let commit = store
        .flush_write(&interposed, 20)
        .expect("the interposed settle commits");
    store.flush_install(commit);
    let _ = store.maintain();

    // Now write the held cut. It must still describe slot 10.
    let commit = store
        .flush_write(&held, 10)
        .expect("a held cut must still be writable");
    store.flush_install(commit);

    let only_slot_10: u64 = (0..30u64).map(|n| 1_000 + n).sum();
    let info = store.scan_for_bootstrap(&[]).expect("scan");
    assert_eq!(
        info.capitalization, only_slot_10,
        "the held cut wrote values that had been freed from the arena"
    );
    assert_eq!(info.live_accounts, 30);
}

#[test]
fn discarding_a_cut_gives_its_writes_back() {
    // If the snapshot a cut is waiting for never arrives, the cut has to be
    // handed back. Dropping the FlushBatch alone would leave every record in
    // it clean and unwritten -- a silent loss of exactly the writes the cut
    // was taken to protect, because `flush_prepare` already cleared the marks.
    let dir = TempStore::new("discard-cut");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    for n in 0..25u64 {
        let mut r = record(n, 2_000 + n);
        r.slot = 10;
        store.put(r).expect("put");
    }
    let cut = store.flush_prepare();
    assert_eq!(store.dirty_len(), 0, "preparing clears the marks");

    assert_eq!(store.flush_discard(cut), 25, "every mark comes back");
    assert_eq!(store.dirty_len(), 25);

    // And the next settle writes them, so nothing was lost.
    let report = store.flush(10).expect("flush");
    assert_eq!(report.written, 25);
    let info = store.scan_for_bootstrap(&[]).expect("scan");
    assert_eq!(
        info.capitalization,
        (0..25u64).map(|n| 2_000 + n).sum::<u64>()
    );
}

#[test]
fn a_batch_reaching_below_its_checkpoint_is_allowed_on_purpose() {
    // The guard in `flush_write` is deliberately one-sided, and this records
    // why so nobody "completes" it later.
    //
    // A batch reaching ABOVE the checkpoint is always wrong: the store would
    // hold state from after the slot it claims, and a collapsed view cannot be
    // rolled back to meet a bank.
    //
    // A batch reaching BELOW it is legitimate. It means the slots between the
    // batch's newest write and the checkpoint wrote no accounts, which is
    // ordinary -- and the store cannot tell that case apart from "those writes
    // have not arrived yet", because nothing here knows what the seam was
    // handed. Refusing it would refuse most honest settles.
    //
    // The other half of that check therefore lives in the seam, which does
    // know: `settle_through` refuses when no boundary cut was taken AND
    // `last_slot` is below the label.
    let dir = TempStore::new("reaches-below");
    let mut store = StateStore::open(dir.path(), small()).expect("opens");

    for n in 0..20u64 {
        let mut r = record(n, 1_000 + n);
        r.slot = 10;
        store.put(r).expect("put at slot 10");
    }

    let prepared = store.flush_prepare();
    assert_eq!(prepared.reaches(), Some(10), "nothing newer than slot 10");

    // Settling that batch under a much later checkpoint is accepted.
    let commit = store
        .flush_write(&prepared, 5_000)
        .expect("a batch below its checkpoint is not refused");
    store.flush_install(commit);

    assert_eq!(store.checkpoint().unwrap().map(|c| c.slot), Some(5_000));
    let info = store.scan_for_bootstrap(&[]).expect("scan");
    assert_eq!(
        info.capitalization,
        (0..20u64).map(|n| 1_000 + n).sum::<u64>(),
        "and it commits exactly what it held"
    );
}

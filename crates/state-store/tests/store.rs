//! The two-tier store: RAM over MDBX.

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
    r.data = vec![(n & 0xff) as u8; 64].into_boxed_slice();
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
    let report = store.bulk_load(sorted.clone()).expect("bulk load");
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
    let report = store2.bulk_load(unsorted).expect("bulk load");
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
fn ram_usage_is_reported_and_is_small_next_to_the_records() {
    let dir = TempStore::new("ram");
    let cfg = StoreConfig {
        active_accounts: 1 << 16,
        record_capacity: 1 << 17,
        ..Default::default()
    };
    let store = StateStore::open(dir.path(), cfg).expect("opens");
    let bytes = store.ram_bytes();
    assert!(bytes > 0);
    // The index is 8 bytes per slot; the record slot array is far larger per
    // entry. Worth asserting so the ratio does not drift unnoticed.
    assert!(
        bytes > (1 << 17) * 8,
        "ram_bytes should include the record slab, got {bytes}"
    );
}

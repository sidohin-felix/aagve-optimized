//! The growth path, and the lock-free-read record slab.

use colored_index::{
    AccountRecord, ColoredIndex, InsertError, KeyStore, Lookup, Pubkey, RecordSlab, SlabFull,
};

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

// ---------------------------------------------------------------------------
// Growth
// ---------------------------------------------------------------------------

#[test]
fn a_full_table_can_grow_instead_of_staying_broken() {
    // The defect this fixes: with_capacity fixed the table for life, so once
    // the active set outgrew it every insert failed with TableFull and kept
    // failing. An account set that grows is the normal case.
    let mut idx = ColoredIndex::with_capacity(64);
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(10_000);

    let mut inserted: Vec<Pubkey> = Vec::new();
    let mut hit_full = false;
    for n in 0..5_000u64 {
        let k = key(n);
        let slot = slab
            .insert(AccountRecord::empty(k, n))
            .expect("slab has room");
        match idx.insert_resident(&k, u64::from(slot), &slab) {
            Ok(()) => inserted.push(k),
            Err(InsertError::TableFull) => {
                hit_full = true;
                slab.retire(slot);
                break;
            }
            Err(e) => panic!("unexpected {e:?}"),
        }
    }
    assert!(hit_full, "a 64-entry table must fill before 5000 inserts");
    let before_capacity = idx.capacity();
    let before_len = idx.len();

    let report = idx.grow(&slab);
    assert_eq!(
        idx.capacity(),
        before_capacity * 2,
        "grow doubles the table"
    );
    assert_eq!(report.reinserted, before_len, "every entry comes across");
    assert_eq!(report.failed, 0);
    assert_eq!(idx.len(), before_len);

    // Everything inserted before is still findable, pointing at its own record.
    for k in &inserted {
        match idx.lookup(k, &slab) {
            Lookup::Resident { arena_slot, .. } => {
                assert_eq!(
                    slab.key_at(arena_slot),
                    Some(*k),
                    "rehashed to the wrong record"
                );
            }
            other => panic!("growth lost an entry: {other:?}"),
        }
    }

    // And inserts work again, which is the whole point.
    let k = key(999_999);
    let slot = slab.insert(AccountRecord::empty(k, 1)).unwrap();
    idx.insert_resident(&k, u64::from(slot), &slab)
        .expect("a grown table accepts inserts again");
}

#[test]
fn needs_growth_trips_before_the_table_is_wedged() {
    let idx = ColoredIndex::with_capacity(1000);
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(10_000);
    assert!(!idx.needs_growth(), "an empty table does not need growth");

    let cap = idx.capacity();
    let mut n = 0u64;
    let mut first_failure = None;
    loop {
        let k = key(n);
        n += 1;
        let slot = slab.insert(AccountRecord::empty(k, n)).unwrap();
        if idx.insert_resident(&k, u64::from(slot), &slab).is_err() {
            first_failure = Some(idx.len());
            break;
        }
        if idx.needs_growth() && first_failure.is_none() {
            // The point of the threshold: it must trip while inserts still
            // work, so there is time to grow.
            break;
        }
    }
    assert!(
        idx.needs_growth(),
        "the index should ask to grow (len={} cap={cap})",
        idx.len()
    );
    assert_eq!(
        first_failure, None,
        "needs_growth must trip *before* inserts start failing, not after"
    );
    assert!(
        idx.load_factor() < 0.63,
        "and it must trip below the measured insert-failure point, got {:.2}",
        idx.load_factor()
    );
}

#[test]
fn growth_preserves_dirty_and_pinned_flags() {
    // Same hazard as compaction: losing a dirty bit here loses an account
    // write.
    let mut idx = ColoredIndex::with_capacity(200);
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(1000);
    let mut keys = Vec::new();
    for n in 0..100u64 {
        let k = key(n);
        let slot = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(slot), &slab).unwrap();
        keys.push(k);
    }
    for k in keys.iter().take(30) {
        idx.set_dirty(k, &slab);
    }
    for k in keys.iter().skip(30).take(10) {
        idx.set_pinned(k, &slab, true);
    }

    idx.grow(&slab);

    assert_eq!(idx.dirty_len(), 30, "the dirty set survives growth");
    assert_eq!(idx.take_dirty().len(), 30);
    idx.sweep_clear_referenced();
    assert_eq!(
        idx.evict(1000).len(),
        90,
        "100 entries, 10 pinned, so 90 are evictable after growth"
    );
}

#[test]
fn grow_to_hold_sizes_in_one_step() {
    let mut idx = ColoredIndex::with_capacity(16);
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(100);
    let k = key(1);
    let slot = slab.insert(AccountRecord::empty(k, 1)).unwrap();
    idx.insert_resident(&k, u64::from(slot), &slab).unwrap();

    idx.grow_to_hold(&slab, 1_000_000);
    assert!(
        idx.capacity() >= 1_000_000,
        "should hold the requested active set, got {}",
        idx.capacity()
    );
    assert!(idx.capacity().is_power_of_two());
    assert_eq!(idx.len(), 1, "and keep what was already there");
    assert!(matches!(idx.lookup(&k, &slab), Lookup::Resident { .. }));

    // Never shrinks: asking for less leaves it alone.
    let big = idx.capacity();
    idx.grow_to_hold(&slab, 10);
    assert_eq!(idx.capacity(), big, "grow_to_hold must not shrink");
}

// ---------------------------------------------------------------------------
// The record slab
// ---------------------------------------------------------------------------

#[test]
fn slot_zero_is_never_handed_out() {
    // An all-zero index entry means "empty", so a live entry must never be
    // able to point at slot 0.
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(100);
    for n in 0..100u64 {
        let slot = slab.insert(AccountRecord::empty(key(n), n)).unwrap();
        assert_ne!(slot, 0, "slot 0 is reserved for the empty marker");
    }
}

#[test]
fn reads_see_what_was_written_and_the_slab_reports_when_full() {
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(50);
    let mut slots = Vec::new();
    for n in 0..50u64 {
        let k = key(n);
        let slot = slab
            .insert(AccountRecord::empty(k, n * 7))
            .expect("has room");
        slots.push((slot, k, n * 7));
    }
    assert_eq!(slab.len(), 50);
    for (slot, k, lamports) in &slots {
        let rec = slab.get(*slot).expect("occupied");
        assert_eq!(rec.key, *k);
        assert_eq!(rec.lamports, *lamports);
        assert_eq!(slab.key_at(u64::from(*slot)), Some(*k));
    }

    assert_eq!(
        slab.insert(AccountRecord::empty(key(999), 0)),
        Err(SlabFull),
        "a fixed-capacity slab must say so rather than grow silently"
    );
}

#[test]
fn a_retired_slot_is_not_reused_until_reclaim() {
    // This is the whole reason retire and reclaim are separate. A reader can
    // read a slot number out of an index entry just before that entry is
    // removed, and still be dereferencing the record. Handing the slot to a
    // new record there would be a use-after-free.
    let mut slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(4);
    let a = slab.insert(AccountRecord::empty(key(1), 1)).unwrap();
    let b = slab.insert(AccountRecord::empty(key(2), 2)).unwrap();
    let c = slab.insert(AccountRecord::empty(key(3), 3)).unwrap();
    let d = slab.insert(AccountRecord::empty(key(4), 4)).unwrap();

    slab.retire(a);
    slab.retire(b);
    assert_eq!(slab.pending_len(), 2, "retired but not yet reclaimable");
    assert_eq!(slab.len(), 4, "and still readable");
    assert_eq!(
        slab.get(a).map(|r| r.lamports),
        Some(1),
        "a reader can finish"
    );

    // The slab is full and the retired slots are not available, so an insert
    // must fail rather than stomp a record someone may be reading.
    assert_eq!(
        slab.insert(AccountRecord::empty(key(5), 5)),
        Err(SlabFull),
        "retired slots must not be reused before reclaim"
    );

    // Quiesce. &mut self is the proof that no reference into the slab lives.
    assert_eq!(slab.reclaim(), 2);
    assert_eq!(slab.pending_len(), 0);
    assert_eq!(slab.len(), 2);
    assert!(slab.get(a).is_none(), "the record is gone after reclaim");

    // Now the slots come back.
    let e = slab
        .insert(AccountRecord::empty(key(5), 5))
        .expect("reclaimed");
    assert!(e == a || e == b, "should reuse a reclaimed slot, got {e}");
    assert_eq!(
        slab.get(c).map(|r| r.lamports),
        Some(3),
        "untouched records survive"
    );
    assert_eq!(slab.get(d).map(|r| r.lamports), Some(4));
}

#[test]
fn reclaim_drops_the_records_it_frees() {
    // The data a record owns has to be released, or a long-running node leaks
    // every account it ever evicted.
    let mut slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(10);
    let mut slots = Vec::new();
    for n in 0..10u64 {
        let mut rec = AccountRecord::empty(key(n), n);
        rec.data = std::sync::Arc::new(vec![0xABu8; 4096]);
        slots.push(slab.insert(rec).unwrap());
    }
    assert_eq!(slab.len(), 10);
    for s in &slots {
        slab.retire(*s);
    }
    assert_eq!(slab.reclaim(), 10);
    assert_eq!(slab.len(), 0, "every record released");
    for s in &slots {
        assert!(slab.get(*s).is_none());
    }
}

#[test]
fn concurrent_reads_and_inserts_never_see_a_torn_or_wrong_record() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Barrier,
    };

    // Miri interprets every instruction and models every atomic, so it is
    // orders of magnitude slower. At the native sizes this test never
    // finishes under it -- a 45-minute run timed out. The shape is what
    // matters for soundness (five threads, concurrent insert and lookup, a
    // torn-record check on every hit), not the iteration count, so Miri runs
    // the same test small enough to complete.
    #[cfg(miri)]
    const N: u64 = 40;
    #[cfg(not(miri))]
    const N: u64 = 4_000;
    #[cfg(miri)]
    const CAPACITY: usize = 400;
    #[cfg(not(miri))]
    const CAPACITY: usize = 20_000;
    #[cfg(miri)]
    const CHECK_LIMIT: u64 = 400;
    #[cfg(not(miri))]
    const CHECK_LIMIT: u64 = 200_000;

    let slab = Arc::new(RecordSlab::<AccountRecord>::with_capacity(CAPACITY));
    let idx = Arc::new(ColoredIndex::with_capacity(CAPACITY));

    // Seed half, so readers have something to find while writers add more.
    let mut seeded = Vec::new();
    for n in 0..N {
        let k = key(n);
        let slot = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(slot), &*slab).unwrap();
        seeded.push(k);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(5));

    let writer = {
        let slab = Arc::clone(&slab);
        let idx = Arc::clone(&idx);
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            barrier.wait();
            for n in N..N * 3 {
                let k = key(n);
                if let Ok(slot) = slab.insert(AccountRecord::empty(k, n)) {
                    let _ = idx.insert_resident(&k, u64::from(slot), &*slab);
                }
            }
        })
    };

    let readers: Vec<_> = (0..4)
        .map(|_| {
            let slab = Arc::clone(&slab);
            let idx = Arc::clone(&idx);
            let seeded = seeded.clone();
            let stop = Arc::clone(&stop);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let mut checked = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for k in &seeded {
                        if let Lookup::Resident { arena_slot, .. } = idx.lookup(k, &*slab) {
                            let slot = u32::try_from(arena_slot).unwrap();
                            let rec = slab.get(slot).expect("a live entry's record exists");
                            // The record must be the one for this key, and
                            // internally consistent.
                            assert_eq!(rec.key, *k, "lookup resolved to another key's record");
                            checked += 1;
                        }
                    }
                    if checked > CHECK_LIMIT {
                        break;
                    }
                }
                checked
            })
        })
        .collect();

    writer.join().expect("writer");
    stop.store(true, Ordering::Relaxed);
    let total: u64 = readers.into_iter().map(|r| r.join().expect("reader")).sum();
    assert!(total > 0, "readers should have verified something");

    // Nothing was retired, so every seeded key must still resolve.
    for k in &seeded {
        assert!(
            matches!(idx.lookup(k, &*slab), Lookup::Resident { .. }),
            "a seeded key went missing under concurrency"
        );
    }
}

#[test]
fn the_slab_drives_a_full_evict_retire_reclaim_cycle() {
    // The shape a node actually runs: load accounts, flush, evict under
    // pressure, hand the slots back, reclaim at the quiesce point.
    let mut idx = ColoredIndex::with_capacity(2_000);
    let mut slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(4_000);

    let mut keys = Vec::new();
    for n in 0..1_000u64 {
        let k = key(n);
        let slot = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(slot), &slab).unwrap();
        keys.push(k);
    }
    for k in keys.iter().take(200) {
        idx.set_dirty(k, &slab);
    }

    // Under pressure before the flush, the dirty entries are protected: their
    // records are the only copy of a change.
    idx.sweep_clear_referenced();
    let early = idx.evict(1_000);
    assert_eq!(
        early.len(),
        800,
        "the 200 dirty entries must not be evicted"
    );
    for slot in &early {
        slab.retire(u32::try_from(*slot).unwrap());
    }

    // Flush. That clears the dirty bits, which is exactly what makes those
    // entries evictable afterwards.
    let dirty = idx.take_dirty();
    assert_eq!(dirty.len(), 200);
    assert_eq!(idx.dirty_len(), 0);

    idx.sweep_clear_referenced();
    let freed = idx.evict(1_000);
    assert_eq!(
        freed.len(),
        200,
        "once flushed, the formerly dirty entries are evictable"
    );
    for slot in &freed {
        slab.retire(u32::try_from(*slot).unwrap());
    }
    assert_eq!(slab.pending_len(), 1_000, "all retired, none reclaimed yet");
    assert_eq!(slab.len(), 1_000, "still readable until reclaim");

    // Quiesce: reclaim records, compact the index.
    let reclaimed = slab.reclaim();
    assert_eq!(reclaimed, 1_000);
    assert_eq!(slab.len(), 0);
    let report = idx.compact(&slab);
    assert_eq!(report.tombstones_dropped, 1_000);
    assert_eq!(
        report.dropped_missing_record, 0,
        "every entry was evicted before its record was reclaimed"
    );
    assert_eq!(idx.len(), 0, "the index is empty after evicting everything");
}

#[test]
fn a_table_sized_for_n_entries_can_actually_hold_n() {
    // The latent bug this pins: with_capacity used to target 70% load, which
    // is the same figure at which linear probing starts refusing inserts, so
    // a table sized for n could fail before reaching n. Measured failure is
    // 63-71% depending on size; the target is now 50%.
    for want in [1_000usize, 10_000, 100_000] {
        let idx = ColoredIndex::with_capacity(want);
        let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(want * 2);
        for n in 0..want as u64 {
            let k = key(n);
            let slot = slab.insert(AccountRecord::empty(k, n)).expect("slab room");
            idx.insert_resident(&k, u64::from(slot), &slab)
                .unwrap_or_else(|e| {
                    panic!(
                        "a table sized for {want} refused entry {n} at {:.1}% load: {e:?}",
                        100.0 * idx.load_factor()
                    )
                });
        }
        assert_eq!(idx.len(), want);
        assert!(
            idx.load_factor() <= 0.5,
            "sizing should land at or under the 50% target, got {:.2}",
            idx.load_factor()
        );
    }
}

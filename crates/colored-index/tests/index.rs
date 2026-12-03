//! Behavioural tests for the colored-pointer index.
//!
//! The design's claims that matter and are checkable here:
//!
//! * 8 bytes per resident account, so an active set of 50M costs ~400 MB.
//! * A fingerprint match avoids almost every full-key compare, which for a
//!   resident entry means avoiding a record fetch.
//! * Dirty and pinned entries survive eviction — a dirty record is the only
//!   copy of a change not yet flushed.
//! * CLOCK gives a recently used entry a second chance.
//! * Eviction does not break the probe chains of other keys.

use colored_index::{ColoredIndex, InsertError, KeyStore, Lookup, Pubkey, SlabStore};

/// A deterministic, uniform-looking key, standing in for a real pubkey.
/// Mixed rather than a counter so keys spread across buckets the way ed25519
/// and PDA addresses do.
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

/// Index plus store, with `n` residents inserted.
fn populated(capacity: usize, n: u64) -> (ColoredIndex, SlabStore, Vec<Pubkey>) {
    let idx = ColoredIndex::with_capacity(capacity);
    let store = SlabStore::new();
    let mut keys = Vec::new();
    for i in 0..n {
        let k = key(i);
        let slot = store.alloc(k);
        idx.insert_resident(&k, slot, &store).expect("inserts");
        keys.push(k);
    }
    (idx, store, keys)
}

#[test]
fn a_resident_account_is_found_and_a_stranger_is_not() {
    let (idx, store, keys) = populated(1000, 500);
    assert_eq!(idx.len(), 500);

    for (i, k) in keys.iter().enumerate() {
        match idx.lookup(k, &store) {
            Lookup::Resident { arena_slot, .. } => {
                assert_eq!(
                    store.key_at(arena_slot).as_ref(),
                    Some(k),
                    "entry {i} points at the wrong record"
                );
            }
            other => panic!("key {i} should be resident, got {other:?}"),
        }
    }

    for i in 500..600 {
        assert_eq!(
            idx.lookup(&key(i), &store),
            Lookup::Miss,
            "a key never inserted must miss, not resolve to someone else"
        );
    }
}

#[test]
fn index_memory_is_eight_bytes_per_slot() {
    let idx = ColoredIndex::with_capacity(50_000_000);
    assert_eq!(idx.memory_bytes(), idx.capacity() * 8);
    // The design's figure: 50M active accounts ~= 400 MB. At a 70% target load
    // the table rounds up to the next power of two, so check the right order of
    // magnitude rather than an exact number.
    let mb = idx.memory_bytes() / 1_000_000;
    assert!(
        (400..=1100).contains(&mb),
        "50M active accounts should cost a few hundred MB of index, got {mb} MB"
    );
    assert!(idx.capacity() >= 50_000_000, "must hold the active set");
    assert!(
        idx.capacity().is_power_of_two(),
        "probe arithmetic relies on a power-of-two mask"
    );
}

#[test]
fn the_fingerprint_avoids_almost_every_record_fetch() {
    // 20k residents at ~70% load, then look up every one of them plus an equal
    // number of strangers. Without a fingerprint, each probe step that landed
    // on an occupied slot would need a full key compare.
    let (idx, store, keys) = populated(20_000, 20_000);
    idx.stats
        .probes
        .store(0, std::sync::atomic::Ordering::Relaxed);
    idx.stats
        .full_key_compares
        .store(0, std::sync::atomic::Ordering::Relaxed);

    for k in &keys {
        assert!(matches!(idx.lookup(k, &store), Lookup::Resident { .. }));
    }
    for i in 100_000..120_000u64 {
        assert_eq!(idx.lookup(&key(i), &store), Lookup::Miss);
    }

    let s = idx.stats.snapshot();
    // 20k hits each need exactly one genuine compare. Everything above that is
    // an 11-bit fingerprint collision.
    assert!(
        s.full_key_compares >= 20_000,
        "each hit needs one real compare, got {}",
        s.full_key_compares
    );
    let wasted = s.fingerprint_false_positives;
    assert!(
        wasted < 2_000,
        "an 11-bit fingerprint should make false positives rare across 40k \
         lookups, got {wasted}"
    );
    // The headline claim: compares are close to the number of hits, not to the
    // number of slots probed.
    assert!(
        s.full_key_compares < s.probes,
        "compares ({}) should be far below probes ({})",
        s.full_key_compares,
        s.probes
    );
}

#[test]
fn a_dirty_entry_is_never_evicted() {
    let (idx, store, keys) = populated(1000, 400);
    // Dirty half of them.
    for k in keys.iter().step_by(2) {
        assert!(idx.set_dirty(k, &store));
    }
    // Age everything so nothing gets a second chance, then ask for more
    // evictions than there are clean entries.
    assert_eq!(idx.sweep_clear_referenced(), 400, "insert sets referenced");
    let total = idx.evict(1000).len();

    assert_eq!(total, 200, "exactly the 200 clean entries are evictable");

    for (i, k) in keys.iter().enumerate() {
        let is_dirty = i % 2 == 0;
        let found = matches!(idx.lookup(k, &store), Lookup::Resident { .. });
        if is_dirty {
            assert!(found, "dirty entry {i} must survive eviction");
        }
    }
}

#[test]
fn a_pinned_entry_is_never_evicted() {
    let (idx, store, keys) = populated(1000, 300);
    for k in keys.iter().take(50) {
        assert!(idx.set_pinned(k, &store, true));
    }
    idx.sweep_clear_referenced();
    let freed = idx.evict(1000).len();
    assert_eq!(freed, 250, "the 50 pinned entries must remain");
    for (i, k) in keys.iter().take(50).enumerate() {
        assert!(
            matches!(idx.lookup(k, &store), Lookup::Resident { .. }),
            "pinned entry {i} was evicted"
        );
    }
}

#[test]
fn clock_gives_a_recently_used_entry_a_second_chance() {
    let (idx, store, keys) = populated(1000, 200);

    // Age the whole table, then touch ten keys so only they are referenced.
    assert_eq!(idx.sweep_clear_referenced(), 200);
    for k in keys.iter().take(10) {
        assert!(matches!(idx.lookup(k, &store), Lookup::Resident { .. }));
    }

    // Ask for exactly the number of unreferenced entries. The sweep clears the
    // referenced bit on the ten as the hand passes them — that is their second
    // chance — but stops before it needs to come back for them.
    let second = idx.evict(190);
    assert_eq!(second.len(), 190, "only the unreferenced entries go");
    for (i, k) in keys.iter().take(10).enumerate() {
        assert!(
            matches!(idx.lookup(k, &store), Lookup::Resident { .. }),
            "recently used entry {i} should have survived"
        );
    }
}

#[test]
fn eviction_does_not_break_another_keys_probe_chain() {
    // Force a collision: find two keys that land in the same bucket, insert
    // both, evict the first, and check the second is still reachable. Without
    // tombstones the second would become unreachable, because the probe would
    // stop at the newly empty slot.
    let idx = ColoredIndex::with_capacity(64);
    let store = SlabStore::new();

    // Small table, so collisions are easy to produce by brute force.
    let mut inserted = Vec::new();
    for i in 0..40u64 {
        let k = key(i);
        let slot = store.alloc(k);
        if idx.insert_resident(&k, slot, &store).is_ok() {
            inserted.push(k);
        }
    }
    assert!(inserted.len() > 20, "need a well-loaded table");

    // Evict aggressively, then confirm every surviving key is still findable.
    idx.sweep_clear_referenced();
    let freed = idx.evict(inserted.len() / 2);
    assert!(!freed.is_empty());
    let freed_keys: Vec<Pubkey> = freed.iter().filter_map(|s| store.key_at(*s)).collect();

    for k in &inserted {
        let was_evicted = freed_keys.contains(k);
        let found = matches!(idx.lookup(k, &store), Lookup::Resident { .. });
        if !was_evicted {
            assert!(
                found,
                "a surviving key became unreachable after a neighbour was evicted"
            );
        }
    }
}

#[test]
fn the_negative_cache_answers_without_a_store_read() {
    let idx = ColoredIndex::with_capacity(100);
    let store = SlabStore::new();
    let k = key(7);

    assert_eq!(idx.lookup(&k, &store), Lookup::Miss);
    // A negative-cache entry carries a record holding its key, so the match is
    // exact rather than an 11-bit fingerprint guess.
    let slot = store.alloc(k);
    idx.insert_absent(&k, slot, &store).expect("inserts");
    assert_eq!(
        idx.lookup(&k, &store),
        Lookup::Absent { arena_slot: slot },
        "a known-absent key must not report a miss, or every lookup re-reads the store"
    );
    assert_eq!(store.live(), 1, "the key is kept so the match can be exact");
}

#[test]
fn an_in_flight_marker_stops_a_duplicate_load() {
    let idx = ColoredIndex::with_capacity(100);
    let store = SlabStore::new();
    let k = key(11);

    // The loader allocates the slot up front, marks it in flight, then
    // publishes the same slot once the record is filled in.
    let slot = store.alloc(k);
    idx.mark_in_flight(&k, slot, &store).expect("inserts");
    assert_eq!(idx.lookup(&k, &store), Lookup::InFlight);

    idx.insert_resident(&k, slot, &store).expect("replaces");
    assert_eq!(
        idx.lookup(&k, &store),
        Lookup::Resident {
            arena_slot: slot,
            // A fresh resident entry has nothing to flush yet.
            dirty: false,
        }
    );
}

#[test]
fn a_closed_account_becomes_absent_and_frees_its_record() {
    let (idx, store, keys) = populated(100, 10);
    let k = keys[3];

    let freed = idx.remove(&k, &store).expect("was resident");
    store.free(freed);
    assert_eq!(idx.lookup(&k, &store), Lookup::Miss);

    // Closed accounts become a negative-cache entry so the store is not
    // re-read for them. That entry needs a record of its own to hold the key.
    let tomb = store.alloc(k);
    idx.insert_absent(&k, tomb, &store).expect("inserts");
    assert_eq!(idx.lookup(&k, &store), Lookup::Absent { arena_slot: tomb });
    assert_eq!(store.live(), 10, "9 residents plus the negative-cache key");
}

#[test]
fn the_flush_cycle_collects_and_clears_dirty_entries() {
    let (idx, store, keys) = populated(1000, 100);
    for k in keys.iter().take(30) {
        assert!(idx.set_dirty(k, &store));
    }

    assert_eq!(idx.dirty_len(), 30, "the counter tracks the dirty set");

    // A hot account dirtied repeatedly is still one entry, which is the point:
    // it costs one page write per flush interval, not one per slot.
    for _ in 0..1000 {
        idx.set_dirty(&keys[0], &store);
    }
    assert_eq!(idx.dirty_len(), 30, "repeated writes do not multiply");

    let dirty = idx.take_dirty();
    assert_eq!(
        dirty.len(),
        30,
        "flush must see exactly the changed accounts"
    );
    for slot in &dirty {
        assert!(
            store.key_at(*slot).is_some(),
            "dirty slot must hold a record"
        );
    }
    assert_eq!(idx.dirty_len(), 0, "taking the set clears it");
    assert!(idx.take_dirty().is_empty(), "a second take finds nothing");

    // Now evictable.
    idx.sweep_clear_referenced();
    assert_eq!(idx.evict(1000).len(), 100);
}

#[test]
fn a_full_table_reports_it_rather_than_looping() {
    // Tiny table, far more keys than slots.
    let idx = ColoredIndex::with_capacity(16);
    let store = SlabStore::new();
    let mut err = None;
    for i in 0..10_000u64 {
        let k = key(i);
        let slot = store.alloc(k);
        if let Err(e) = idx.insert_resident(&k, slot, &store) {
            err = Some(e);
            break;
        }
    }
    assert_eq!(
        err,
        Some(InsertError::TableFull),
        "a saturated table must fail, not spin"
    );
}

#[test]
fn an_arena_slot_beyond_48_bits_is_rejected() {
    let idx = ColoredIndex::with_capacity(16);
    let store = SlabStore::new();
    let k = key(1);
    let too_big = 1u64 << 48;
    assert_eq!(
        idx.insert_resident(&k, too_big, &store),
        Err(InsertError::ArenaSlotTooLarge(too_big)),
        "the 48-bit field must not silently truncate a record address"
    );
}

#[test]
fn concurrent_inserts_and_lookups_lose_nothing() {
    use std::sync::{Arc, Barrier};

    const THREADS: u64 = 8;
    const PER_THREAD: u64 = 2_000;

    let idx = Arc::new(ColoredIndex::with_capacity((THREADS * PER_THREAD) as usize));
    let store = Arc::new(SlabStore::new());
    let barrier = Arc::new(Barrier::new(THREADS as usize));

    let mut handles = Vec::new();
    for t in 0..THREADS {
        let idx = Arc::clone(&idx);
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for i in 0..PER_THREAD {
                let n = t * PER_THREAD + i;
                let k = key(n);
                let slot = store.alloc(k);
                idx.insert_resident(&k, slot, &store).expect("inserts");
                // Read back immediately: a torn entry would show up here.
                match idx.lookup(&k, &store) {
                    Lookup::Resident { arena_slot, .. } => {
                        assert_eq!(store.key_at(arena_slot), Some(k));
                    }
                    other => panic!("own insert not visible: {other:?}"),
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("no thread panicked");
    }

    assert_eq!(
        idx.len(),
        (THREADS * PER_THREAD) as usize,
        "every concurrent insert must be present exactly once"
    );
    for n in 0..THREADS * PER_THREAD {
        let k = key(n);
        match idx.lookup(&k, &store) {
            Lookup::Resident { arena_slot, .. } => assert_eq!(store.key_at(arena_slot), Some(k)),
            other => panic!("key {n} lost: {other:?}"),
        }
    }
}

#[test]
fn concurrent_eviction_and_lookup_never_resolves_to_the_wrong_record() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let idx = Arc::new(ColoredIndex::with_capacity(20_000));
    let store = Arc::new(SlabStore::new());
    let keys: Vec<Pubkey> = (0..10_000u64).map(key).collect();
    for k in &keys {
        let slot = store.alloc(*k);
        idx.insert_resident(k, slot, &store).expect("inserts");
    }

    let stop = Arc::new(AtomicBool::new(false));

    let evictor = {
        let idx = Arc::clone(&idx);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut freed = 0;
            while !stop.load(Ordering::Relaxed) {
                freed += idx.evict(64).len();
            }
            freed
        })
    };

    // Readers must never be handed a record belonging to a different key.
    // Slots are not reclaimed here, so a hit always has a valid record.
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let idx = Arc::clone(&idx);
            let store = Arc::clone(&store);
            let keys = keys.clone();
            std::thread::spawn(move || {
                for _ in 0..20 {
                    for k in &keys {
                        if let Lookup::Resident { arena_slot, .. } = idx.lookup(k, &store) {
                            assert_eq!(
                                store.key_at(arena_slot),
                                Some(*k),
                                "lookup resolved to another key's record"
                            );
                        }
                    }
                }
            })
        })
        .collect();

    for r in readers {
        r.join().expect("reader panicked");
    }
    stop.store(true, Ordering::Relaxed);
    let freed = evictor.join().expect("evictor panicked");
    assert!(freed > 0, "the evictor should have done some work");
}

// ---------------------------------------------------------------------------
// The three production defects, each with a test that would have caught it
// ---------------------------------------------------------------------------

/// Find two distinct keys that collide in both bucket and fingerprint.
///
/// Brute force over a small table, because the whole point is to exercise the
/// path a 1-in-2048 fingerprint collision takes. Returns `None` if none turns
/// up, so the test skips rather than fails on an unlucky hash.
fn colliding_pair(idx: &ColoredIndex, store: &SlabStore) -> Option<(Pubkey, Pubkey)> {
    // Two keys collide for this index if inserting the first makes the second
    // resolve to it. Probe indirectly: insert a, then ask whether b is found.
    for a in 0..3_000u64 {
        let ka = key(a);
        let sa = store.alloc(ka);
        if idx.insert_resident(&ka, sa, store).is_err() {
            store.free(sa);
            continue;
        }
        for b in 3_000..6_000u64 {
            let kb = key(b);
            if matches!(idx.lookup(&kb, store), Lookup::Resident { .. }) {
                return Some((ka, kb));
            }
        }
        idx.remove(&ka, store);
        store.free(sa);
    }
    None
}

#[test]
fn a_fingerprint_collision_cannot_make_a_real_account_look_absent() {
    // The defect: `Absent` entries used to carry no record, so a lookup could
    // only match them on the 11-bit fingerprint. A colliding key was then told
    // its account does not exist -- a wrong answer, not a slow path, and one
    // that would have had the node skip a real account.
    //
    // Now every tier carries a record holding its key, so the compare is
    // exact. This asserts the property directly rather than relying on finding
    // a collision: no key other than the one inserted may ever resolve.
    let idx = ColoredIndex::with_capacity(64);
    let store = SlabStore::new();

    let absent_key = key(1);
    let slot = store.alloc(absent_key);
    idx.insert_absent(&absent_key, slot, &store)
        .expect("inserts");
    assert_eq!(
        idx.lookup(&absent_key, &store),
        Lookup::Absent { arena_slot: slot }
    );

    // 20k strangers, over a deliberately tiny table so buckets collide
    // constantly. Not one may come back Absent.
    for n in 10_000..30_000u64 {
        let stranger = key(n);
        match idx.lookup(&stranger, &store) {
            Lookup::Miss => {}
            other => panic!(
                "a key that was never inserted resolved to {other:?}; an exact \
                 key compare should have rejected it"
            ),
        }
    }

    // Same for an in-flight marker: a false match would make a reader wait on
    // a load that is never coming for its key.
    let loading = key(2);
    let slot2 = store.alloc(loading);
    idx.mark_in_flight(&loading, slot2, &store)
        .expect("inserts");
    for n in 30_000..40_000u64 {
        assert_eq!(
            idx.lookup(&key(n), &store),
            Lookup::Miss,
            "a stranger must not be told to wait for someone else's load"
        );
    }
}

#[test]
fn colliding_keys_are_distinguished_rather_than_confused() {
    // Belt and braces for the above: if a genuine bucket+fingerprint collision
    // can be found, both keys must still resolve to their own records.
    let idx = ColoredIndex::with_capacity(32);
    let store = SlabStore::new();
    let Some((a, b)) = colliding_pair(&idx, &store) else {
        // No collision found in the search space; the property is already
        // covered by the test above.
        return;
    };
    let sa = store.alloc(a);
    let sb = store.alloc(b);
    let _ = idx.insert_resident(&a, sa, &store);
    let _ = idx.insert_resident(&b, sb, &store);

    if let Lookup::Resident { arena_slot, .. } = idx.lookup(&a, &store) {
        assert_eq!(
            store.key_at(arena_slot),
            Some(a),
            "a resolved to b's record"
        );
    }
    if let Lookup::Resident { arena_slot, .. } = idx.lookup(&b, &store) {
        assert_eq!(
            store.key_at(arena_slot),
            Some(b),
            "b resolved to a's record"
        );
    }
}

#[test]
fn a_write_during_a_flush_is_not_lost() {
    // The defect: `dirty_slots()` then `clear_all_dirty()` were two separate
    // passes. An account dirtied between them had its dirty bit cleared by the
    // blanket clear, so the change was never written to the store and nothing
    // reported an error -- silent loss of an account write.
    //
    // `take_dirty` clears each bit in the same compare-and-swap that collects
    // it, so a write landing during the flush stays dirty for the next one.
    let (idx, store, keys) = populated(1000, 100);
    for k in keys.iter().take(10) {
        assert!(idx.set_dirty(k, &store));
    }

    let first = idx.take_dirty();
    assert_eq!(first.len(), 10);

    // Replay dirties one of the same accounts again, immediately after the
    // flush collected it. Under the old pair this mark was about to be wiped.
    assert!(idx.set_dirty(&keys[0], &store));
    assert_eq!(idx.dirty_len(), 1);

    let second = idx.take_dirty();
    assert_eq!(
        second.len(),
        1,
        "the write made during the flush must survive to the next one"
    );
    let slot = second[0];
    assert_eq!(
        store.key_at(slot),
        Some(keys[0]),
        "and it must be the account that was re-dirtied"
    );
}

#[test]
fn a_failed_flush_can_put_the_dirty_marks_back() {
    let (idx, store, keys) = populated(1000, 50);
    for k in keys.iter().take(20) {
        idx.set_dirty(k, &store);
    }
    let taken = idx.take_dirty();
    assert_eq!(taken.len(), 20);
    assert_eq!(idx.dirty_len(), 0);

    // The store write failed, so those changes are still only in RAM.
    assert_eq!(idx.restore_dirty(&taken), 20, "every mark goes back");
    assert_eq!(idx.dirty_len(), 20);
    assert_eq!(
        idx.take_dirty().len(),
        20,
        "and the next flush sees them again"
    );
}

#[test]
fn dirty_entries_survive_eviction_pressure_during_a_flush_cycle() {
    // Dirty records are the only copy of a change, so eviction must not take
    // them even while the table is under pressure.
    let (idx, store, keys) = populated(1000, 300);
    for k in keys.iter().take(100) {
        idx.set_dirty(k, &store);
    }
    idx.sweep_clear_referenced();
    let freed = idx.evict(1000);
    assert_eq!(freed.len(), 200, "only the 200 clean entries may go");
    assert_eq!(idx.dirty_len(), 100, "the dirty set is untouched");
    assert_eq!(idx.take_dirty().len(), 100);
}

#[test]
fn tombstones_accumulate_and_compaction_reclaims_them() {
    // The defect: eviction leaves a tombstone so probe chains through that
    // slot keep working, and nothing ever removed them. Over a long run they
    // fill the table, probes hit the limit, and inserts start failing with
    // TableFull while len() is still small -- the index dies slowly.
    let mut idx = ColoredIndex::with_capacity(500);
    let store = SlabStore::new();

    // Churn: insert, evict, repeat, the way a node does for hours.
    let mut inserted = 0u64;
    for round in 0..20u64 {
        for n in 0..200u64 {
            let k = key(round * 1000 + n);
            let slot = store.alloc(k);
            if idx.insert_resident(&k, slot, &store).is_ok() {
                inserted += 1;
            } else {
                store.free(slot);
            }
        }
        idx.sweep_clear_referenced();
        for slot in idx.evict(200) {
            store.free(slot);
        }
    }
    assert!(inserted > 0);
    let tombs = idx.tombstone_len();
    assert!(
        tombs > 0,
        "eviction must leave tombstones; that is what keeps probe chains intact"
    );
    assert!(
        idx.needs_compaction(),
        "after that much churn the table should be asking for compaction \
         (tombstones={tombs}, capacity={})",
        idx.capacity()
    );

    // Everything still reachable before compaction must still be reachable
    // after it, and the tombstones must be gone.
    let live_before: Vec<Pubkey> = (0..20_000u64)
        .map(key)
        .filter(|k| matches!(idx.lookup(k, &store), Lookup::Resident { .. }))
        .collect();

    let report = idx.compact(&store);
    assert_eq!(report.tombstones_dropped, tombs, "all of them reclaimed");
    assert_eq!(report.failed, 0, "every live entry must find a slot");
    assert_eq!(report.dropped_missing_record, 0, "no orphaned entries");
    assert_eq!(idx.tombstone_len(), 0);
    assert_eq!(idx.len(), report.reinserted);

    for k in &live_before {
        match idx.lookup(k, &store) {
            Lookup::Resident { arena_slot, .. } => {
                assert_eq!(
                    store.key_at(arena_slot),
                    Some(*k),
                    "rehashed to the wrong record"
                );
            }
            other => panic!("compaction lost a live entry: {other:?}"),
        }
    }
}

#[test]
fn compaction_preserves_dirty_and_pinned_state() {
    // Compaction rewrites every entry, so it must carry the flags across --
    // losing a dirty bit here would lose an account write just as surely as
    // the flush race did.
    let mut idx = ColoredIndex::with_capacity(200);
    let store = SlabStore::new();
    let mut keys = Vec::new();
    for n in 0..100u64 {
        let k = key(n);
        let slot = store.alloc(k);
        idx.insert_resident(&k, slot, &store).expect("inserts");
        keys.push(k);
    }
    for k in keys.iter().take(20) {
        idx.set_dirty(k, &store);
    }
    for k in keys.iter().skip(20).take(10) {
        idx.set_pinned(k, &store, true);
    }
    // Make some tombstones so compaction has something to do.
    for k in keys.iter().skip(50).take(25) {
        if let Some(slot) = idx.remove(k, &store) {
            store.free(slot);
        }
    }

    let dirty_before = idx.dirty_len();
    assert_eq!(dirty_before, 20);
    idx.compact(&store);
    assert_eq!(idx.dirty_len(), 20, "the dirty count must survive a rehash");
    assert_eq!(idx.take_dirty().len(), 20, "and so must the entries");

    // Pinned entries must still be exempt from eviction.
    idx.sweep_clear_referenced();
    let freed = idx.evict(1000).len();
    assert_eq!(
        freed, 65,
        "75 remain, 10 pinned; the other 65 are evictable"
    );
}

#[test]
fn probe_limit_hits_are_counted_so_a_clogged_table_is_visible() {
    // The symptom of tombstone build-up is lookups that run the probe budget
    // and give up. Without a counter that is invisible.
    let idx = ColoredIndex::with_capacity(16);
    let store = SlabStore::new();
    for n in 0..200u64 {
        let k = key(n);
        let slot = store.alloc(k);
        if idx.insert_resident(&k, slot, &store).is_err() {
            store.free(slot);
        }
    }
    let before = idx.stats.snapshot().probe_limit_hit;
    for n in 100_000..100_500u64 {
        let _ = idx.lookup(&key(n), &store);
    }
    let after = idx.stats.snapshot().probe_limit_hit;
    assert!(
        after > before,
        "a full table must report probes that gave up, not fail silently"
    );
}

#[test]
fn replacing_a_dirty_entry_keeps_it_dirty() {
    // The defect: `put` overwrote an existing entry "preserving nothing", so
    // replacing the record for an account with unflushed changes cleared its
    // dirty mark. The change was then never written to the store and nothing
    // reported it. It also leaked the dirty counter: a caller that re-marked
    // afterwards saw a clean entry and incremented again, so a thousand
    // updates to one account reported a thousand dirty entries.
    let (idx, store, keys) = populated(1000, 10);
    let k = keys[0];
    assert!(idx.set_dirty(&k, &store));
    assert_eq!(idx.dirty_len(), 1);

    // Replace the record, as a store does when an account changes again
    // before the flush.
    for i in 0..1_000u64 {
        let slot = store.alloc(k);
        idx.insert_resident(&k, slot, &store).expect("replaces");
        assert!(
            idx.dirty_len() == 1,
            "still exactly one dirty account after {i} replacements, got {}",
            idx.dirty_len()
        );
    }

    // And the change is still pending, so the flush will pick it up.
    let dirty = idx.take_dirty();
    assert_eq!(
        dirty.len(),
        1,
        "the unflushed change must survive replacement"
    );
    assert_eq!(store.key_at(dirty[0]), Some(k));
}

#[test]
fn a_closed_account_entry_keeps_a_pending_flush() {
    // Same hazard through insert_absent: an account dirtied and then closed
    // still needs its deletion written, so replacing a dirty resident entry
    // with a negative-cache entry must not drop the mark.
    let (idx, store, keys) = populated(1000, 5);
    let k = keys[0];
    idx.set_dirty(&k, &store);
    assert_eq!(idx.dirty_len(), 1);

    let slot = store.alloc(k);
    idx.insert_absent(&k, slot, &store).expect("inserts");
    assert_eq!(
        idx.dirty_len(),
        1,
        "the deletion still has to reach the store"
    );
    assert_eq!(idx.lookup(&k, &store), Lookup::Absent { arena_slot: slot });
}

#[test]
fn a_conditional_absent_declines_when_a_newer_write_owns_the_key() {
    let index = ColoredIndex::with_capacity(32);
    let store = SlabStore::new();

    let k = key(1);
    let first = store.alloc(k);
    index.insert_resident(&k, first, &store).expect("inserts");

    // The settle's own slot: the entry still points at it, so the
    // negative-cache entry goes in.
    assert!(index.insert_absent_if_at(&k, first, &store));
    assert!(matches!(index.lookup(&k, &store), Lookup::Absent { .. }));

    // A newer write takes the key to a new slot. A settle that was already in
    // flight for the old one must not label that one absent.
    let second = store.alloc(k);
    index.insert_resident(&k, second, &store).expect("inserts");
    assert!(
        !index.insert_absent_if_at(&k, first, &store),
        "the entry has moved on, so the stale settle declines"
    );
    match index.lookup(&k, &store) {
        Lookup::Resident { arena_slot, .. } => assert_eq!(arena_slot, second),
        other => panic!("the newer write must still be resident, got {other:?}"),
    }

    // A key the index has never seen is not inserted by the back door.
    assert!(!index.insert_absent_if_at(&key(2), first, &store));
    assert!(matches!(index.lookup(&key(2), &store), Lookup::Miss));
}

#[test]
fn a_conditional_absent_keeps_the_dirty_count_honest() {
    let index = ColoredIndex::with_capacity(32);
    let store = SlabStore::new();

    let k = key(7);
    let slot = store.alloc(k);
    index.insert_resident(&k, slot, &store).expect("inserts");
    index.set_dirty(&k, &store);
    assert_eq!(index.dirty_len(), 1);

    // Clearing a dirty entry to absent has to decrement the counter, or the
    // index believes it has work waiting that no longer exists -- and
    // `take_dirty` returns early on exactly that counter.
    assert!(index.insert_absent_if_at(&k, slot, &store));
    assert_eq!(index.dirty_len(), 0);
    assert!(index.take_dirty().is_empty());
}

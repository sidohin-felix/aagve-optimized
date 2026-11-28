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
            Lookup::Resident { arena_slot } => {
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
    idx.insert_absent(&k, &store).expect("inserts");
    assert_eq!(
        idx.lookup(&k, &store),
        Lookup::Absent,
        "a known-absent key must not report a miss, or every lookup re-reads the store"
    );
    assert_eq!(store.live(), 0, "an absent entry allocates no record");
}

#[test]
fn an_in_flight_marker_stops_a_duplicate_load() {
    let idx = ColoredIndex::with_capacity(100);
    let store = SlabStore::new();
    let k = key(11);

    idx.mark_in_flight(&k, &store).expect("inserts");
    assert_eq!(idx.lookup(&k, &store), Lookup::InFlight);

    // The loader finishes and publishes the record.
    let slot = store.alloc(k);
    idx.insert_resident(&k, slot, &store).expect("replaces");
    assert_eq!(
        idx.lookup(&k, &store),
        Lookup::Resident { arena_slot: slot }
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
    // re-read for them.
    idx.insert_absent(&k, &store).expect("inserts");
    assert_eq!(idx.lookup(&k, &store), Lookup::Absent);
    assert_eq!(store.live(), 9);
}

#[test]
fn the_flush_cycle_collects_and_clears_dirty_entries() {
    let (idx, store, keys) = populated(1000, 100);
    for k in keys.iter().take(30) {
        assert!(idx.set_dirty(k, &store));
    }

    let dirty = idx.dirty_slots();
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

    // A hot account dirtied repeatedly is still one entry, which is the point:
    // it costs one page write per flush interval, not one per slot.
    for _ in 0..1000 {
        idx.set_dirty(&keys[0], &store);
    }
    assert_eq!(
        idx.dirty_slots().len(),
        30,
        "repeated writes do not multiply"
    );

    assert_eq!(idx.clear_all_dirty(), 30);
    assert!(idx.dirty_slots().is_empty());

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
                    Lookup::Resident { arena_slot } => {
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
            Lookup::Resident { arena_slot } => assert_eq!(store.key_at(arena_slot), Some(k)),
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
                        if let Lookup::Resident { arena_slot } = idx.lookup(k, &store) {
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

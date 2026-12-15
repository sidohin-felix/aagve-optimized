//! An index entry that no longer describes the slot it names.
//!
//! # The defect these pin
//!
//! bc2 refused an insert on 2026-12-15 at 18.9% live load -- 6,329,615 entries
//! in 33,554,432 slots -- and the table doubled to 67,108,864 slots in
//! response, holding 4.2M entries at 6.25% occupancy afterwards. The crate's
//! own `loadtest` puts the first refusal between 63% and 71%.
//!
//! The diagnostic that identified it:
//!
//! ```text
//! ProbeWindow { examined: 64, free: 0, tombstones: 0, occupied: 64,
//!               distinct_slots: 64, distinct_fingerprints: 14,
//!               worst_slot: Some((755929, 1)) }
//! ```
//!
//! `distinct_slots == occupied` with a worst-slot count of 1 rules out the
//! double-retired record that `slab.rs` arbitrates with `take()` -- that shape
//! is `distinct_slots == 1`. What is left is **14 distinct fingerprints across
//! 64 entries**. A fingerprint is 11 bits, so 64 independently hashed keys give
//! about 63 distinct; fourteen means the window holds roughly fourteen keys
//! with four or five entries each.
//!
//! One key gets more than one entry when `put` cannot see the entry it already
//! has: linear probing gives up after `max_probe` steps, so an entry sitting
//! beyond that from its home is invisible, and `put` adds a second. The first
//! then keeps naming a slot that is retired, reclaimed, and handed to another
//! account -- and from that moment nothing can reach it. `probe`'s full-key
//! compare fails, `put` matches by key so it never replaces it, and `remove`
//! and `evict` both go through `probe`. It holds its slot for the life of the
//! table, and since every entry for one key shares a home and a fingerprint,
//! the orphans pile into one contiguous run.
//!
//! Growing does not help, for the reason recorded in `slab.rs`: `rebuild_into`
//! keeps such an entry, because the slot it names does hold *a* record, and
//! rehashes it to the home of whichever key that slot holds now -- so the run
//! is rebuilt in one piece somewhere else.
//!
//! The fix is to make the orphan self-healing. An entry whose slot holds a key
//! that does not hash to the entry's own fingerprint cannot be matched by
//! anybody, so the probe that walks over it retires it on the spot.
//!
//! A wrong first hypothesis, recorded so nobody pays for it twice: that
//! `hash_key` reading only `key[0..16]` let mainnet keys share a hash. It does
//! reproduce this window shape, but it cannot be the cause -- at 6.33M keys the
//! chance of even one 64-bit collision is about 1e-6.

use colored_index::{ColoredIndex, Lookup, Pubkey, SlabStore};

/// A key with full entropy in every byte.
fn key(n: u64) -> Pubkey {
    let mut k = [0u8; 32];
    let mut h = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 29;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 32;
    k[0..8].copy_from_slice(&h.to_le_bytes());
    k[8..16].copy_from_slice(&h.rotate_left(17).to_le_bytes());
    k[16..24].copy_from_slice(&h.rotate_left(41).to_le_bytes());
    k[24..32].copy_from_slice(&n.to_le_bytes());
    k
}

/// Insert `k`, then hand its slot to another account, which is what orphans the
/// entry: `key_at` stops answering with `k`.
fn orphan_one_entry(idx: &ColoredIndex, store: &SlabStore, k: &Pubkey, filler: u64) {
    let slot = store.alloc(*k);
    idx.insert_resident(k, slot, store).expect("inserts");
    store.free(slot);
    let stolen = store.alloc(key(filler));
    assert_eq!(stolen, slot, "the slab recycles the slot it just freed");
}

#[test]
fn an_orphaned_entry_is_retired_by_the_next_probe_for_its_key() {
    let idx = ColoredIndex::with_capacity(4096);
    let store = SlabStore::new();
    let k = key(1);
    orphan_one_entry(&idx, &store, &k, 1_000_000);

    // The entry is still there and still counted, but it describes a record
    // belonging to someone else.
    assert_eq!(idx.len(), 1, "the orphan is still counted as live");
    assert_eq!(idx.stats.stale_entries_cleared.load(std::sync::atomic::Ordering::Relaxed), 0);

    // A single read for the key is enough to clear it.
    assert!(
        matches!(idx.lookup(&k, &store), Lookup::Miss),
        "the key is not resident: its record was reclaimed"
    );

    assert_eq!(idx.len(), 0, "the orphan is gone");
    assert_eq!(idx.tombstone_len(), 1, "it left a tombstone, not an empty");
    assert_eq!(
        idx.stats
            .stale_entries_cleared
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "and said so"
    );
    assert_eq!(
        idx.stats
            .stale_entries_kept
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "it was neither dirty nor pinned"
    );
}

#[test]
fn a_fingerprint_collision_is_not_mistaken_for_an_orphan() {
    // The safety property, and the reason the test is on the key in the slot
    // rather than on "the key I was looking for". Two different keys can share
    // a home slot and an 11-bit fingerprint; when a probe for one walks over
    // the other, that entry is perfectly good and must survive.
    let idx = ColoredIndex::with_capacity(500);
    let store = SlabStore::new();

    let mut seen: std::collections::HashMap<(usize, u16), u64> = std::collections::HashMap::new();
    let mut pair = None;
    for n in 0..400_000u64 {
        let w = idx.probe_window(&key(n));
        if let Some(m) = seen.insert((w.start, w.fingerprint), n) {
            pair = Some((m, n));
            break;
        }
    }
    let (a, b) = pair.expect("a 1024-slot table has colliding (home, fingerprint) pairs");
    let (ka, kb) = (key(a), key(b));
    assert_ne!(ka, kb, "two different keys");

    let sa = store.alloc(ka);
    idx.insert_resident(&ka, sa, &store).expect("inserts");
    let sb = store.alloc(kb);
    idx.insert_resident(&kb, sb, &store).expect("inserts");
    assert_eq!(idx.len(), 2);

    // Probe for each. Each walks over the other's entry and compares the full
    // key, which fails -- the case that used to be indistinguishable from an
    // orphan.
    assert!(matches!(
        idx.lookup(&ka, &store),
        Lookup::Resident { arena_slot, .. } if arena_slot == sa
    ));
    assert!(matches!(
        idx.lookup(&kb, &store),
        Lookup::Resident { arena_slot, .. } if arena_slot == sb
    ));

    assert_eq!(idx.len(), 2, "both entries survived");
    assert_eq!(
        idx.stats
            .stale_entries_cleared
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "a fingerprint collision is not an orphan"
    );
}

#[test]
fn a_key_does_not_accumulate_entries_as_its_slot_is_recycled() {
    // The regression. Fourteen keys, each re-inserted eight times with its slot
    // recycled in between, used to leave `idx.len() == 112`: one reachable
    // entry per key and seven orphans. That is the production window's shape,
    // fourteen fingerprints and all.
    let idx = ColoredIndex::with_capacity(65536);
    let store = SlabStore::new();
    let mut filler = 1_000_000u64;

    for f in 0..14u64 {
        let k = key(f);
        for _ in 0..8 {
            orphan_one_entry(&idx, &store, &k, filler);
            filler += 1;
        }
    }

    assert_eq!(
        idx.len(),
        14,
        "one entry per key, not 112: {:?}",
        idx.probe_window(&key(0))
    );
    let w = idx.probe_window(&key(0));
    assert!(
        w.occupied <= 1,
        "the run of orphans never formed: {w:?}"
    );
}

#[test]
fn recycling_churn_does_not_build_a_run_that_refuses_inserts() {
    // End to end for the HOT case only -- read this one with that in mind.
    // Every key here is re-inserted on the next round, so every orphan is
    // walked over almost immediately, which is the best case the read-path
    // healing can get. bc2 refused an insert an hour into the run on this fix
    // because production also has cold keys, whose orphans nothing ever probes.
    // `compaction_drops_orphans_whose_keys_are_never_read_again` covers those.
    let idx = ColoredIndex::with_capacity(8192);
    let store = SlabStore::new();
    let mut filler = 5_000_000u64;

    // A FIXED set of 2000 keys, each churned 40 times. The set has to be fixed
    // for the test to mean anything: the orphan is cleared by the next probe
    // for the same key, so a key touched once would leave its orphan standing
    // forever and the table would simply fill with live entries instead.
    //
    // 80,000 recycles against 16,384 slots. Before the fix this reached
    // `TableFull` long before the end -- each round added 2000 immortal
    // entries, so the table was over capacity by round nine.
    const ROUNDS: u64 = 120;
    const KEYS: u64 = 2000;
    for _ in 0..ROUNDS {
        for f in 0..KEYS {
            let k = key(f);
            orphan_one_entry(&idx, &store, &k, filler);
            filler += 1;
        }
    }

    // Not all of them are caught, and the rate is not a mystery: the
    // discriminator asks whether the key now in the slot hashes to the entry's
    // fingerprint, so it is fooled whenever the account that took the slot
    // collides on 11 bits. That is 1 in 2047 recycles, and the measured residue
    // -- about 100 entries over 240,000 recycles -- is exactly that rate.
    //
    // What matters is that the survivors are independent of each other. The
    // orphans this fix removes all belonged to ONE key, which is why they
    // formed a contiguous run; the ones it misses are scattered, so they behave
    // like any other live entry. The longest blocking run stays at 5 across the
    // whole run, against 64 for a refusal.
    let live = idx.len();
    let cleared = idx
        .stats
        .stale_entries_cleared
        .load(std::sync::atomic::Ordering::Relaxed);
    let leaked = live as u64 - KEYS;
    println!("  {live} live, {cleared} cleared, {leaked} leaked");
    assert!(
        leaked * 200 < cleared,
        "the leak is a small fraction of what was caught: {leaked} leaked, \
         {cleared} cleared"
    );
    assert!(
        leaked < ROUNDS * KEYS / 1000,
        "and far below one per round of recycles: {leaked}"
    );

    let run = idx.longest_blocking_run();
    println!(
        "after churn: {} live / {} slots, longest blocking run {run}, {} cleared",
        idx.len(),
        idx.capacity(),
        idx.stats
            .stale_entries_cleared
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    assert!(run < 64, "a run that long refuses inserts: {run}");

    // And the table still takes a new key.
    let fresh = key(9_999_999);
    let slot = store.alloc(fresh);
    idx.insert_resident(&fresh, slot, &store)
        .expect("the table still accepts an insert");
}

#[test]
fn unique_keys_do_not_refuse_an_insert_at_low_load() {
    // The control that says the table itself is sound: 131072 slots filled with
    // full-entropy keys, nothing recycled, refuses nothing and keeps its runs
    // short.
    let idx = ColoredIndex::with_capacity(65536);
    let store = SlabStore::new();
    for n in 0..60_000u64 {
        let k = key(n);
        let slot = store.alloc(k);
        idx.insert_resident(&k, slot, &store)
            .unwrap_or_else(|e| panic!("refused key {n} at {} live: {e:?}", idx.len()));
    }
    let run = idx.longest_blocking_run();
    println!(
        "control: {} live / {} slots, longest blocking run {run}",
        idx.len(),
        idx.capacity()
    );
    assert!(run < 64, "a clean table keeps runs short, got {run}");
}

#[test]
fn the_read_paths_cannot_reach_an_orphan_whose_key_is_never_read_again() {
    // The limitation, pinned so it is not rediscovered the hard way a third
    // time. `clear_if_stale` is only reached on the fingerprint-match path, so
    // an orphan is cleared only when something probes for its own key. An
    // account touched once and never again leaves an orphan that no read will
    // ever meet.
    let idx = ColoredIndex::with_capacity(4096);
    let store = SlabStore::new();

    for f in 0..200u64 {
        orphan_one_entry(&idx, &store, &key(f), 1_000_000 + f);
    }

    // Plenty of unrelated reads, none of them for an orphaned key.
    for n in 50_000..60_000u64 {
        let _ = idx.lookup(&key(n), &store);
    }

    assert_eq!(idx.len(), 200, "every orphan is still there and still counted");
    assert_eq!(
        idx.stats
            .stale_entries_cleared
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "and ten thousand reads cleared none of them"
    );
}

#[test]
fn compaction_drops_orphans_whose_keys_are_never_read_again() {
    // The fix for the cold case. A rebuild sees every slot, so it does not
    // depend on anybody probing for the orphaned key -- and it is the right
    // place, because the reinsert rehashes each entry by the key its slot holds
    // now, which is what welds surviving orphans into one run.
    let mut idx = ColoredIndex::with_capacity(4096);
    let store = SlabStore::new();

    for f in 0..500u64 {
        orphan_one_entry(&idx, &store, &key(f), 1_000_000 + f);
    }
    // Some genuinely live entries alongside them.
    for n in 500..700u64 {
        let k = key(n);
        let slot = store.alloc(k);
        idx.insert_resident(&k, slot, &store).expect("inserts");
    }
    assert_eq!(idx.len(), 700, "500 orphans and 200 live entries");

    let r = idx.compact(&store);
    println!("  {r:?}");

    assert_eq!(
        r.dropped_orphans + r.reinserted,
        700,
        "every entry is accounted for: {r:?}"
    );
    // Not exactly 500: when the filler that took a slot happens to collide on
    // the orphan's 11-bit fingerprint, the entry still describes its slot as
    // far as this test can tell, and is kept. That is 1 in 2047 per orphan.
    assert!(
        r.dropped_orphans >= 495,
        "nearly all of them go: {r:?}"
    );
    assert_eq!(
        r.dropped_missing_record, 0,
        "none of those slots are vacant -- they hold another key's record, \
         which is exactly why the old check kept them: {r:?}"
    );
    assert_eq!(idx.len(), r.reinserted, "the live count matches: {r:?}");

    // The live keys are all still findable.
    for n in 500..700u64 {
        assert!(
            matches!(idx.lookup(&key(n), &store), Lookup::Resident { .. }),
            "key {n} survived compaction"
        );
    }
}

#[test]
fn compaction_keeps_a_genuine_fingerprint_collision() {
    // The safety property for the rebuild path, same as the read path has.
    let mut idx = ColoredIndex::with_capacity(500);
    let store = SlabStore::new();

    let mut seen: std::collections::HashMap<(usize, u16), u64> = std::collections::HashMap::new();
    let mut pair = None;
    for n in 0..400_000u64 {
        let w = idx.probe_window(&key(n));
        if let Some(m) = seen.insert((w.start, w.fingerprint), n) {
            pair = Some((m, n));
            break;
        }
    }
    let (a, b) = pair.expect("a 1024-slot table has colliding (home, fingerprint) pairs");
    for n in [a, b] {
        let k = key(n);
        let slot = store.alloc(k);
        idx.insert_resident(&k, slot, &store).expect("inserts");
    }

    let r = idx.compact(&store);
    assert_eq!(r.dropped_orphans, 0, "neither is an orphan: {r:?}");
    assert_eq!(r.reinserted, 2, "both survive: {r:?}");
    for n in [a, b] {
        assert!(matches!(
            idx.lookup(&key(n), &store),
            Lookup::Resident { .. }
        ));
    }
}

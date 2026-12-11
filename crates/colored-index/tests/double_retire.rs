//! A slot retired twice must not be allocated twice.
//!
//! This is the defect that made the index report `TableFull` at a fraction of
//! a percent occupancy. bc2, 2026-12-11T13:50Z:
//!
//! ```text
//! attempt 1/4 at slot 480184882 failed after grew to  268435456 slots (4240017 live, 0 tombstones, 1.6% occupancy): TableFull
//! attempt 2/4                          grew to  536870912 slots (4240019 live, 0 tombstones, 0.8% occupancy): TableFull
//! attempt 3/4                          grew to 1073741824 slots (4240021 live, 0 tombstones, 0.4% occupancy): TableFull
//! attempt 4/4                          grew to 2147483648 slots (4240023 live, 0 tombstones, 0.2% occupancy): TableFull
//! ERROR lost a write (put failed at slot 480184882 after 4 grow/compact attempts)
//! ERROR exiting because a write was lost
//! systemd: Main process exited, status=1/FAILURE. 32.0G memory peak.
//! ```
//!
//! Four doublings to 2^31 slots changed nothing, which is the tell: the
//! failure did not depend on load, so it was never ordinary clustering.
//!
//! The chain: `retire` appends to `pending` unconditionally, so two writers
//! that both read the displaced slot out of the index before either had
//! written both retire it -- and both are right to. `reclaim` then pushed
//! every pending entry onto a free list, so the slot was allocated to two
//! different keys. The second insert overwrote the first key's record, and
//! the first key's index entry was left naming a slot holding someone else's
//! record. `put` matches on `key_at(arena_slot) == Some(key)`, so that entry
//! could never be matched, replaced or freed. `rebuild_into` keeps it (the
//! slot does hold *a* record) and rehashes it to the start position of
//! whichever key the slot now holds, so every unmatchable entry naming one
//! slot packs into a single contiguous run. Past `max_probe` entries in that
//! run and any key landing in it is refused -- and since each grow rebuilds
//! the same run in the same place, growing is futile.
//!
//! Before the fix: test one failed outright, and test three refused a key at
//! **0.723% occupancy** after a compact and three grows.

use colored_index::{AccountRecord, ColoredIndex, InsertError, KeyStore, Pubkey, RecordSlab};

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

/// The root cause, in isolation.
#[test]
fn a_slot_retired_twice_is_allocated_once() {
    let mut slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(8);

    let a = slab.insert(AccountRecord::empty(key(1), 1)).unwrap();

    // Two callers each believe they are retiring the slot they displaced.
    // Neither is wrong: both read it from the index before either had written.
    slab.retire(a);
    slab.retire(a);
    assert_eq!(slab.pending_len(), 2, "both retires are recorded");

    assert_eq!(
        slab.reclaim(),
        1,
        "the slot held one record, so it is reclaimed once however often it \
         was retired"
    );

    let x = slab.insert(AccountRecord::empty(key(2), 2)).unwrap();
    let y = slab.insert(AccountRecord::empty(key(3), 3)).unwrap();

    assert_ne!(
        x, y,
        "slot {x} was handed to two different keys: reclaim pushed it onto \
         the free list once per retire"
    );
}

/// The whole path, driven only through the public API, with no step that
/// cheats by abandoning an index entry by hand.
///
/// What production does: two writers `put` the same key at once. Each reads
/// the displaced arena slot out of the index before either has written, so
/// each retires it -- correctly, from where it stands. One slot, two retires.
#[test]
fn a_racing_double_put_does_not_leave_a_key_pointing_at_another_keys_record() {
    let mut slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(256);
    let idx = ColoredIndex::with_capacity(4096);

    let hot = key(1);
    let displaced = slab.insert(AccountRecord::empty(hot, 1)).unwrap();
    idx.insert_resident(&hot, u64::from(displaced), &slab).unwrap();

    // Writer A: sees `displaced`, writes a new record, repoints the entry.
    let a_slot = slab.insert(AccountRecord::empty(hot, 2)).unwrap();
    idx.insert_resident(&hot, u64::from(a_slot), &slab).unwrap();
    // Writer B: read `displaced` before A wrote, so it repoints too.
    let b_slot = slab.insert(AccountRecord::empty(hot, 3)).unwrap();
    idx.insert_resident(&hot, u64::from(b_slot), &slab).unwrap();
    // Both now retire what each believed it displaced. Both saw `displaced`.
    slab.retire(displaced);
    slab.retire(displaced);
    slab.reclaim();

    // Two unrelated keys arrive and allocate.
    let k2 = key(2);
    let k3 = key(3);
    let s2 = slab.insert(AccountRecord::empty(k2, 4)).unwrap();
    idx.insert_resident(&k2, u64::from(s2), &slab).unwrap();
    let s3 = slab.insert(AccountRecord::empty(k3, 5)).unwrap();
    idx.insert_resident(&k3, u64::from(s3), &slab).unwrap();

    assert_ne!(
        s2, s3,
        "both keys were given slot {s2}; k2's record is gone and its index \
         entry now names a slot holding k3"
    );

    for (name, k) in [("hot", hot), ("k2", k2), ("k3", k3)] {
        if let colored_index::Lookup::Resident { arena_slot, .. } = idx.lookup(&k, &slab) {
            if let Some(found) = slab.key_at(arena_slot) {
                assert_eq!(
                    found, k,
                    "{name}'s entry names slot {arena_slot}, which holds a \
                     different key -- `put` matches on the key in the slot, so \
                     that entry can never be matched, replaced or freed"
                );
            }
        }
    }
}

/// The production symptom: `TableFull` far below any sane load factor, which
/// growing cannot cure.
///
/// Built only out of racing double puts, concentrated on one hot account --
/// which is what a slot written every block looks like. Each round the
/// double-retired slot reaches the free list twice and is handed to two more
/// keys, so each round strands two more entries naming that one slot. A
/// rebuild rehashes every one of them to the start position of whichever key
/// the slot now holds, so they pack into a single contiguous run. Past
/// `max_probe` of them, any key landing in the run is refused -- at any table
/// size, because every grow rebuilds the same run in the same place.
#[test]
fn table_full_does_not_arrive_at_a_fraction_of_a_percent() {
    let mut slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(4096);
    let mut idx = ColoredIndex::with_capacity(8192);

    let hot = key(7);
    let mut shared = slab.insert(AccountRecord::empty(hot, 0)).unwrap();
    idx.insert_resident(&hot, u64::from(shared), &slab).unwrap();

    let mut n = 1_000u64;
    for _ in 0..60 {
        // The race: two writers for the hot key both retire the slot they saw.
        slab.retire(shared);
        slab.retire(shared);
        slab.reclaim();

        // Whoever allocates next takes it. With the defect, two of them do.
        let mut got_shared = Vec::new();
        for _ in 0..2 {
            let k = key(n);
            n += 1;
            let Ok(slot) = slab.insert(AccountRecord::empty(k, n)) else {
                break;
            };
            if idx.insert_resident(&k, u64::from(slot), &slab).is_err() {
                break;
            }
            if slot == shared {
                got_shared.push(slot);
            }
        }
        if got_shared.is_empty() {
            break;
        }
        shared = got_shared[0];
    }

    idx.compact(&slab);
    idx.grow(&slab);
    idx.grow(&slab);
    idx.grow(&slab);

    for m in 50_000..90_000u64 {
        let k = key(m);
        let slot = match slab.insert(AccountRecord::empty(k, m)) {
            Ok(s) => s,
            Err(_) => break,
        };
        match idx.insert_resident(&k, u64::from(slot), &slab) {
            Ok(()) => {}
            Err(InsertError::TableFull) => {
                let occ = idx.len() as f64 / idx.capacity() as f64 * 100.0;
                panic!(
                    "TableFull for key {m} at live={} slots={} ({occ:.3}% occupancy) \
                     after a compact and three grows -- growing cannot clear a \
                     probe run built from unmatchable entries",
                    idx.len(),
                    idx.capacity(),
                );
            }
            Err(e) => panic!("unexpected {e:?}"),
        }
    }
}

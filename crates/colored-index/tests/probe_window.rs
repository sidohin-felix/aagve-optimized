//! What is in the probe window when an insert is refused.
//!
//! `TableFull` arrived on bc2 at 13.0% occupancy and then, after the table
//! doubled, at 7.6% -- and that figure already counts tombstones. Linear
//! probing means the refusal needs 64 consecutive slots held by live entries,
//! none matching the key, and a run that long at a load of 0.13 is about
//! 1e-56. So something packs the window, and these tests pin what the
//! diagnostic says about which.

use colored_index::{ColoredIndex, Pubkey, SlabStore};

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

#[test]
fn entries_naming_one_record_show_up_as_a_repeated_slot() {
    // The shape of a double-retired record: one arena slot holds one key's
    // record, and many index entries name it. `put` matches an entry only when
    // `key_at(arena_slot)` is the key it is writing, so every other entry here
    // can never be matched, replaced or freed.
    let idx = ColoredIndex::with_capacity(500);
    let store = SlabStore::new();
    let owner = key(0);
    let shared = store.alloc(owner);

    // Fill it until writes are refused. A probe window only reaches its full
    // length once there is no empty slot to end it -- which is the state a
    // real `TableFull` is reported in.
    let mut placed = 0;
    for n in 1..4000u64 {
        if idx.insert_resident(&key(n), shared, &store).is_ok() {
            placed += 1;
        }
    }
    assert!(placed > 50, "needs a populated table, placed {placed}");

    let w = idx.probe_window(&key(9_999_999));
    assert!(
        w.occupied >= 2,
        "a saturated window should hold entries, got {w:?}"
    );
    assert_eq!(
        w.distinct_slots, 1,
        "every entry in the window names the same record: {w:?}"
    );
    let (slot, count) = w.worst_slot.expect("an occupied window has a worst slot");
    assert_eq!(slot, shared, "the repeated slot is the shared one");
    assert_eq!(
        count, w.occupied,
        "all {} occupied entries name slot {slot}: {w:?}",
        w.occupied
    );
}

#[test]
fn an_ordinary_window_names_one_record_per_entry() {
    // The benign case, for contrast: a table filled the normal way, one record
    // per entry. If a real TableFull ever reports this shape, the cause is
    // genuine clustering and not a double-retired record.
    let idx = ColoredIndex::with_capacity(500);
    let store = SlabStore::new();
    for n in 0..4000u64 {
        let k = key(n);
        let slot = store.alloc(k);
        if idx.insert_resident(&k, slot, &store).is_err() {
            store.free(slot);
        }
    }

    let w = idx.probe_window(&key(9_999_999));
    assert!(
        w.occupied >= 2,
        "a saturated window should hold entries, got {w:?}"
    );
    assert_eq!(
        w.distinct_slots, w.occupied,
        "each entry names its own record: {w:?}"
    );
    assert_eq!(
        w.worst_slot.map(|(_, c)| c),
        Some(1),
        "no record is named twice: {w:?}"
    );
}

#[test]
fn a_tombstone_is_free_space_so_it_can_never_cause_table_full() {
    // Worth a test because the opposite is the intuitive reading, and acting
    // on it would send the next person after compaction policy. `Entry::
    // is_free_for_insert` is true for a tombstone, so the first one in a probe
    // sequence takes the write: a window full of tombstones accepts an insert
    // rather than refusing it. However many tombstones the table holds, they
    // are not what makes an insert fail.
    let idx = ColoredIndex::with_capacity(500);
    let store = SlabStore::new();
    let k = key(42);
    let slot = store.alloc(k);
    idx.insert_resident(&k, slot, &store).expect("inserts");

    idx.sweep_clear_referenced();
    let freed = idx.evict(1);
    assert_eq!(freed.len(), 1, "one resident, so one eviction");
    assert!(idx.tombstone_len() >= 1, "eviction leaves a tombstone");

    let w = idx.probe_window(&k);
    assert!(
        w.tombstones >= 1,
        "the evicted key's own window holds its tombstone: {w:?}"
    );
    assert!(w.free >= 1, "and a tombstone counts as free: {w:?}");

    // The proof: the write the tombstone supposedly blocks goes through.
    let again = store.alloc(k);
    idx.insert_resident(&k, again, &store)
        .expect("a tombstoned window accepts a write");
}

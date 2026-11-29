//! A reproduction of an unresolved defect: repeated evict-and-compact cycles
//! make inserts fail at absurdly low load.
//!
//! # What happens
//!
//! Fill the index to its high-water mark, CLOCK-evict a chunk, compact away
//! the tombstones, and repeat. After a handful of cycles `insert_resident`
//! starts returning [`InsertError::TableFull`] with the table **under 30%
//! occupied and zero tombstones**. Linear probing with `max_probe = 64` and a
//! splitmix64 hash should not refuse an insert anywhere near that load, so
//! entries must be clustering into runs longer than the probe window.
//!
//! # What has been ruled out
//!
//! * **Load.** A fresh table filled to 32% takes every insert
//!   (`a_fresh_table_at_thirty_percent_is_fine`).
//! * **Tombstones.** Evicting without compacting, then reinserting, is also
//!   fine (`evicting_without_compacting_then_reinserting`) — and the failing
//!   case reports `tombstones = 0`.
//! * **One cycle.** A single evict-compact-reinsert round is fine
//!   (`compacting_after_eviction_then_reinserting`). It takes repeated rounds.
//! * **Compaction dropping entries.** `CompactionReport::failed` is 0 and
//!   `live` accounting stays consistent throughout.
//! * **Weak keys.** `hash_key` runs a splitmix64 finalizer, and the same keys
//!   are fine in a fresh table.
//!
//! So the cause is something about the *interaction* of CLOCK eviction with
//! rebuilding, repeated. `rebuild_into` places entries by hash with an
//! unbounded probe, so it is not obviously at fault; CLOCK sweeps a contiguous
//! region, so survivors are correlated with position, and `keep` is built in
//! old-slot order. That is the leading suspicion and it is not proven.
//!
//! # Why it matters
//!
//! `shadow-store` works around it by growing the index whenever an insert is
//! refused, which always helps because rebuilding redistributes. But growth is
//! the thing the design's memory budget assumes it will not need: in a
//! 120-slot run the index grew three times, to 32,768 slots for 1,224 live
//! entries — 3.7% occupancy, against a design target of 50%. At that ratio the
//! "8 bytes per account" figure understates index memory by more than an order
//! of magnitude under eviction churn.
//!
//! Ignored rather than deleted: it documents a real defect and should start
//! passing when that defect is fixed, not be quietly forgotten.

use colored_index::{AccountRecord, ColoredIndex, Pubkey, RecordSlab};

fn key(n: u64) -> Pubkey {
    let mut k = [0u8; 32];
    k[0..8].copy_from_slice(&n.to_le_bytes());
    k
}

#[test]
#[ignore = "known defect: repeated evict+compact clusters the table; see the module docs"]
fn repeated_eviction_cycles_should_not_exhaust_the_probe_window() {
    let active = 2048usize;
    let mut idx = ColoredIndex::with_capacity(active);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);
    let slots = idx.capacity();

    let mut n = 0u64;
    for cycle in 1..=30 {
        for _ in 0..200 {
            n += 1;
            let k = key(n);
            let s = slab.insert(AccountRecord::empty(k, n)).expect("slab");
            idx.insert_resident(&k, u64::from(s), &slab)
                .unwrap_or_else(|e| {
                    panic!(
                        "cycle {cycle}: {e:?} at {} live, {} tombstones, {:.1}% of \
                         {slots} slots -- a 64-step probe found no free slot",
                        idx.len(),
                        idx.tombstone_len(),
                        idx.load_factor() * 100.0,
                    )
                });
        }
        if idx.len() > active * 75 / 100 {
            let want = idx.len() - active / 2;
            idx.sweep_clear_referenced();
            for s in &idx.evict(want) {
                if let Ok(s) = u32::try_from(*s) {
                    slab.retire(s);
                }
            }
            let report = idx.compact(&slab);
            assert_eq!(report.failed, 0, "compaction must not drop live entries");
        }
        assert_eq!(idx.capacity(), slots, "the table must not have to grow");
    }
}

/// Ruled out: a fresh table at the same load is fine.
#[test]
fn a_fresh_table_at_thirty_percent_is_fine() {
    let idx = ColoredIndex::with_capacity(2048);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);
    for n in 1..=1_300u64 {
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(s), &slab)
            .unwrap_or_else(|e| panic!("fresh table failed at n={n}: {e:?}"));
    }
    assert!(idx.load_factor() > 0.3);
}

/// Ruled out: tombstones alone do not cause it.
#[test]
fn evicting_without_compacting_then_reinserting_is_fine() {
    let idx = ColoredIndex::with_capacity(2048);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);
    for n in 1..=1_500u64 {
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(s), &slab).unwrap();
    }
    idx.sweep_clear_referenced();
    assert_eq!(idx.evict(500).len(), 500);
    for n in 10_001..=10_400u64 {
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(s), &slab)
            .unwrap_or_else(|e| panic!("post-evict insert failed at n={n}: {e:?}"));
    }
}

/// Ruled out: one cycle is fine. It takes repetition.
#[test]
fn one_evict_and_compact_cycle_is_fine() {
    let mut idx = ColoredIndex::with_capacity(2048);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);
    for n in 1..=1_600u64 {
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(s), &slab).unwrap();
    }
    idx.sweep_clear_referenced();
    for s in &idx.evict(600) {
        if let Ok(s) = u32::try_from(*s) {
            slab.retire(s);
        }
    }
    assert_eq!(idx.compact(&slab).failed, 0);
    for n in 20_001..=20_600u64 {
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).unwrap();
        idx.insert_resident(&k, u64::from(s), &slab)
            .unwrap_or_else(|e| panic!("post-compact insert failed at n={n}: {e:?}"));
    }
}

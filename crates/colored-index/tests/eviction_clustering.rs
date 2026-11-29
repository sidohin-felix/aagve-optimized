//! Eviction must not cluster the table.
//!
//! # The defect this pins
//!
//! CLOCK eviction used to take the first `want` eligible entries it found,
//! which evicts a **contiguous run of slots**. In a linear-probing table an
//! entry sits at or just after its home, so position correlates with home
//! slot — which means a contiguous eviction removes a contiguous band of the
//! *key space*, biasing the survivors into the rest of the table. Rebuilding
//! then concentrates them there, and because every eviction re-biases the
//! survivors, it compounds.
//!
//! What that looked like, on a 4096-slot table under repeated
//! evict-and-compact cycles: the longest run of slots an insert cannot use
//! grew 4 → 16 → 27 → 47 → 55 → 91, and at 91 an insert whose home landed at
//! the start of that run exhausted the 64-step probe window and failed —
//! **with the table 72% empty**.
//!
//! The control that identified it: a freshly filled table at 1,200 live
//! entries has a longest run of 15, against 91 for the churned one at 1,166.
//! Six times worse at the same occupancy, which ruled out load, tombstones,
//! the hash, and compaction dropping entries.
//!
//! One hypothesis was wrong and worth recording: that `rebuild_into`
//! reinserting in old-slot order (roughly ascending home order) was welding
//! runs together. Shuffling the reinsertion order changed the measurements by
//! nothing at all, because the problem is *which keys survive*, not the order
//! they are replaced in.
//!
//! The fix is to pace evictions across the sweep instead of taking the first
//! `want` found, so the surviving key distribution stays uniform. Runs now
//! stay in the same range as a fresh table's.
//!
//! The other tests here are the controls, kept because they are what made the
//! cause findable.

use colored_index::{AccountRecord, ColoredIndex, Pubkey, RecordSlab};

fn key(n: u64) -> Pubkey {
    let mut k = [0u8; 32];
    k[0..8].copy_from_slice(&n.to_le_bytes());
    k
}

#[test]
fn repeated_eviction_cycles_do_not_exhaust_the_probe_window() {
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
                        "cycle {cycle}: {e:?} at {} live, {} tombstones, {} occupied \
                         of {slots}, longest blocking run {}",
                        idx.len(),
                        idx.tombstone_len(),
                        idx.occupied_slots(),
                        idx.longest_blocking_run(),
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
        // The number that actually governs whether an insert succeeds. A fresh
        // table at this occupancy runs to about 15-25; the limit here is
        // generous but far below the 64-step probe window, so a regression
        // would have to be large to pass.
        let run = idx.longest_blocking_run();
        assert!(
            run < 48,
            "cycle {cycle}: longest unusable run is {run}, which is heading for \
             the 64-step probe limit at only {} live of {slots} slots",
            idx.len(),
        );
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
    eprintln!(
        "FRESH: live={} occupied={} longest_run={} load={:.3}",
        idx.len(),
        idx.occupied_slots(),
        idx.longest_blocking_run(),
        idx.load_factor()
    );
    assert!(idx.load_factor() > 0.3);
}

/// The control the clustering investigation was missing: how long are the runs
/// in a table that has only ever been inserted into, at the same occupancy as
/// the failing one? If they are just as long, the probe window is simply too
/// small and eviction is not to blame.
#[test]
fn how_long_are_the_runs_in_a_fresh_table() {
    for target in [600usize, 1000, 1200, 1400, 1600, 2000] {
        let idx = ColoredIndex::with_capacity(2048);
        let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);
        let mut inserted = 0usize;
        for n in 1..=target as u64 {
            let k = key(n);
            let s = slab.insert(AccountRecord::empty(k, n)).unwrap();
            if idx.insert_resident(&k, u64::from(s), &slab).is_err() {
                break;
            }
            inserted += 1;
        }
        eprintln!(
            "fresh target={target}: inserted={inserted} occupied={} longest_run={} load={:.3}",
            idx.occupied_slots(),
            idx.longest_blocking_run(),
            idx.load_factor()
        );
    }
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

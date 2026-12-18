//! The eviction sweep and the eviction budget must range over the same set.
//!
//! # The defect these pin
//!
//! The eviction policy in the read seam is driven by `StateStore::resident()`,
//! which is `ColoredIndex::len()` — and `len()`'s own doc says what it counts:
//!
//! > Entries that refer to something: residents, negative-cache entries and
//! > in-flight markers. Tombstones are excluded.
//!
//! `evict` did not agree. It skipped every entry for which
//! `Entry::is_resident()` was false, and that is
//! `!is_empty() && tier() == Tier::Ram` — so a `Tier::Absent` entry was passed
//! over without even being counted as a skip. Both knobs are fractions of
//! `active_accounts`:
//!
//! ```text
//! trigger:  resident >  active * 75 / 100
//! want:     resident - active * 50 / 100
//! ```
//!
//! so once the `Absent` set alone passed `active * 50 / 100` the floor was
//! arithmetically unreachable, and once it passed `active * 75 / 100` the
//! trigger was latched on: every check swept the whole table, freed whatever
//! residents had arrived since the last sweep, and returned.
//!
//! What that looked like on blockchain3 on 2026-12-18, `active_accounts` at
//! 16,777,216 so floor 8,388,608 and trigger 12,582,912:
//!
//! ```text
//! 14:47:01  freed 3,668,476  resident 12,692,946 -> 9,024,470   index 33,554,432
//! 16:25:03  freed   417,035  resident 12,589,670 -> 12,172,635  index 67,108,864
//! 16:37:57  freed   488,209  resident 13,088,275 -> 12,600,066  index 67,108,864
//! 16:52:38  freed   451,422  resident 13,492,003 -> 13,040,581  index 67,108,864
//! 17:11:23  freed   492,399  resident 13,921,192 -> 13,428,793  index 67,108,864
//! ```
//!
//! Every one of those post-sweep numbers *is* the negative cache: the sweep took
//! every clean resident there was and stopped. The 14:47 line is the tell — it
//! ran against the floor and halted 635,862 entries above it. The set grew
//! 1.83M/hour, crossed the trigger between 16:25 and 16:37, and from then the
//! read path fired 418 sweeps in 42 minutes while the node fell 1.4 slots/s
//! behind the cluster. The same shape had played out that morning and the gap
//! watchdog had restarted the node at 11:18Z.
//!
//! Two things that looked causal and were not, recorded so they are not chased
//! again:
//!
//! * **The index doubling.** It happened 2.8 hours before the collapse in both
//!   runs, and the one sweep that worked (14:47) was the one at base size. But
//!   `len() - Absent` explains every number without reference to table size, and
//!   a bigger table does not make an `Absent` entry evictable. The doubling has
//!   the same root — these entries occupy slots and lengthen probe runs, which
//!   is why `TableFull` arrived at 35.8% occupancy — but it is a sibling.
//! * **`reclaimed 0 this settle`.** That is `maintain()`'s record reclaim, and
//!   `StateStore::evict` already reclaims at the end of every shrink, so a
//!   settle that swept reports zero. All nine `reclaimed 0` settles that day
//!   were exactly the nine with a `tier shrink`.
//!
//! The fix is `Entry::is_cache_entry`: the sweep now admits `Absent` entries on
//! the same CLOCK terms as residents, so the number the policy is a fraction of
//! and the set the sweep can act on are the same number again.

use colored_index::{AccountRecord, ColoredIndex, Pubkey, RecordSlab};

fn key(n: u64) -> Pubkey {
    let mut k = [0u8; 32];
    k[0..8].copy_from_slice(&n.to_le_bytes());
    k
}

/// Exactly what `StateStoreSource::shrink` does, so these exercise the deployed
/// policy rather than a paraphrase of it.
fn shrink(
    idx: &ColoredIndex,
    slab: &RecordSlab<AccountRecord>,
    active: usize,
    floor_pct: usize,
) -> usize {
    let want = idx.len().saturating_sub(active * floor_pct / 100);
    let mut freed = idx.evict(want);
    if freed.is_empty() {
        idx.sweep_clear_referenced();
        freed = idx.evict(want);
    }
    for s in &freed {
        if let Ok(s) = u32::try_from(*s) {
            slab.retire(s);
        }
    }
    freed.len()
}

const TRIGGER_PCT: usize = 75;
const FLOOR_PCT: usize = 50;

/// The control, and the behaviour that was never in doubt.
#[test]
fn a_tier_of_only_residents_shrinks_to_the_floor() {
    let active = 4096usize;
    let idx = ColoredIndex::with_capacity(active);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);

    let mut n = 0u64;
    while idx.len() <= active * TRIGGER_PCT / 100 {
        n += 1;
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).expect("slab");
        idx.insert_resident(&k, u64::from(s), &slab)
            .expect("insert");
    }

    let before = idx.len();
    let freed = shrink(&idx, &slab, active, FLOOR_PCT);

    assert!(
        idx.len() <= active * FLOOR_PCT / 100,
        "a tier of pure residents must reach the floor: {before} -> {} \
         (freed {freed}), floor {}",
        idx.len(),
        active * FLOOR_PCT / 100,
    );
}

/// A tier that is *nothing but* negative cache must still shrink to the floor.
/// This is the case that used to free literally zero.
#[test]
fn a_tier_of_only_negative_cache_shrinks_to_the_floor() {
    let active = 4096usize;
    let floor = active * FLOOR_PCT / 100;
    let idx = ColoredIndex::with_capacity(active);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);

    let mut n = 0u64;
    while idx.len() <= active * TRIGGER_PCT / 100 {
        n += 1;
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).expect("slab");
        idx.insert_absent(&k, u64::from(s), &slab).expect("absent");
    }

    let before = idx.len();
    let freed = shrink(&idx, &slab, active, FLOOR_PCT);

    assert!(
        freed > 0,
        "the sweep took nothing at all from {before} entries"
    );
    assert!(
        idx.len() <= floor,
        "a negative cache over the trigger must come back to the floor: \
         {before} -> {} (freed {freed}), floor {floor}",
        idx.len(),
    );
}

/// The production shape: a negative cache that has grown past the trigger with
/// a small resident set on top of it. One sweep has to clear the trigger, or
/// the next read fires another one and the node never gets its slots back.
#[test]
fn one_sweep_clears_the_trigger_however_the_tier_is_composed() {
    let active = 4096usize;
    let floor = active * FLOOR_PCT / 100;
    let trigger = active * TRIGGER_PCT / 100;
    let idx = ColoredIndex::with_capacity(active);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);

    // 95% absences, 5% residents, which is roughly where blockchain3 was by
    // 17:11Z: 13,428,793 of 13,921,192.
    let mut n = 0u64;
    while idx.len() <= trigger {
        n += 1;
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).expect("slab");
        let put = if n.is_multiple_of(20) {
            idx.insert_resident(&k, u64::from(s), &slab)
        } else {
            idx.insert_absent(&k, u64::from(s), &slab)
        };
        put.expect("insert");
    }

    let before = idx.len();
    let freed = shrink(&idx, &slab, active, FLOOR_PCT);

    assert!(
        idx.len() <= floor,
        "{before} -> {} (freed {freed}) did not reach the floor {floor}",
        idx.len(),
    );
    assert!(
        idx.len() < trigger,
        "the trigger must be clear after one sweep, or the next read sweeps \
         again: {} against {trigger}",
        idx.len(),
    );
}

/// Evicting a negative-cache entry has to hand its placeholder record back, or
/// the fix trades a latched trigger for an arena leak.
#[test]
fn evicting_an_absence_frees_its_placeholder_record() {
    let active = 4096usize;
    let idx = ColoredIndex::with_capacity(active);
    let mut slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);

    let mut n = 0u64;
    while idx.len() <= active * TRIGGER_PCT / 100 {
        n += 1;
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).expect("slab");
        idx.insert_absent(&k, u64::from(s), &slab).expect("absent");
    }

    let live_before = slab.len();
    let freed = shrink(&idx, &slab, active, FLOOR_PCT);
    // Without this the rest of the test passes vacuously on the old code,
    // where `freed` is 0 and 0 slots are leaked.
    assert!(
        freed > 0,
        "the sweep took nothing, so nothing is being checked"
    );
    assert_eq!(
        slab.pending_len(),
        freed,
        "every evicted absence must have been retired: {freed} evicted",
    );
    let reclaimed = slab.reclaim();

    assert_eq!(
        reclaimed, freed,
        "every retired slot must come back: {freed} evicted, {reclaimed} \
         reclaimed",
    );
    assert_eq!(
        slab.len(),
        live_before - freed,
        "the slab must be {freed} records lighter",
    );
}

/// The guards that must survive the fix. A dirty absence is an unflushed close
/// and the index is the only record of it; an in-flight marker has a loader
/// parked behind it.
#[test]
fn a_dirty_absence_and_an_in_flight_marker_are_never_taken() {
    let active = 4096usize;
    let idx = ColoredIndex::with_capacity(active);
    let slab = RecordSlab::<AccountRecord>::with_capacity(1 << 16);

    let closed = key(1);
    let loading = key(2);
    let s1 = slab.insert(AccountRecord::empty(closed, 1)).expect("slab");
    let s2 = slab.insert(AccountRecord::empty(loading, 2)).expect("slab");
    idx.insert_absent(&closed, u64::from(s1), &slab)
        .expect("absent");
    idx.set_dirty(&closed, &slab);
    idx.mark_in_flight(&loading, u64::from(s2), &slab)
        .expect("in flight");

    // Fill past the trigger so the sweep has every reason to be greedy, then
    // ask it for everything.
    let mut n = 2u64;
    while idx.len() <= active * TRIGGER_PCT / 100 {
        n += 1;
        let k = key(n);
        let s = slab.insert(AccountRecord::empty(k, n)).expect("slab");
        idx.insert_absent(&k, u64::from(s), &slab).expect("absent");
    }
    shrink(&idx, &slab, active, FLOOR_PCT);

    assert!(
        matches!(
            idx.lookup(&closed, &slab),
            colored_index::Lookup::Absent { .. }
        ),
        "a dirty absence must survive: it is the only record of the close",
    );
    assert_eq!(
        idx.lookup(&loading, &slab),
        colored_index::Lookup::InFlight,
        "an in-flight marker must survive: a loader is parked behind it",
    );
}

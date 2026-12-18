//! The 8-byte index entry: a "colored pointer".
//!
//! Layout, from `docs/colored-pointers-mdbx-design.md`:
//!
//! ```text
//! 63 62 61 60 59 58           48 47                                   0
//! [tier][D][R][P][  fingerprint ][ slot in the record arena (48 bit)  ]
//!   2    1  1  1       11 bit                   48 bit
//! ```
//!
//! Every mutation is a single 64-bit compare-and-swap, so a reader never sees
//! a torn entry and no entry needs its own lock.
//!
//! Two representation choices the design left open:
//!
//! * **An all-zero word means empty.** A `Tier::Ram` entry whose arena slot is
//!   0 is otherwise meaningless, so zero is free to use as the empty marker.
//!   That makes a freshly zeroed allocation a valid empty table, which matters
//!   when the table is hundreds of megabytes: it can be mapped lazily rather
//!   than written once up front.
//! * **`tier = 0b11`, which the design reserves, is the tombstone.** Open
//!   addressing cannot simply blank an evicted entry without breaking the probe
//!   chains that run through it.

/// What an occupied entry refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// The account is resident in RAM; the entry points at its record.
    Ram = 0b00,
    /// The account is known not to exist on chain. A negative cache entry, so
    /// a repeated miss costs no disk read.
    Absent = 0b01,
    /// A load from the store is in flight; a reader should wait rather than
    /// start a second read for the same key.
    InFlight = 0b10,
    /// An evicted entry. Not empty: probe chains still run through it.
    Tombstone = 0b11,
}

impl Tier {
    const fn from_bits(bits: u64) -> Self {
        match bits {
            0b00 => Tier::Ram,
            0b01 => Tier::Absent,
            0b10 => Tier::InFlight,
            _ => Tier::Tombstone,
        }
    }
}

pub const TIER_SHIFT: u32 = 62;
pub const DIRTY_BIT: u64 = 1 << 61;
pub const REFERENCED_BIT: u64 = 1 << 60;
pub const PINNED_BIT: u64 = 1 << 59;

pub const FINGERPRINT_SHIFT: u32 = 48;
pub const FINGERPRINT_BITS: u32 = 11;
pub const FINGERPRINT_MASK: u64 = (1 << FINGERPRINT_BITS) - 1;

pub const ARENA_BITS: u32 = 48;
pub const ARENA_MASK: u64 = (1 << ARENA_BITS) - 1;

/// The largest arena slot an entry can address.
pub const MAX_ARENA_SLOTS: u64 = ARENA_MASK;

/// A decoded entry. `Entry` is a plain value; the table stores it as a `u64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry(pub u64);

/// The empty marker. Also the value of a zeroed allocation.
pub const EMPTY: Entry = Entry(0);

impl Entry {
    pub fn new(tier: Tier, fingerprint: u16, arena_slot: u64) -> Self {
        debug_assert!(
            u64::from(fingerprint) <= FINGERPRINT_MASK,
            "fingerprint must fit in {FINGERPRINT_BITS} bits"
        );
        debug_assert!(arena_slot <= ARENA_MASK, "arena slot must fit in 48 bits");
        Entry(
            ((tier as u64) << TIER_SHIFT)
                | ((u64::from(fingerprint) & FINGERPRINT_MASK) << FINGERPRINT_SHIFT)
                | (arena_slot & ARENA_MASK),
        )
    }

    /// A tombstone keeps the fingerprint so a probe can still skip it quickly,
    /// but refers to no record.
    pub fn tombstone(fingerprint: u16) -> Self {
        Self::new(Tier::Tombstone, fingerprint, 0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == EMPTY.0
    }

    /// The tier bits.
    ///
    /// Only meaningful on an occupied entry: an empty entry is all zeros,
    /// which decodes as `Tier::Ram`. Always check [`Entry::is_empty`] first, or
    /// use [`Entry::is_resident`], which does.
    pub fn tier(self) -> Tier {
        Tier::from_bits(self.0 >> TIER_SHIFT)
    }

    /// True when this entry points at a record in RAM.
    ///
    /// This, not `tier() == Tier::Ram`, is the test to use when scanning the
    /// table: the empty word decodes as `Tier::Ram` with a null arena slot.
    pub fn is_resident(self) -> bool {
        !self.is_empty() && self.tier() == Tier::Ram
    }

    /// True when this entry caches something the store is the authority on.
    ///
    /// `Ram` and `Absent` both qualify, and the difference between this and
    /// [`Entry::is_resident`] is the whole of what let a node fall behind the
    /// cluster on 2026-12-18. Eviction is driven by `ColoredIndex::len()`,
    /// which counts "residents, negative-cache entries and in-flight markers";
    /// the sweep used to test `is_resident`, so it could only ever take the
    /// `Ram` ones. Once the negative cache alone passed the eviction trigger,
    /// no sweep could bring the count back under it and every subsequent check
    /// swept the whole table for nothing. The two numbers have to range over
    /// the same set.
    ///
    /// Dropping an `Absent` entry is safe in a way that dropping a clean `Ram`
    /// entry is not quite: it is a cache over a fact the store already knows,
    /// so the next read for that key goes to the store, finds nothing, and
    /// re-caches. Its placeholder record is retired by the caller, the same as
    /// a resident's.
    ///
    /// `InFlight` is excluded deliberately. Another thread is mid-load behind
    /// that marker and a waiter is parked on it; taking it would strand both.
    /// They are transient and few, so they cost the sweep nothing.
    pub fn is_cache_entry(self) -> bool {
        !self.is_empty() && matches!(self.tier(), Tier::Ram | Tier::Absent)
    }

    /// True when the slot holds neither a live entry nor a tombstone.
    pub fn is_free_for_insert(self) -> bool {
        self.is_empty() || self.tier() == Tier::Tombstone
    }

    /// True when a probe may stop here: nothing was ever inserted beyond it.
    pub fn terminates_probe(self) -> bool {
        self.is_empty()
    }

    pub fn fingerprint(self) -> u16 {
        ((self.0 >> FINGERPRINT_SHIFT) & FINGERPRINT_MASK) as u16
    }

    pub fn arena_slot(self) -> u64 {
        self.0 & ARENA_MASK
    }

    pub fn is_dirty(self) -> bool {
        self.0 & DIRTY_BIT != 0
    }

    pub fn is_referenced(self) -> bool {
        self.0 & REFERENCED_BIT != 0
    }

    pub fn is_pinned(self) -> bool {
        self.0 & PINNED_BIT != 0
    }

    /// Dirty or pinned entries must survive an eviction sweep: a dirty record
    /// is the only copy of a change not yet in the store, and a pinned one is
    /// needed imminently (sysvars, or stake accounts before an epoch boundary).
    ///
    /// The whole eviction policy, in one place, over
    /// [`Entry::is_cache_entry`] rather than [`Entry::is_resident`] — see the
    /// former for why that distinction cost a node its place in the cluster.
    /// [`ColoredIndex::evict`] spells the three cases out separately because it
    /// has to count the skips and hand the referenced ones a second chance, but
    /// it admits exactly this set.
    ///
    /// [`ColoredIndex::evict`]: crate::ColoredIndex::evict
    pub fn is_evictable(self) -> bool {
        self.is_cache_entry() && !self.is_dirty() && !self.is_pinned()
    }

    pub fn with_dirty(self, on: bool) -> Self {
        Entry(if on {
            self.0 | DIRTY_BIT
        } else {
            self.0 & !DIRTY_BIT
        })
    }

    pub fn with_referenced(self, on: bool) -> Self {
        Entry(if on {
            self.0 | REFERENCED_BIT
        } else {
            self.0 & !REFERENCED_BIT
        })
    }

    pub fn with_pinned(self, on: bool) -> Self {
        Entry(if on {
            self.0 | PINNED_BIT
        } else {
            self.0 & !PINNED_BIT
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_is_exactly_eight_bytes() {
        assert_eq!(std::mem::size_of::<Entry>(), 8);
        assert_eq!(std::mem::size_of::<std::sync::atomic::AtomicU64>(), 8);
    }

    #[test]
    fn the_fields_do_not_overlap() {
        // Every field set to its maximum, then read back independently.
        let e = Entry::new(Tier::Tombstone, FINGERPRINT_MASK as u16, ARENA_MASK)
            .with_dirty(true)
            .with_referenced(true)
            .with_pinned(true);
        assert_eq!(e.tier(), Tier::Tombstone);
        assert_eq!(u64::from(e.fingerprint()), FINGERPRINT_MASK);
        assert_eq!(e.arena_slot(), ARENA_MASK);
        assert!(e.is_dirty() && e.is_referenced() && e.is_pinned());
        assert_eq!(e.0, u64::MAX, "the six fields should tile the whole word");
    }

    #[test]
    fn zero_is_empty_and_nothing_else_is() {
        assert!(EMPTY.is_empty());
        assert!(!Entry::new(Tier::Ram, 0, 1).is_empty());
        assert!(
            !Entry::new(Tier::Absent, 0, 1).is_empty(),
            "absent is a real entry"
        );
        assert!(!Entry::tombstone(0).is_empty(), "a tombstone is not empty");
    }

    #[test]
    fn flags_round_trip_without_disturbing_the_pointer() {
        let base = Entry::new(Tier::Ram, 0x7AB, 0x0000_1234_5678);
        for e in [
            base,
            base.with_dirty(true),
            base.with_referenced(true),
            base.with_pinned(true),
            base.with_dirty(true)
                .with_referenced(true)
                .with_pinned(true),
        ] {
            assert_eq!(e.arena_slot(), 0x0000_1234_5678);
            assert_eq!(e.fingerprint(), 0x7AB);
            assert_eq!(e.tier(), Tier::Ram);
        }
        let e = base.with_dirty(true).with_dirty(false);
        assert_eq!(e, base, "clearing a flag restores the original word");
    }

    #[test]
    fn an_empty_entry_is_not_a_ram_entry() {
        // The empty word is all zeros, which decodes as tier 0b00 = Ram. A
        // scan that trusted `tier()` alone would treat every unused slot as an
        // evictable resident account.
        assert_eq!(EMPTY.tier(), Tier::Ram, "this is the trap");
        assert!(!EMPTY.is_resident(), "but it is not resident");
        assert!(!EMPTY.is_evictable(), "and must never be evicted");
        assert_eq!(EMPTY.arena_slot(), 0);
    }

    #[test]
    fn clean_unpinned_cache_entries_are_evictable_whichever_tier() {
        for (tier, what) in [
            (Tier::Ram, "a resident"),
            (Tier::Absent, "a cached absence"),
        ] {
            let e = Entry::new(tier, 1, 5);
            assert!(e.is_cache_entry(), "{what} caches what the store knows");
            assert!(e.is_evictable(), "{what} may be swept");
            assert!(
                !e.with_dirty(true).is_evictable(),
                "{what}, dirty, is the only copy of the change"
            );
            assert!(
                !e.with_pinned(true).is_evictable(),
                "{what}, pinned, is needed soon"
            );
        }

        // This used to read `!Entry::new(Tier::Absent, 1, 5).is_evictable(),
        // "nothing to reclaim"`, and both halves were wrong. A negative-cache
        // entry owns a placeholder arena record carrying its key -- `Tier::Absent`
        // says so, and the seam's own ram-tier log line notes that the gap
        // between index entries and arena records "is never zero" for exactly
        // that reason -- so there is something to reclaim. And excluding it
        // from the sweep while `ColoredIndex::len()` counted it is what let
        // blockchain3 park above the eviction trigger on 2026-12-18 and fall
        // 1.4 slots/s behind the cluster until the gap watchdog restarted it.

        assert!(
            !Entry::new(Tier::InFlight, 1, 5).is_cache_entry(),
            "a loader is waiting on it"
        );
        assert!(!Entry::new(Tier::InFlight, 1, 5).is_evictable());
        assert!(!Entry::tombstone(1).is_cache_entry());
        assert!(!Entry::tombstone(1).is_evictable());
    }
}

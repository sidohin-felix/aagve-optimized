//! An 8-byte-per-entry index over the set of Solana accounts currently held in
//! RAM, as described in `docs/colored-pointers-mdbx-design.md`.
//!
//! # What this is
//!
//! Agave keeps an index entry for every account that exists on chain, in RAM.
//! The design this implements keeps an entry only for accounts that are
//! *resident*: anything else is found in the MDBX store on NVMe, whose interior
//! B+tree pages act as the index for cold state. An entry is one 64-bit word —
//! a tier, three state bits, a hash fingerprint and a 48-bit reference to the
//! record — so an active set of 50M accounts costs about 400 MB of index
//! instead of the ~100 GB Agave would spend on a billion accounts.
//!
//! # Scope
//!
//! This crate is the index only. It deliberately does not own account records.
//! The 48 bits name a slot in a record store that the caller provides through
//! [`KeyStore`], for two reasons: it keeps lock-free single-word index reads
//! honest (no lock is taken to read an entry), and it leaves the record store
//! free to be whatever the node needs — a slab, an arena, or memory mapped
//! from the store — without this crate dictating it.
//!
//! [`SlabStore`] is a straightforward store for tests and measurement. A
//! production store wants a pre-allocated slab with a free list, which needs
//! `unsafe` to hand out references without locking; that is out of scope here.
//!
//! # Concurrency
//!
//! Index entries are `AtomicU64` and every mutation is a compare-and-swap, so
//! a reader never observes a torn entry and no entry needs a lock. Lookups
//! take no locks at all. Insertion and eviction are safe to call concurrently;
//! both resolve races by retrying the CAS.
//!
//! What this crate does *not* do is make record access safe: if one thread
//! evicts an arena slot while another is reading the record in it, that is the
//! record store's problem to solve (epoch-based reclamation, or not evicting
//! while readers are live). [`ColoredIndex::evict`] returns the freed slots
//! rather than freeing them, so the caller controls that.
//!
//! # Measured
//!
//! `cargo run --release --example throughput -p colored-index`, on 8
//! homogeneous AMD EPYC-Genoa cores, 2M accounts in a 4.2M-slot table
//! (33.6 MB):
//!
//! | | |
//! | --- | --- |
//! | Entry size | 8 bytes/slot, as designed |
//! | Lookup, hit, 1 thread | 19.2M op/s (52 ns) against a lock-free store |
//! | Lookup, hit, 8 threads | 15.5M op/s aggregate |
//! | Insert | 18.7M op/s |
//! | Evict | 64.9M op/s |
//! | `take_dirty`, 4.2M slots | 17.7 ms (≈237M slots/s scanned) |
//! | `take_dirty`, nothing dirty | 0 ms — early return on the counter |
//! | `compact`, 1.8M entries | 213 ms |
//! | Fingerprint false positives | 0.033% of full-key compares |
//!
//! Two things that reading matters for:
//!
//! * **Lookups plateau rather than scale.** 19.2M → 15.5M op/s going from one
//!   thread to eight is not contention; it is random access over a 34 MB table
//!   plus the record store saturating memory bandwidth. For context, mainnet
//!   needs on the order of 10k account loads per second, so there is roughly
//!   three orders of magnitude of headroom. This is not the bottleneck.
//! * **The test store's lock costs about half the throughput** at concurrency
//!   (15.5M lock-free vs 7.1M through [`SlabStore`]'s `RwLock` at 8 threads),
//!   which is the measured reason the production record store must not take
//!   one.
//!
//! # What is not production grade yet
//!
//! Being specific, because the gaps matter more than the parts that work:
//!
//! * **No growth.** [`ColoredIndex::with_capacity`] is fixed for the life of
//!   the index. When the active set outgrows it, inserts fail with
//!   [`InsertError::TableFull`] and stay failing. Either size it for the
//!   largest active set the node will hold, or a resize path has to be added.
//! * **No production record store.** [`SlabStore`] exists for tests and the
//!   benchmark and takes a lock per access. A real one needs a pre-allocated
//!   slab handing out references without locking, which needs `unsafe` and a
//!   reclamation scheme so a slot cannot be freed under a live reader. Nobody
//!   has written it; the 48-bit slot is the interface where it plugs in.
//! * **The table-wide operations are O(capacity), not O(work).**
//!   `take_dirty`, [`ColoredIndex::sweep_clear_referenced`] and
//!   [`ColoredIndex::compact`] all scan every slot. Extrapolating the measured
//!   237M slots/s: at 50M active accounts the table is ~134M slots, so
//!   `take_dirty` costs around 0.6 s. That is fine against a 150-slot flush
//!   interval (≈60 s) and far too slow to run every slot. Flushing per slot at
//!   that scale needs a maintained dirty list instead of a scan.
//! * **Compaction needs the index quiesced.** It takes `&mut self` because
//!   entries move. 213 ms for 1.8M entries extrapolates to several seconds at
//!   50M, so it belongs between flushes, not on the replay path.
//! * **Nothing is persisted.** A restart rebuilds the index from the store.
//! * **Index memory is about double the naive figure.** The design note puts
//!   50M active accounts at ~400 MB, which is 8 bytes × 50M at 100% load. Open
//!   addressing cannot run at 100%; `with_capacity` targets ~70% and rounds up
//!   to a power of two, so 50M accounts means 2^27 slots and about 1.07 GB.
//!   Still small against the ~100 GB of RAM an Agave accounts index would
//!   take, but not 400 MB.

pub mod entry;
pub mod slab;

pub use slab::{AccountRecord, Keyed, PreImage, RecordSlab, SlabFull};

use entry::{Entry, Tier, FINGERPRINT_MASK, MAX_ARENA_SLOTS};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// A 32-byte account address.
pub type Pubkey = [u8; 32];

/// Resolves the full key for a record slot, so a fingerprint match can be
/// confirmed. The index stores no keys itself — that is the point of the
/// fingerprint.
pub trait KeyStore {
    /// The key of the record in this slot, or `None` if the slot is vacant.
    fn key_at(&self, arena_slot: u64) -> Option<Pubkey>;

    /// Tell the store the index no longer references this slot.
    ///
    /// `rebuild_into` needs this. When it drops a duplicate entry, the record
    /// that entry named becomes unreachable the moment the entry is gone, and
    /// nothing else will ever retire it: eviction only retires what the index
    /// still points at, and `reclaim` only returns slots that were retired. So
    /// a dedupe that did not call this would trade a leaked index entry for a
    /// leaked record, which is the more expensive of the two.
    ///
    /// Default no-op, so a store that does not own its slots -- or a test that
    /// does not care -- needs no implementation.
    fn retire_slot(&self, arena_slot: u64) {
        let _ = arena_slot;
    }
}

impl<T: KeyStore + ?Sized> KeyStore for &T {
    fn key_at(&self, arena_slot: u64) -> Option<Pubkey> {
        (**self).key_at(arena_slot)
    }
    fn retire_slot(&self, arena_slot: u64) {
        (**self).retire_slot(arena_slot)
    }
}

impl<T: KeyStore + ?Sized> KeyStore for std::sync::Arc<T> {
    fn key_at(&self, arena_slot: u64) -> Option<Pubkey> {
        (**self).key_at(arena_slot)
    }
    fn retire_slot(&self, arena_slot: u64) {
        (**self).retire_slot(arena_slot)
    }
}

/// The outcome of a lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Resident. Read the record at this arena slot.
    Resident {
        arena_slot: u64,
        /// Whether this entry has changed since the last flush.
        ///
        /// Reported here, rather than left to a second probe, because `put`
        /// uses it to decide whether the record it is displacing is the value
        /// that is on disk -- a clean resident entry was either read from the
        /// store or written by the last settle, so it is. A separate probe
        /// could observe a different entry than the lookup did, and getting
        /// that wrong produces a wrong lattice hash rather than a slow path.
        dirty: bool,
    },
    /// Known not to exist on chain. No store read needed — this is the
    /// negative cache doing its job.
    ///
    /// `arena_slot` holds the placeholder record that carries the key, which
    /// the entry needs for its match to be exact. Whoever replaces this entry
    /// is the last thing to reference that slot, so it must retire it: no
    /// sweep can find it afterwards, because `reclaim` only returns slots that
    /// were retired and eviction only retires what the index still points at.
    Absent { arena_slot: u64 },
    /// Another thread is already loading this key; wait rather than issue a
    /// second read for it.
    InFlight,
    /// Not in the index. The caller must read the store.
    Miss,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InsertError {
    /// Every slot in the probe sequence is occupied. The table needs to grow,
    /// or eviction needs to run.
    TableFull,
    ArenaSlotTooLarge(u64),
}

/// Counters, for validating the design's claims rather than for monitoring.
#[derive(Debug, Default)]
pub struct Stats {
    /// Slots examined across all probe sequences.
    pub probes: AtomicU64,
    /// Times a fingerprint matched and the full 32-byte key had to be fetched
    /// and compared. The fingerprint exists to keep this near the number of
    /// genuine hits; the gap is the false-positive rate.
    pub full_key_compares: AtomicU64,
    /// Full-key compares that turned out not to match — wasted work caused by
    /// an 11-bit fingerprint collision.
    pub fingerprint_false_positives: AtomicU64,
    /// Entries removed by the CLOCK sweep.
    pub evicted: AtomicU64,
    /// How many of [`Stats::evicted`] were negative-cache entries rather than
    /// residents.
    ///
    /// Split out because the ratio is the one number that says whether the
    /// tier is holding accounts or holding absences. A node that is sweeping
    /// constantly while this tracks `evicted` almost exactly has a negative
    /// cache that has eaten the budget, which is what nothing could see on
    /// 2026-12-18: the whole diagnosis had to be reconstructed from post-sweep
    /// residency across nine settles because no counter distinguished the two.
    pub evicted_absent: AtomicU64,
    /// Entries the sweep passed over because they were dirty or pinned.
    pub eviction_skips: AtomicU64,
    /// Probes that ran the whole budget without resolving. Climbing means the
    /// table is too full or clogged with tombstones; see
    /// [`ColoredIndex::needs_compaction`].
    pub probe_limit_hit: AtomicU64,
    /// Entries retired because they no longer described the slot they named.
    /// Each one was holding a slot that no key could ever use.
    pub stale_entries_cleared: AtomicU64,
    /// Stale entries left in place because they were dirty or pinned. Should
    /// be zero: a stale entry's record belongs to another account now, so a
    /// dirty one means `take_dirty` is about to write the wrong slot.
    pub stale_entries_kept: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            probes: self.probes.load(Ordering::Relaxed),
            full_key_compares: self.full_key_compares.load(Ordering::Relaxed),
            fingerprint_false_positives: self.fingerprint_false_positives.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            evicted_absent: self.evicted_absent.load(Ordering::Relaxed),
            eviction_skips: self.eviction_skips.load(Ordering::Relaxed),
            probe_limit_hit: self.probe_limit_hit.load(Ordering::Relaxed),
            stale_entries_cleared: self.stale_entries_cleared.load(Ordering::Relaxed),
            stale_entries_kept: self.stale_entries_kept.load(Ordering::Relaxed),
        }
    }
}

/// What [`ColoredIndex::compact`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionReport {
    /// Live entries rehashed into the new table.
    pub reinserted: usize,
    /// Slots reclaimed from tombstones.
    pub tombstones_dropped: usize,
    /// Entries dropped because the store no longer had their record. Non-zero
    /// means the caller freed a slot without removing its entry.
    pub dropped_missing_record: usize,
    /// Entries dropped because the record in the slot they name belongs to a
    /// different key -- orphans. Non-zero is expected on a busy node and is
    /// the number to watch: these are slots no key could use.
    pub dropped_orphans: usize,
    /// Entries dropped because another entry for the same key was already
    /// placed. These are the duplicates `put` makes when it cannot see the
    /// entry a key already has; their records are retired through
    /// [`KeyStore::retire_slot`], so this figure is also a count of arena
    /// slots handed back.
    pub dropped_duplicates: usize,
    /// Entries that could not be placed within `max_probe` of their home and
    /// were dropped. Their records are retired too. Non-zero means the table
    /// is too clustered at this size and the caller should grow it.
    pub dropped_unplaceable: usize,
    /// Dirty entries that could not be placed within `max_probe` and were put
    /// beyond it rather than dropped, because dropping one loses a write.
    /// `take_dirty` scans slots directly so the write still reaches disk, but
    /// the key is unreachable until the next rebuild. Should be zero: dirty
    /// entries are placed first precisely so that it is.
    pub stranded_dirty: usize,
    /// Entries that could not be placed. Should always be zero; non-zero means
    /// the table was over-full before compaction.
    pub failed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsSnapshot {
    pub probes: u64,
    pub full_key_compares: u64,
    pub fingerprint_false_positives: u64,
    pub evicted: u64,
    pub evicted_absent: u64,
    pub eviction_skips: u64,
    pub probe_limit_hit: u64,
    pub stale_entries_cleared: u64,
    pub stale_entries_kept: u64,
}

/// Mix a pubkey into a 64-bit hash.
///
/// Pubkeys are already close to uniform — most are ed25519 points or SHA-256
/// derived addresses — so the bucket could be taken from the raw bytes. One
/// multiply-xor round is still worth it: vanity and program-derived addresses
/// can share long prefixes, and the bucket and the fingerprint must come from
/// bits that are independent of each other, which raw-byte slicing does not
/// guarantee.
/// What [`ColoredIndex::probe_window`] found in one key's probe sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeWindow {
    /// Where the key's probe sequence starts.
    pub start: usize,
    /// The key's fingerprint, to tell a collision from clustering.
    pub fingerprint: u16,
    /// Slots looked at: `max_probe`, or fewer if an empty slot ended it.
    pub examined: usize,
    /// Slots that would have accepted the write (empty or tombstoned). A
    /// `TableFull` reported while this is non-zero is a contradiction worth
    /// chasing on its own.
    pub free: usize,
    /// How many of `free` were tombstones rather than never-used slots.
    pub tombstones: usize,
    /// Slots held by a live entry, which are the ones that block a write.
    pub occupied: usize,
    /// Distinct arena slots named by those entries.
    pub distinct_slots: usize,
    /// Distinct fingerprints among them.
    pub distinct_fingerprints: usize,
    /// The arena slot named most often, and how many entries name it. More
    /// than one is the signature of a double-retired record.
    pub worst_slot: Option<(u64, usize)>,
}

fn hash_key(key: &Pubkey) -> u64 {
    // Two 64-bit words are plenty; the rest of the key only matters for the
    // full compare.
    let a = u64::from_le_bytes(key[0..8].try_into().unwrap());
    let b = u64::from_le_bytes(key[8..16].try_into().unwrap());
    let mut h = a ^ b.rotate_left(32);
    // splitmix64 finalizer: cheap, and good enough to decorrelate the bucket
    // bits from the fingerprint bits.
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    h
}

fn fingerprint_of(hash: u64) -> u16 {
    // Top bits, so they do not overlap the bucket bits taken from the bottom.
    // Never zero, so that a fingerprint is always distinguishable in a
    // tombstone that retains it.
    let fp = ((hash >> 48) & FINGERPRINT_MASK) as u16;
    if fp == 0 {
        1
    } else {
        fp
    }
}

/// The colored-pointer index.
pub struct ColoredIndex {
    slots: Box<[AtomicU64]>,
    /// `slots.len() - 1`; the length is always a power of two.
    mask: usize,
    /// Live entries, counting tombstones, which still consume a slot.
    occupied: AtomicUsize,
    /// Live entries not counting tombstones.
    live: AtomicUsize,
    /// Slots holding a tombstone. These still cost a probe step each, so they
    /// are what makes an eviction-heavy table slow down over time.
    tombstones: AtomicUsize,
    /// Entries with the dirty bit set, so an idle flush costs nothing.
    dirty: AtomicUsize,
    /// Where the next CLOCK sweep starts.
    clock_hand: AtomicUsize,
    /// Probe sequences longer than this give up rather than scan the table.
    max_probe: usize,
    pub stats: Stats,
}

impl ColoredIndex {
    /// Build an index sized for roughly `active_accounts` residents.
    ///
    /// The table is rounded up to a power of two with room to spare: open
    /// addressing degrades sharply above about 85% load, so this targets ~70%.
    pub fn with_capacity(active_accounts: usize) -> Self {
        let len = Self::slots_for(active_accounts);
        let slots = (0..len).map(|_| AtomicU64::new(0)).collect::<Vec<_>>();
        Self {
            slots: slots.into_boxed_slice(),
            mask: len - 1,
            occupied: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            tombstones: AtomicUsize::new(0),
            dirty: AtomicUsize::new(0),
            clock_hand: AtomicUsize::new(0),
            // Long enough that a well-loaded table almost never gives up,
            // short enough that a pathological one fails fast instead of
            // walking hundreds of megabytes.
            max_probe: 64,
            stats: Stats::default(),
        }
    }

    /// Number of index slots. Memory is exactly 8 bytes times this.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Bytes of index memory.
    pub fn memory_bytes(&self) -> usize {
        self.slots.len() * std::mem::size_of::<AtomicU64>()
    }

    /// Entries that refer to something: residents, negative-cache entries and
    /// in-flight markers. Tombstones are excluded.
    pub fn len(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fraction of slots consumed, counting tombstones.
    pub fn load_factor(&self) -> f64 {
        self.occupied.load(Ordering::Relaxed) as f64 / self.slots.len() as f64
    }

    fn load(&self, i: usize) -> Entry {
        Entry(self.slots[i & self.mask].load(Ordering::Acquire))
    }

    fn cas(&self, i: usize, old: Entry, new: Entry) -> bool {
        self.slots[i & self.mask]
            .compare_exchange(old.0, new.0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Whether `e` still describes the record in the slot it names.
    ///
    /// An entry and its slot can come apart. When a key's existing entry lies
    /// beyond `max_probe` from its home, `put` cannot see it and adds a second
    /// one; the first then keeps pointing at a slot that gets retired,
    /// reclaimed and handed to another account. From that moment the entry
    /// describes nothing: the full-key compare in `probe` can never match it,
    /// `put` can never replace it (it matches by key), and `remove` and
    /// `evict` can never reach it. It just holds a slot -- and because every
    /// entry for one key shares a home and a fingerprint, those dead entries
    /// sit in one contiguous run, which is what turns them into a `TableFull`
    /// at a load factor that should be comfortable.
    ///
    /// The test is local and needs no extra read: hash the key the slot holds
    /// *now* and compare fingerprints. A genuine 11-bit fingerprint collision
    /// -- a different key's entry that our probe key happens to match --
    /// passes, because that entry does describe its slot. A vacant slot, or
    /// one holding a key whose fingerprint is not this entry's, fails.
    ///
    /// Not a race with retirement: `RecordSlab::reclaim` is what takes the
    /// record, so a retired-but-not-yet-reclaimed slot still answers with its
    /// own key.
    fn describes_its_slot(at: Option<&Pubkey>, e: Entry) -> bool {
        match at {
            Some(k) => fingerprint_of(hash_key(k)) == e.fingerprint(),
            None => false,
        }
    }

    /// Retire an entry that no longer describes its slot, so the probe that
    /// found the garbage is the one that clears it.
    ///
    /// Returns true when this call cleared it. A tombstone rather than an
    /// empty, for the usual reason: probe sequences for other keys run through
    /// here.
    ///
    /// Dirty and pinned entries are left alone and counted instead. A dirty
    /// one is still named by `take_dirty`, and clearing it under an in-flight
    /// flush would drop the slot out from under it; a pinned one is held by a
    /// reader. Both should be impossible for a stale entry, which is exactly
    /// why they are worth a counter rather than a silent skip.
    fn clear_if_stale(&self, i: usize, e: Entry, at: Option<&Pubkey>) -> bool {
        if Self::describes_its_slot(at, e) {
            return false;
        }
        if e.is_dirty() || e.is_pinned() {
            self.stats
                .stale_entries_kept
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if self.cas(i, e, Entry::tombstone(e.fingerprint())) {
            self.live.fetch_sub(1, Ordering::Relaxed);
            self.tombstones.fetch_add(1, Ordering::Relaxed);
            self.stats
                .stale_entries_cleared
                .fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Find the slot holding `key`, if any.
    ///
    /// Returns the slot index and the entry as observed. A probe stops at the
    /// first empty slot: nothing was inserted past it, because insertion also
    /// stops at the first free slot.
    fn probe(&self, key: &Pubkey, store: &impl KeyStore) -> Option<(usize, Entry)> {
        let hash = hash_key(key);
        let fp = fingerprint_of(hash);
        let start = hash as usize & self.mask;

        for step in 0..self.max_probe {
            let i = (start + step) & self.mask;
            let e = self.load(i);
            self.stats.probes.fetch_add(1, Ordering::Relaxed);

            if e.terminates_probe() {
                return None;
            }
            if e.tier() == Tier::Tombstone || e.fingerprint() != fp {
                continue;
            }
            // Fingerprint matched. Only now is the full key worth fetching:
            // that means a record read, which is the cost the fingerprint
            // exists to avoid.
            //
            // Every live tier carries a record holding its key, `Absent` and
            // `InFlight` included, precisely so this compare is exact. An
            // earlier version matched those two on the 11-bit fingerprint
            // alone, which let a colliding key be told `Absent` for an account
            // that exists — a wrong answer, not a slow path.
            self.stats.full_key_compares.fetch_add(1, Ordering::Relaxed);
            let at = store.key_at(e.arena_slot());
            if at.as_ref() == Some(key) {
                return Some((i, e));
            }
            self.stats
                .fingerprint_false_positives
                .fetch_add(1, Ordering::Relaxed);
            // Either a fingerprint collision, which is someone else's live
            // entry, or an entry that has come apart from its slot. Clearing
            // the second kind here is the cheap half of the fix: a read that
            // walks over the garbage is the only thing that reliably meets it.
            self.clear_if_stale(i, e, at.as_ref());
        }
        // Ran the whole probe budget without finding it or hitting an empty
        // slot. Worth counting: it means the table is too full or too clogged
        // with tombstones for lookups to be reliable.
        self.stats.probe_limit_hit.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Look up a key, setting the referenced bit on a hit so the CLOCK sweep
    /// gives it a second chance.
    pub fn lookup(&self, key: &Pubkey, store: &impl KeyStore) -> Lookup {
        let Some((i, e)) = self.probe(key, store) else {
            return Lookup::Miss;
        };
        match e.tier() {
            Tier::Ram => {
                // Only write when the bit is not already set.
                //
                // This matters more than it looks. A compare-and-swap is a
                // read-modify-write: it takes the cache line exclusively even
                // when the new value equals the old one. Doing that on every
                // hit made lookups writes, and eight cores writing a shared
                // 34 MB table spend their time on coherence traffic rather
                // than lookups — measured at 3x worse scaling from one thread
                // to eight. A hot entry already has the bit set, so the common
                // case now touches no cache line exclusively at all.
                //
                // Best-effort either way: if the CAS loses a race the entry was
                // just changed by someone else, and missing one referenced bit
                // only costs that entry an earlier eviction.
                if !e.is_referenced() {
                    let _ = self.cas(i, e, e.with_referenced(true));
                }
                Lookup::Resident {
                    arena_slot: e.arena_slot(),
                    dirty: e.is_dirty(),
                }
            }
            Tier::Absent => Lookup::Absent {
                arena_slot: e.arena_slot(),
            },
            Tier::InFlight => Lookup::InFlight,
            Tier::Tombstone => Lookup::Miss,
        }
    }

    /// Insert or replace an entry for `key`.
    fn put(
        &self,
        key: &Pubkey,
        make: impl Fn(u16) -> Entry,
        store: &impl KeyStore,
    ) -> Result<(), InsertError> {
        let hash = hash_key(key);
        let fp = fingerprint_of(hash);
        let start = hash as usize & self.mask;
        let new = make(fp);

        loop {
            // Replace an existing entry for the same key if there is one,
            // otherwise take the first free slot in the probe sequence.
            let mut first_free: Option<(usize, Entry)> = None;

            for step in 0..self.max_probe {
                let i = (start + step) & self.mask;
                let e = self.load(i);

                if e.is_free_for_insert() {
                    if first_free.is_none() {
                        first_free = Some((i, e));
                    }
                    if e.terminates_probe() {
                        break;
                    }
                    continue;
                }
                // Exact, for the same reason as `probe`: matching on the
                // fingerprint alone would let one key overwrite another's
                // entry.
                let at = if e.fingerprint() == fp {
                    store.key_at(e.arena_slot())
                } else {
                    None
                };
                if at.as_ref() == Some(key) {
                    // Same key: overwrite in place, but **carry the dirty bit
                    // forward**.
                    //
                    // An earlier version preserved nothing, on the reasoning
                    // that the caller decides the new flags. That lost writes:
                    // replacing the record for an account with unflushed
                    // changes cleared its dirty mark, so the change was never
                    // written and nothing said so. It also leaked the dirty
                    // counter, since the caller's follow-up `set_dirty` saw a
                    // clean entry and incremented again — a thousand updates
                    // to one account reported a thousand dirty entries.
                    //
                    // Preserving it is the safe direction: an extra flush of
                    // an account that did not need one costs a page write,
                    // whereas a missed flush loses state.
                    let replacement = if e.is_dirty() {
                        new.with_dirty(true)
                    } else {
                        new
                    };
                    if self.cas(i, e, replacement) {
                        if e.tier() == Tier::Tombstone {
                            self.live.fetch_add(1, Ordering::Relaxed);
                            self.tombstones.fetch_sub(1, Ordering::Relaxed);
                        }
                        return Ok(());
                    }
                    // Lost the race; restart the whole probe, since the table
                    // may now look different.
                    break;
                }
                // Reached only when the entry is not this key's. This is the
                // branch that creates stale entries -- the compare above
                // cannot see an entry that sits beyond `max_probe`, so the
                // insert below adds a second one and the first is orphaned --
                // which makes it the one path that has to retire the previous
                // one. Reusing the slot it frees also keeps the run from
                // growing by one on every pass.
                if e.fingerprint() == fp
                    && self.clear_if_stale(i, e, at.as_ref())
                    && first_free.is_none()
                {
                    first_free = Some((i, Entry::tombstone(e.fingerprint())));
                }
            }

            if let Some((i, e)) = first_free {
                if self.cas(i, e, new) {
                    if e.is_empty() {
                        self.occupied.fetch_add(1, Ordering::Relaxed);
                    } else {
                        // Reusing a tombstone.
                        self.tombstones.fetch_sub(1, Ordering::Relaxed);
                    }
                    self.live.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                // Someone took the slot first; try again.
                continue;
            }
            return Err(InsertError::TableFull);
        }
    }

    /// What the probe window for `key` holds, for diagnosing a `TableFull`
    /// that arrives far below the growth threshold.
    ///
    /// Probing is linear, so `TableFull` means `max_probe` consecutive slots
    /// from the key's start were occupied by live entries, none matching the
    /// key. It cannot mean a window full of tombstones: a tombstone is
    /// `is_free_for_insert`, so the first one in the sequence would have taken
    /// the write. That rules the tombstone count out as a cause, however high
    /// it is, and leaves the question of what is packing the window.
    ///
    /// Chance is not the answer either. bc2 refused writes at 13.0% occupancy
    /// and then, after doubling, at 7.6% -- and `occupancy` already counts
    /// tombstones. A run of 64 at a load of 0.13 is about 1e-56.
    ///
    /// `worst_slot` is the measurement that matters. Several entries naming
    /// one arena slot is the signature of a double-retired record: the slot
    /// holds one key's record, so every other entry naming it can never be
    /// matched by `put`, never be replaced and never be freed, and
    /// `rebuild_into` rehashes the whole set to the start position of
    /// whichever key the slot now holds -- packing one contiguous run that
    /// every subsequent grow reproduces.
    ///
    /// Read-only and lock-free, like `probe`, so concurrent writers make the
    /// counts a sample rather than a transaction. For a window wedged at
    /// `max_probe` occupied that is enough.
    pub fn probe_window(&self, key: &Pubkey) -> ProbeWindow {
        let hash = hash_key(key);
        let start = hash as usize & self.mask;

        let mut examined = 0usize;
        let mut free = 0usize;
        let mut tombstones = 0usize;
        let mut slots: Vec<u64> = Vec::with_capacity(self.max_probe);
        let mut fingerprints: Vec<u16> = Vec::with_capacity(self.max_probe);

        for step in 0..self.max_probe {
            let e = self.load((start + step) & self.mask);
            examined += 1;
            if e.is_free_for_insert() {
                free += 1;
                if e.tier() == Tier::Tombstone && !e.is_empty() {
                    tombstones += 1;
                }
                if e.terminates_probe() {
                    break;
                }
                continue;
            }
            slots.push(e.arena_slot());
            fingerprints.push(e.fingerprint());
        }

        let occupied = slots.len();
        let mut sorted = slots.clone();
        sorted.sort_unstable();
        let mut distinct_slots = sorted.clone();
        distinct_slots.dedup();
        let mut distinct_fingerprints = fingerprints;
        distinct_fingerprints.sort_unstable();
        distinct_fingerprints.dedup();

        // The arena slot named most often in the window, if any entry is
        // occupied at all.
        let mut worst_slot = None;
        let mut run_value = None;
        let mut run = 0usize;
        for v in sorted {
            if Some(v) == run_value {
                run += 1;
            } else {
                run_value = Some(v);
                run = 1;
            }
            match worst_slot {
                Some((_, best)) if best >= run => {}
                _ => worst_slot = Some((v, run)),
            }
        }

        ProbeWindow {
            start,
            fingerprint: fingerprint_of(hash),
            examined,
            free,
            tombstones,
            occupied,
            distinct_slots: distinct_slots.len(),
            distinct_fingerprints: distinct_fingerprints.len(),
            worst_slot,
        }
    }

    /// Record that `key` is resident at `arena_slot`.
    pub fn insert_resident(
        &self,
        key: &Pubkey,
        arena_slot: u64,
        store: &impl KeyStore,
    ) -> Result<(), InsertError> {
        if arena_slot > MAX_ARENA_SLOTS {
            return Err(InsertError::ArenaSlotTooLarge(arena_slot));
        }
        self.put(
            key,
            |fp| Entry::new(Tier::Ram, fp, arena_slot).with_referenced(true),
            store,
        )
    }

    /// Record that `key` does not exist on chain.
    ///
    /// `arena_slot` must hold a record whose key is `key`. A negative-cache
    /// entry therefore costs a slot, which buys exactness: matching on the
    /// 11-bit fingerprint alone would let a colliding key be told `Absent`
    /// when the account exists, and that is a wrong answer rather than a slow
    /// path.
    pub fn insert_absent(
        &self,
        key: &Pubkey,
        arena_slot: u64,
        store: &impl KeyStore,
    ) -> Result<(), InsertError> {
        if arena_slot > MAX_ARENA_SLOTS {
            return Err(InsertError::ArenaSlotTooLarge(arena_slot));
        }
        self.put(key, |fp| Entry::new(Tier::Absent, fp, arena_slot), store)
    }

    /// Mark `key` absent, but only if its entry still points at `arena_slot`.
    ///
    /// The unconditional [`ColoredIndex::insert_absent`] is right for a caller
    /// that holds the store exclusively: whatever it last saw is still true.
    /// A flush that runs under a shared borrow does not have that guarantee --
    /// an account closed at the slot being settled can be created again, by a
    /// concurrent `put`, before the settle's transaction commits. That `put`
    /// allocates its own arena slot and marks it dirty, so the new value is
    /// safely on its way to the store; but installing the negative-cache entry
    /// over the top of it would make the index answer "no such account" for an
    /// account that exists, until the next flush happened to clear it. A wrong
    /// answer, not a slow path -- the same distinction `insert_absent`'s own
    /// doc comment draws about fingerprints.
    ///
    /// So the slot the caller flushed is the precondition, checked in the same
    /// compare-and-swap that installs the entry. Returns false when the entry
    /// has moved on, which means a newer write owns the key and the caller
    /// should leave it alone.
    pub fn insert_absent_if_at(
        &self,
        key: &Pubkey,
        arena_slot: u64,
        store: &impl KeyStore,
    ) -> bool {
        if arena_slot > MAX_ARENA_SLOTS {
            return false;
        }
        loop {
            let Some((i, e)) = self.probe(key, store) else {
                return false;
            };
            if e.arena_slot() != arena_slot {
                return false;
            }
            let new = Entry::new(Tier::Absent, e.fingerprint(), arena_slot);
            if new == e {
                return true;
            }
            if self.cas(i, e, new) {
                // `take_dirty` cleared the bit before the flush, so an entry
                // the flush is settling is clean and the counter needs no
                // adjustment. Guard it anyway: `restore_dirty` after a failed
                // flush can re-mark one, and a dirty count that drifts is how
                // the index decides it has nothing to flush.
                if e.is_dirty() {
                    self.dirty.fetch_sub(1, Ordering::Relaxed);
                }
                return true;
            }
        }
    }

    /// Claim the right to load `key`, so concurrent readers wait instead of
    /// issuing duplicate store reads.
    ///
    /// `arena_slot` must already hold the key; the loader fills in the rest of
    /// the record and then calls [`ColoredIndex::insert_resident`] with the
    /// same slot. Carrying the key is what stops a fingerprint collision from
    /// making an unrelated reader wait on a load that will never arrive.
    pub fn mark_in_flight(
        &self,
        key: &Pubkey,
        arena_slot: u64,
        store: &impl KeyStore,
    ) -> Result<(), InsertError> {
        if arena_slot > MAX_ARENA_SLOTS {
            return Err(InsertError::ArenaSlotTooLarge(arena_slot));
        }
        self.put(key, |fp| Entry::new(Tier::InFlight, fp, arena_slot), store)
    }

    /// Set or clear a flag on an existing entry. Returns false if the key is
    /// not indexed.
    fn update_flag(&self, key: &Pubkey, store: &impl KeyStore, f: impl Fn(Entry) -> Entry) -> bool {
        loop {
            let Some((i, e)) = self.probe(key, store) else {
                return false;
            };
            let new = f(e);
            if new == e || self.cas(i, e, new) {
                return true;
            }
        }
    }

    /// Mark a resident account as changed since the last flush. Dirty entries
    /// are pinned in RAM until flushed: the record is the only copy.
    ///
    /// Idempotent — marking an already-dirty entry is a no-op, which is what
    /// makes a hot account cost one page write per flush interval rather than
    /// one per slot.
    pub fn set_dirty(&self, key: &Pubkey, store: &impl KeyStore) -> bool {
        loop {
            let Some((i, e)) = self.probe(key, store) else {
                return false;
            };
            if e.is_dirty() {
                return true;
            }
            if self.cas(i, e, e.with_dirty(true)) {
                self.dirty.fetch_add(1, Ordering::Relaxed);
                return true;
            }
        }
    }

    /// Clear one entry's dirty bit, for a caller that writes accounts
    /// individually rather than in a batch.
    pub fn clear_dirty(&self, key: &Pubkey, store: &impl KeyStore) -> bool {
        loop {
            let Some((i, e)) = self.probe(key, store) else {
                return false;
            };
            if !e.is_dirty() {
                return true;
            }
            if self.cas(i, e, e.with_dirty(false)) {
                self.dirty.fetch_sub(1, Ordering::Relaxed);
                return true;
            }
        }
    }

    /// Exempt an account from eviction — sysvars, hot programs, or stake
    /// accounts in the slots before an epoch boundary.
    pub fn set_pinned(&self, key: &Pubkey, store: &impl KeyStore, pinned: bool) -> bool {
        self.update_flag(key, store, |e| e.with_pinned(pinned))
    }

    /// Take the dirty set: collect every dirty entry's arena slot and clear
    /// its dirty bit in the same atomic step.
    ///
    /// This is the only correct way to drive a flush, and it replaces an
    /// earlier pair of `dirty_slots()` + `clear_all_dirty()` calls that could
    /// **lose an account write**. Between collecting the slots and clearing
    /// the bits, replay could dirty an account again; the blanket clear then
    /// wiped that mark, so the second change was never written to the store
    /// and no error was reported anywhere. Clearing as part of the same
    /// compare-and-swap closes the window: a change made during the flush
    /// leaves the entry dirty and is picked up by the next one.
    ///
    /// If the flush itself fails, hand the slots back with
    /// [`ColoredIndex::restore_dirty`], or those changes stay only in RAM.
    ///
    /// Cost is a scan of the whole table, so it is O(capacity), not O(dirty) —
    /// about 400 MB of sequential reads at 50M active accounts. It returns
    /// immediately when nothing is dirty, so an idle flush interval is free.
    #[must_use = "the returned slots must be written to the store, or restored"]
    pub fn take_dirty(&self) -> Vec<u64> {
        let mut out = Vec::new();
        if self.dirty.load(Ordering::Relaxed) == 0 {
            return out;
        }
        for i in 0..self.slots.len() {
            loop {
                let e = self.load(i);
                if !e.is_resident() || !e.is_dirty() {
                    break;
                }
                if self.cas(i, e, e.with_dirty(false)) {
                    self.dirty.fetch_sub(1, Ordering::Relaxed);
                    out.push(e.arena_slot());
                    break;
                }
                // Lost a race on this slot; re-read and decide again.
            }
        }
        out
    }

    /// Re-mark slots as dirty after a failed flush.
    ///
    /// Takes slots rather than keys because that is what [`take_dirty`]
    /// returned. An entry evicted in between is skipped: eviction only touches
    /// clean entries, so a slot that is no longer resident was reclaimed by
    /// the caller and its record is gone.
    ///
    /// [`take_dirty`]: ColoredIndex::take_dirty
    pub fn restore_dirty(&self, slots: &[u64]) -> usize {
        let wanted: std::collections::HashSet<u64> = slots.iter().copied().collect();
        let mut restored = 0;
        for i in 0..self.slots.len() {
            loop {
                let e = self.load(i);
                if !e.is_resident() || e.is_dirty() || !wanted.contains(&e.arena_slot()) {
                    break;
                }
                if self.cas(i, e, e.with_dirty(true)) {
                    self.dirty.fetch_add(1, Ordering::Relaxed);
                    restored += 1;
                    break;
                }
            }
        }
        restored
    }

    /// How many entries are dirty. Exact under a quiescent table, and a close
    /// estimate under concurrent writes.
    pub fn dirty_len(&self) -> usize {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Clear the referenced bit on every evictable entry, without evicting
    /// anything.
    ///
    /// This is the aging half of CLOCK on its own. [`ColoredIndex::evict`]
    /// does it inline as the hand passes, which is enough in steady state;
    /// running it separately is useful when the active set should be aged on a
    /// timer rather than only under memory pressure. Returns how many entries
    /// had the bit set.
    ///
    /// Ranges over exactly what [`ColoredIndex::evict`] can take, negative-cache
    /// entries included. It has to: this is the second chance `shrink` reaches
    /// for when a pass frees nothing, so an entry this skips is an entry the
    /// retry cannot help either.
    pub fn sweep_clear_referenced(&self) -> usize {
        let mut cleared = 0;
        for i in 0..self.slots.len() {
            loop {
                let e = self.load(i);
                if !e.is_cache_entry() || !e.is_referenced() {
                    break;
                }
                if self.cas(i, e, e.with_referenced(false)) {
                    cleared += 1;
                    break;
                }
            }
        }
        cleared
    }

    /// Evict up to `want` clean, unpinned cache entries, CLOCK-style.
    ///
    /// Each pass clears the referenced bit on entries that have it and evicts
    /// entries that do not — the second-chance rule. Dirty and pinned entries
    /// are skipped entirely. Returns the arena slots that are now free; the
    /// caller is responsible for reclaiming them, because only it knows
    /// whether a reader still holds a reference.
    ///
    /// "Cache entries", not "residents": this takes `Absent` entries as well as
    /// `Ram` ones, because [`ColoredIndex::len`] — the number the eviction
    /// policy is a fraction of — counts both. See [`Entry::is_cache_entry`] for
    /// what went wrong while it did not.
    ///
    /// No preference between the two tiers, and that is the point rather than
    /// an omission. CLOCK already keeps what is being used, and the sweep
    /// visits the table uniformly, so each tier loses entries in proportion to
    /// how much of the table it holds and how cold it is. A negative cache that
    /// has grown to 96% of the entries therefore absorbs 96% of the evictions
    /// without anything having to say so.
    pub fn evict(&self, want: usize) -> Vec<u64> {
        let mut freed = Vec::new();
        if want == 0 {
            return freed;
        }
        let n = self.slots.len();
        // Two passes over the table at most: one to clear referenced bits, one
        // to evict what is still unreferenced. Beyond that, everything left is
        // dirty or pinned and no amount of sweeping will help.
        let budget = n.saturating_mul(2);
        let mut hand = self.clock_hand.load(Ordering::Relaxed);

        // The hand strides rather than steps, which is load-bearing.
        //
        // Advancing by one and taking the first `want` eligible entries evicts
        // a *contiguous run of slots*. In a linear-probing table an entry sits
        // at or just after its home, so position correlates with home slot —
        // so a contiguous eviction removes a contiguous band of the *key
        // space*, biasing the survivors into the rest of the table. Rebuilding
        // concentrates them there, and because each eviction re-biases the
        // survivors, it compounds.
        //
        // Measured on a 4096-slot table: a freshly filled table at 1,200 live
        // entries has a longest unusable run of 15, while the same table after
        // repeated evict-and-compact cycles reached 91 at 1,166 live — six
        // times worse at the same occupancy, past the 64-step probe window, so
        // inserts failed with the table 72% empty.
        //
        // An odd stride is coprime with a power-of-two table, so one pass
        // still visits every slot exactly once — CLOCK's second-chance
        // semantics are untouched — but consecutive visits land far apart, so
        // the entries taken are spread across the key space.
        const STRIDE: usize = 0x9E37_79B9_7F4A_7C15_u64 as usize;

        for _ in 0..budget {
            if freed.len() >= want {
                break;
            }
            let i = hand & self.mask;
            hand = hand.wrapping_add(STRIDE);

            let e = self.load(i);
            // `is_cache_entry`, not `tier() == Ram`: an empty slot is all zeros,
            // which decodes as tier Ram with a null arena slot, and a negative
            // cache entry is as evictable as a resident.
            if !e.is_cache_entry() {
                continue;
            }
            // A dirty `Absent` entry is a close that has not been flushed, so
            // the same rule covers it: the index is the only record that the
            // account is gone.
            if e.is_dirty() || e.is_pinned() {
                self.stats.eviction_skips.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if e.is_referenced() {
                // Second chance: survive this pass, but not the next. Note
                let _ = self.cas(i, e, e.with_referenced(false));
                continue;
            }
            // Leave a tombstone rather than an empty slot: probe sequences for
            // other keys may run through here.
            if self.cas(i, e, Entry::tombstone(e.fingerprint())) {
                self.live.fetch_sub(1, Ordering::Relaxed);
                self.tombstones.fetch_add(1, Ordering::Relaxed);
                self.stats.evicted.fetch_add(1, Ordering::Relaxed);
                if e.tier() == Tier::Absent {
                    self.stats.evicted_absent.fetch_add(1, Ordering::Relaxed);
                }
                freed.push(e.arena_slot());
            }
        }

        self.clock_hand.store(hand, Ordering::Relaxed);
        freed
    }

    /// Tombstones currently occupying slots.
    pub fn tombstone_len(&self) -> usize {
        self.tombstones.load(Ordering::Relaxed)
    }

    /// True when tombstones have grown enough to be worth compacting.
    ///
    /// An eviction-heavy table does not reclaim slots: eviction leaves a
    /// tombstone so that probe sequences running through that slot still
    /// work. Over a long run those accumulate until probes hit the limit and
    /// lookups start missing entries that are present, which shows up as
    /// `probe_limit_hit` climbing and inserts failing with `TableFull` while
    /// `len()` is still small. Compaction is the only way out.
    ///
    /// The threshold is a quarter of capacity, chosen so compaction runs long
    /// before probe lengths matter rather than as a cliff.
    /// The longest run of consecutive slots that an insert cannot use.
    ///
    /// This, not the load factor, is what decides whether an insert succeeds:
    /// linear probing gives up after `max_probe` steps, so a run longer than
    /// that refuses any key whose home slot falls at its start — however empty
    /// the rest of the table is. A table can report 28% load and still be
    /// unusable.
    ///
    /// Counts only slots that are *not* free for insert, so tombstones do not
    /// count: a probe can take one.
    ///
    /// O(capacity), and wraps around the end of the table, so a run spanning
    /// the array's end is measured as one run rather than two.
    pub fn longest_blocking_run(&self) -> usize {
        let n = self.slots.len();
        if n == 0 {
            return 0;
        }
        // Where to start so a wrapping run is not split: the first free slot.
        let start = (0..n).find(|i| self.load(*i).is_free_for_insert());
        let Some(start) = start else {
            return n;
        };
        let mut longest = 0usize;
        let mut current = 0usize;
        for step in 0..n {
            let i = (start + step) & self.mask;
            if self.load(i).is_free_for_insert() {
                current = 0;
            } else {
                current += 1;
                longest = longest.max(current);
            }
        }
        longest
    }

    /// Slots holding anything at all, tombstones included.
    pub fn occupied_slots(&self) -> usize {
        (0..self.slots.len())
            .filter(|i| !self.load(*i).is_empty())
            .count()
    }

    pub fn needs_compaction(&self) -> bool {
        self.tombstones.load(Ordering::Relaxed) > self.slots.len() / 4
    }

    /// Rebuild the table, dropping every tombstone.
    ///
    /// Takes `&mut self` deliberately: this is not safe to run concurrently
    /// with lookups, because entries move. The caller has to quiesce the
    /// index — between flushes is the natural point, and the whole table is
    /// rewritten so it is O(capacity) with no allocation beyond one slot
    /// array.
    ///
    /// Every live entry's key is re-read from the store to recompute its
    /// bucket. An entry whose record has vanished from the store is dropped;
    /// that can only happen if the caller freed a slot without removing its
    /// entry, which is a bug on their side, so the count is returned rather
    /// than hidden.
    pub fn compact(&mut self, store: &impl KeyStore) -> CompactionReport {
        let len = self.slots.len();
        self.rebuild_into(store, len)
    }

    /// Double the table and rehash into it.
    ///
    /// Without this the index is a dead end: `with_capacity` fixes the table
    /// for life, and once the active set outgrows it every insert fails with
    /// [`InsertError::TableFull`] and keeps failing. An account set that grows
    /// is the normal case, so a node had no way forward.
    ///
    /// Same constraint as [`ColoredIndex::compact`]: `&mut self`, because
    /// every entry moves. Cost is a rehash of the whole table, measured at
    /// 213 ms for 1.8M entries, so this belongs between flushes.
    pub fn grow(&mut self, store: &impl KeyStore) -> CompactionReport {
        let len = self.slots.len().saturating_mul(2);
        self.rebuild_into(store, len)
    }

    /// Grow so that the live set sits at roughly `TARGET_LOAD`, rounding up to
    /// a power of two. Useful when the active set has jumped and doubling once
    /// would not be enough.
    pub fn grow_to_hold(
        &mut self,
        store: &impl KeyStore,
        active_accounts: usize,
    ) -> CompactionReport {
        let wanted = Self::slots_for(active_accounts);
        let len = wanted.max(self.slots.len());
        self.rebuild_into(store, len)
    }

    /// Load factor at which growth is due.
    ///
    /// Measured, not guessed: with `max_probe` at 64, linear probing starts
    /// refusing inserts between 63% and 71% load depending on table size
    /// (`cargo run --release --example loadtest -p colored-index`), converging
    /// on about 63% at scale. 55% leaves room to grow before that, and sits
    /// above [`TARGET_LOAD`] so a freshly sized table does not immediately ask
    /// to grow.
    pub const GROWTH_LOAD_PERCENT: usize = 55;

    /// Load factor [`ColoredIndex::with_capacity`] sizes for.
    ///
    /// 50%, which is why the multiplier below is 2. An earlier version aimed
    /// at 70% — the same figure as the measured insert-failure point, so a
    /// table sized for `n` entries could refuse an insert before reaching `n`.
    /// For an active set of 50M this costs nothing: both 50M × 2 and
    /// 50M × 10/7 round up to the same 2^27 slots.
    pub const TARGET_LOAD_PERCENT: usize = 50;

    /// True when the table is full enough that growth is due.
    ///
    /// Tombstones are excluded deliberately — they are
    /// [`ColoredIndex::needs_compaction`]'s business, and compacting is far
    /// cheaper than growing when they are what is filling the table.
    pub fn needs_growth(&self) -> bool {
        self.live.load(Ordering::Relaxed) * 100 > self.slots.len() * Self::GROWTH_LOAD_PERCENT
    }

    /// Slot count for an expected active set, at the target load factor.
    fn slots_for(active_accounts: usize) -> usize {
        active_accounts
            .saturating_mul(100 / Self::TARGET_LOAD_PERCENT)
            .next_power_of_two()
            .max(16)
    }

    /// Rehash every live entry into a table of `new_len` slots, dropping
    /// tombstones. `new_len` is rounded up to a power of two, because the
    /// probe arithmetic uses a mask.
    /// How much a duplicate entry deserves to be the one that survives.
    ///
    /// An unflushed write outranks everything -- losing one is a wrong lattice
    /// hash, not a slow path. Below that, `Ram` outranks `InFlight`, which
    /// outranks `Absent`: answering "no such account" for an account that is
    /// resident would be a wrong answer, and `Absent` is the only tier that can
    /// produce one.
    fn survivor_rank(e: Entry) -> u8 {
        let tier = match e.tier() {
            Tier::Ram => 4,
            Tier::InFlight => 2,
            Tier::Absent => 1,
            Tier::Tombstone => 0,
        };
        if e.is_dirty() {
            8 + tier
        } else {
            tier
        }
    }

    fn rebuild_into(&mut self, store: &impl KeyStore, new_len: usize) -> CompactionReport {
        let new_len = new_len.next_power_of_two().max(16);
        let len = self.slots.len();
        let mut keep: Vec<Entry> = Vec::with_capacity(self.live.load(Ordering::Relaxed));
        let mut dropped_missing_record = 0usize;
        let mut dropped_orphans = 0usize;
        let mut tombstones_dropped = 0usize;

        for i in 0..len {
            let e = self.load(i);
            if e.is_empty() {
                continue;
            }
            if e.tier() == Tier::Tombstone {
                tombstones_dropped += 1;
                continue;
            }
            // The record in the slot has to be the one this entry describes,
            // which `describes_its_slot` tests by fingerprint. If it is not,
            // the entry and its slot came apart -- the slot was retired,
            // reclaimed and handed to another account -- and nothing can ever
            // match this entry again.
            //
            // Dropping it HERE is what catches the cold ones. `clear_if_stale`
            // on the read paths only meets an orphan when something probes for
            // its own key, and a key touched once and never again is never
            // probed again, so its orphan is immortal on those paths.
            //
            // It also has to happen before the reinsert below, which rehashes
            // an entry by the key its slot holds *now*: a surviving orphan is
            // welded into that key's run, so the run is rebuilt rather than
            // broken up. That is why doubling the table did not help.
            //
            // A dirty orphan is dropped too, which is safe only because this
            // runs at a quiesce point under `&mut self`: no flush is in flight,
            // and `dirty` is recomputed below from the entries that survive.
            match store.key_at(e.arena_slot()) {
                Some(k) if Self::describes_its_slot(Some(&k), e) => keep.push(e),
                Some(_) => dropped_orphans += 1,
                None => dropped_missing_record += 1,
            }
        }

        // A fresh array, so growth and compaction are the same code path.
        // Reusing the old one in place is not possible when the size changes,
        // and clearing it first would be wrong anyway: entries must be read
        // out before anything is overwritten.
        if new_len != len {
            let fresh: Vec<AtomicU64> = (0..new_len).map(|_| AtomicU64::new(0)).collect();
            self.slots = fresh.into_boxed_slice();
            self.mask = new_len - 1;
        } else {
            for slot in self.slots.iter() {
                slot.store(0, Ordering::Relaxed);
            }
        }
        let len = new_len;

        let mut dirty = 0usize;
        let mut reinserted = 0usize;
        let mut failed = 0usize;
        let mut dropped_duplicates = 0usize;
        let mut dropped_unplaceable = 0usize;
        let mut stranded_dirty = 0usize;

        // Best entry per key first. Two things depend on the order: an entry
        // that matters most gets the pick of the places within reach, and when
        // a key turns out to have duplicates the survivor is the right one.
        keep.sort_by_key(|e| std::cmp::Reverse(Self::survivor_rank(*e)));

        // Never place an entry where a later probe cannot reach it.
        //
        // This is the invariant the whole defect came from. `probe` and `put`
        // both walk `max_probe` steps from a key's home and no further, while
        // this loop used to walk the entire table. An entry placed beyond the
        // budget is invisible to both -- so `put`, seeing no entry for a key
        // that has one, allocates a second record, adds a second entry, and
        // never retires the first, because the retire is guarded by the same
        // lookup that just missed. One extra entry and one leaked record per
        // write, and since every entry for one key shares a home and a
        // fingerprint they pile into a single run. That is what refused an
        // insert at bucket 336815 on 2026-12-15, twice, at 22% occupancy.
        //
        // A table shorter than the budget is covered completely by a probe
        // that wraps, so the budget is capped at its length.
        let budget = self.max_probe.min(len);

        'entries: for e in keep {
            // Safe to unwrap the key: presence was checked above and we hold
            // &mut self, so nothing has changed since.
            let key = match store.key_at(e.arena_slot()) {
                Some(k) => k,
                None => {
                    dropped_missing_record += 1;
                    continue;
                }
            };
            let hash = hash_key(&key);
            let fp = fingerprint_of(hash);
            let start = hash as usize & self.mask;
            for step in 0..budget {
                let i = (start + step) & self.mask;
                let placed = self.load(i);
                if placed.is_empty() {
                    self.slots[i].store(e.0, Ordering::Relaxed);
                    if e.is_dirty() {
                        dirty += 1;
                    }
                    reinserted += 1;
                    continue 'entries;
                }
                // An entry for this same key is already placed, so this one is
                // a duplicate. Both describe their slots truthfully, which is
                // why no orphan check can see them and why this is the only
                // place that can tell: here the key is in hand and the run is
                // being walked from its home anyway. The fingerprint compare
                // gates the key fetch, as everywhere else.
                if placed.fingerprint() == fp
                    && store.key_at(placed.arena_slot()).as_ref() == Some(&key)
                {
                    // Which of the two survives is a correctness question, not
                    // a tidiness one: a key can hold a `Ram` entry and an
                    // `Absent` one at the same time once stranding has let a
                    // second entry in, and keeping the `Absent` would answer
                    // "no such account" for an account that exists. The sort
                    // above already placed the better one first, so this is
                    // belt and braces -- and cheap.
                    if Self::survivor_rank(e) > Self::survivor_rank(placed) {
                        self.slots[i].store(e.0, Ordering::Relaxed);
                        if e.is_dirty() {
                            dirty += 1;
                        }
                        if placed.is_dirty() {
                            dirty -= 1;
                        }
                        store.retire_slot(placed.arena_slot());
                    } else {
                        store.retire_slot(e.arena_slot());
                    }
                    dropped_duplicates += 1;
                    continue 'entries;
                }
            }
            // Nowhere within reach. Dropping a clean entry costs nothing: the
            // record is on disk and the next read brings it back. Dropping a
            // dirty one loses a write, so that one goes out of reach instead
            // and is reported -- `take_dirty` scans slots directly, so the
            // write still reaches disk even while the key does not.
            if e.is_dirty() {
                for step in budget..len {
                    let i = (start + step) & self.mask;
                    if self.slots[i].load(Ordering::Relaxed) == 0 {
                        self.slots[i].store(e.0, Ordering::Relaxed);
                        dirty += 1;
                        reinserted += 1;
                        stranded_dirty += 1;
                        continue 'entries;
                    }
                }
                failed += 1;
            } else {
                store.retire_slot(e.arena_slot());
                dropped_unplaceable += 1;
            }
        }

        self.occupied.store(reinserted, Ordering::Relaxed);
        self.live.store(reinserted, Ordering::Relaxed);
        self.tombstones.store(0, Ordering::Relaxed);
        self.dirty.store(dirty, Ordering::Relaxed);
        self.clock_hand.store(0, Ordering::Relaxed);
        // One counter for orphans however they were retired, so the figure
        // means the same thing whichever path found them.
        self.stats
            .stale_entries_cleared
            .fetch_add(dropped_orphans as u64, Ordering::Relaxed);

        CompactionReport {
            reinserted,
            tombstones_dropped,
            dropped_missing_record,
            dropped_orphans,
            dropped_duplicates,
            dropped_unplaceable,
            stranded_dirty,
            failed,
        }
    }

    /// Remove an entry outright, leaving a tombstone. Returns the freed arena
    /// slot if it was resident.
    pub fn remove(&self, key: &Pubkey, store: &impl KeyStore) -> Option<u64> {
        loop {
            let (i, e) = self.probe(key, store)?;
            let slot = if e.tier() == Tier::Ram {
                Some(e.arena_slot())
            } else {
                None
            };
            if e.is_dirty() {
                self.dirty.fetch_sub(1, Ordering::Relaxed);
            }
            if self.cas(i, e, Entry::tombstone(e.fingerprint())) {
                self.live.fetch_sub(1, Ordering::Relaxed);
                self.tombstones.fetch_add(1, Ordering::Relaxed);
                return slot;
            }
        }
    }
}

impl std::fmt::Debug for ColoredIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColoredIndex")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .field("tombstones", &self.tombstone_len())
            .field("dirty", &self.dirty_len())
            .field("load_factor", &self.load_factor())
            .field("memory_bytes", &self.memory_bytes())
            .finish()
    }
}

/// The index is shared across replay threads by reference, so these have to
/// hold. They are structural: every field is an atomic or a plain integer, and
/// nothing is a raw pointer. Asserting it means a future field that breaks the
/// property fails the build instead of quietly invalidating the crate docs.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ColoredIndex>();
    assert_send_sync::<Stats>();
    assert_send_sync::<SlabStore>();
    assert_send_sync::<RecordSlab<AccountRecord>>();
};

/// A simple record store, for tests and measurement.
///
/// Records are appended and never moved, and freed slots are reused from a
/// free list. It takes a lock on every access, which a production store must
/// not do — see the crate docs.
#[derive(Debug, Default)]
pub struct SlabStore {
    inner: std::sync::RwLock<SlabInner>,
}

#[derive(Debug, Default)]
struct SlabInner {
    keys: Vec<Option<Pubkey>>,
    free: Vec<u64>,
}

impl SlabStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate a slot for `key`. Slot 0 is never handed out, because an
    /// all-zero entry word means empty.
    pub fn alloc(&self, key: Pubkey) -> u64 {
        let mut inner = self.inner.write().unwrap();
        if let Some(slot) = inner.free.pop() {
            inner.keys[slot as usize] = Some(key);
            return slot;
        }
        if inner.keys.is_empty() {
            inner.keys.push(None); // burn slot 0
        }
        inner.keys.push(Some(key));
        (inner.keys.len() - 1) as u64
    }

    pub fn free(&self, slot: u64) {
        let mut inner = self.inner.write().unwrap();
        if let Some(entry) = inner.keys.get_mut(slot as usize) {
            if entry.take().is_some() {
                inner.free.push(slot);
            }
        }
    }

    pub fn live(&self) -> usize {
        let inner = self.inner.read().unwrap();
        inner.keys.iter().filter(|k| k.is_some()).count()
    }
}

impl KeyStore for SlabStore {
    fn key_at(&self, arena_slot: u64) -> Option<Pubkey> {
        self.inner
            .read()
            .unwrap()
            .keys
            .get(arena_slot as usize)
            .copied()
            .flatten()
    }

    /// Frees it outright. A production slab defers this to its next `reclaim`
    /// because a reader may still hold the slot; this one has no readers to
    /// protect, and freeing here is what lets a test see the record go.
    fn retire_slot(&self, arena_slot: u64) {
        self.free(arena_slot);
    }
}

#[cfg(test)]
mod duplicate_entries {
    //! What the bc2 `TableFull` of 2026-12-15 actually is.
    //!
    //! # The defect these pin
    //!
    //! bc2 refused an insert twice, on two different binaries, with a window
    //! that was identical both times:
    //!
    //! ```text
    //! 15:56:48  start: 336815, fingerprint: 459, occupied: 64,
    //!           distinct_slots: 64, distinct_fingerprints: 9
    //! 17:34:18  start: 336815, fingerprint: 459, occupied: 64,
    //!           distinct_slots: 64, distinct_fingerprints: 9
    //! ```
    //!
    //! The second run carried the orphan fix, and the compaction it ran first
    //! reported **0 orphaned entries and 0 tombstones**. So the run is not made
    //! of orphans: every entry in it still describes the slot it names.
    //!
    //! Nine fingerprints across 64 entries is the tell. Every entry for one key
    //! shares a home and a fingerprint, so nine fingerprints means roughly nine
    //! *keys* holding about seven entries each -- not 64 keys, which would give
    //! about 63 distinct fingerprints.
    //!
    //! The entries are duplicates, and they are legitimate: each one names its
    //! own arena record, and every one of those records holds that same key.
    //! `put` makes them. It looks the key up first, and `lookup` goes through
    //! `probe`, which gives up after `max_probe` steps. When a key's entry sits
    //! beyond that from its home, the lookup misses, so `previous` is `None` --
    //! and `put` then allocates a *fresh* record, inserts a *second* entry, and
    //! never retires the first, because retiring is guarded by that same
    //! `previous`. One more entry and one more leaked record per write.
    //!
    //! `rebuild_into` is what strands the first entry: its reinsert loop runs
    //! `for step in 0..len`, the whole table, while `probe` and `put` are both
    //! capped at `max_probe`. A rebuild can therefore place an entry where no
    //! later lookup can reach it.
    //!
    //! Growing cannot clear it -- the entries for one key share a home, so a
    //! rehash re-forms the same run at the same bucket, which is why 336815
    //! came back after the table doubled to 67,108,864 slots.
    //!
    //! This is a different defect from the one `tests/stale_entries.rs` pins.
    //! That one is an entry whose slot was recycled to *another* account, which
    //! `describes_its_slot` can see. This one cannot be seen that way: both
    //! entries are telling the truth.

    use super::*;

    /// The `nth` key (0-based) whose home is `home` and whose fingerprint is
    /// not `avoid`, so a filler never looks like the key under test.
    fn key_at_home(mask: usize, home: usize, nth: usize, avoid: Option<u16>) -> Pubkey {
        let mut seen = 0usize;
        for n in 1u64..u64::MAX {
            let mut k = [0u8; 32];
            let mut h = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            h ^= h >> 29;
            h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            h ^= h >> 32;
            k[0..8].copy_from_slice(&h.to_le_bytes());
            k[8..16].copy_from_slice(&h.rotate_left(17).to_le_bytes());
            k[16..24].copy_from_slice(&h.rotate_left(41).to_le_bytes());
            k[24..32].copy_from_slice(&h.rotate_left(7).to_le_bytes());
            let hash = hash_key(&k);
            if hash as usize & mask != home {
                continue;
            }
            if let Some(a) = avoid {
                if fingerprint_of(hash) == a {
                    continue;
                }
            }
            if seen == nth {
                return k;
            }
            seen += 1;
        }
        unreachable!("the key space is far larger than one bucket")
    }

    /// How many index entries name a slot that holds `key`.
    fn entries_for(idx: &ColoredIndex, store: &SlabStore, key: &Pubkey) -> usize {
        (0..idx.slots.len())
            .filter(|&i| {
                let e = idx.load(i);
                !e.is_empty()
                    && e.tier() != Tier::Tombstone
                    && store.key_at(e.arena_slot()).as_ref() == Some(key)
            })
            .count()
    }

    /// Build the production shape: one entry for `k` stranded beyond
    /// `max_probe`, and a probe window in front of it that holds no empty slot
    /// at all -- live entries and one tombstone.
    ///
    /// That is what a run looks like after a rebuild. `rebuild_into` fills from
    /// each home outwards, so it never leaves a gap inside a run, and the gaps
    /// that appear later come from `remove` and `evict`, which both write a
    /// tombstone. The distinction is the whole mechanism: a tombstone does not
    /// stop a probe, so the lookup still burns its whole budget and misses --
    /// but it *is* free for an insert, so the duplicate goes in without the
    /// table ever reporting itself full.
    fn stranded(max_probe: usize) -> (ColoredIndex, SlabStore, Pubkey, u64) {
        let mut idx = ColoredIndex::with_capacity(32); // 64 slots
        idx.max_probe = max_probe;
        let mask = idx.mask;
        let store = SlabStore::new();

        let home = 10usize;
        let k = key_at_home(mask, home, 0, None);
        let fp = fingerprint_of(hash_key(&k));

        // The entry that no lookup can reach: max_probe + 1 steps from home.
        let stranded_slot = store.alloc(k);
        idx.slots[home + max_probe + 1].store(
            Entry::new(Tier::Ram, fp, stranded_slot)
                .with_referenced(true)
                .0,
            Ordering::Relaxed,
        );

        // Leave no empty slot anywhere in the probe window: live entries, and
        // a single tombstone standing in for an entry that was removed or
        // evicted after the rebuild placed this run.
        let tombstone_at = (home + 1) & mask;
        let mut live = 1usize;
        for step in 0..max_probe {
            let i = (home + step) & mask;
            if i == tombstone_at {
                idx.slots[i].store(Entry::tombstone(fp ^ 1).0, Ordering::Relaxed);
                continue;
            }
            let f = key_at_home(mask, i, 1 + step, Some(fp));
            let s = store.alloc(f);
            idx.slots[i].store(
                Entry::new(Tier::Ram, fingerprint_of(hash_key(&f)), s)
                    .with_referenced(true)
                    .0,
                Ordering::Relaxed,
            );
            live += 1;
        }
        idx.occupied.store(live + 1, Ordering::Relaxed);
        idx.live.store(live, Ordering::Relaxed);
        idx.tombstones.store(1, Ordering::Relaxed);

        (idx, store, k, stranded_slot)
    }

    #[test]
    fn a_stranded_entry_describes_its_slot_and_is_still_unreachable() {
        let (idx, store, k, stranded_slot) = stranded(4);

        // The entry is entirely well formed: its slot holds its key.
        assert_eq!(store.key_at(stranded_slot), Some(k));
        // The helper strands it at home + max_probe + 1, with home at 10.
        assert!(
            ColoredIndex::describes_its_slot(Some(&k), idx.load(10 + 4 + 1)),
            "the stranded entry describes the slot it names, which is why no \
             orphan check can see it"
        );

        // And no lookup can reach it.
        assert!(
            matches!(idx.lookup(&k, &store), Lookup::Miss),
            "the probe gives up before it gets there"
        );
        assert_eq!(
            idx.stats.probe_limit_hit.load(Ordering::Relaxed),
            1,
            "and it gave up on the budget, not on an empty slot"
        );
    }

    #[test]
    fn put_adds_a_second_entry_and_leaks_the_first_record() {
        let (idx, store, k, stranded_slot) = stranded(4);
        let live_before = store.live();

        // Exactly what `StateStore::put` does: look up, allocate, insert, and
        // retire the previous record only if the lookup found one.
        let previous = match idx.lookup(&k, &store) {
            Lookup::Resident { arena_slot, .. } => Some(arena_slot),
            _ => None,
        };
        assert_eq!(previous, None, "the lookup missed, so nothing gets retired");

        let fresh = store.alloc(k);
        idx.insert_resident(&k, fresh, &store)
            .expect("the tombstone in the window is free for an insert");
        if let Some(old) = previous {
            store.free(old);
        }

        // One key, two entries, two live records, and the old one is unreachable
        // but not freed.
        assert_eq!(entries_for(&idx, &store, &k), 2, "the key now has two entries");
        assert_eq!(store.key_at(stranded_slot), Some(k), "the first record is still live");
        assert_eq!(store.key_at(fresh), Some(k), "and so is the second");
        assert_eq!(
            store.live(),
            live_before + 1,
            "the arena grew by one record that nothing will ever reclaim"
        );
    }

    #[test]
    fn compaction_drops_the_duplicate_and_hands_back_its_record() {
        let (mut idx, store, k, _) = stranded(4);
        let fresh = store.alloc(k);
        idx.insert_resident(&k, fresh, &store).expect("inserts");
        assert_eq!(entries_for(&idx, &store, &k), 2);
        let live_before = store.live();

        let report = idx.compact(&store);

        // Still not orphans -- that is the point, and the production figure.
        assert_eq!(report.dropped_orphans, 0, "no entry has come apart from its slot");
        assert_eq!(report.dropped_missing_record, 0);
        // The rebuild is the one place that can see them, because it walks each
        // run from its home with the key in hand.
        assert_eq!(report.dropped_duplicates, 1, "the duplicate is found and dropped");
        assert_eq!(entries_for(&idx, &store, &k), 1, "one key, one entry");
        assert_eq!(
            store.live(),
            live_before - 1,
            "and the record the dropped entry named goes back to the slab"
        );
    }

    #[test]
    fn the_key_is_reachable_again_once_the_run_is_rebuilt() {
        let (mut idx, store, k, _) = stranded(4);
        let fresh = store.alloc(k);
        idx.insert_resident(&k, fresh, &store).expect("inserts");

        idx.compact(&store);

        // The whole cost of the defect was that this lookup could not answer.
        assert!(
            matches!(idx.lookup(&k, &store), Lookup::Resident { .. }),
            "the surviving entry is within the probe budget of its home"
        );
    }

    #[test]
    fn growing_does_not_rebuild_the_run() {
        let (mut idx, store, k, _) = stranded(4);
        let fresh = store.alloc(k);
        idx.insert_resident(&k, fresh, &store).expect("inserts");

        for _ in 0..4 {
            idx.grow(&store);
        }

        // Before the fix the entries for one key, sharing a home and a
        // fingerprint, were rehashed back into one contiguous run however far
        // the table grew -- which is why bucket 336815 came back after the
        // doubling to 67,108,864 slots.
        assert_eq!(entries_for(&idx, &store, &k), 1, "the duplicate is gone");
        assert!(matches!(idx.lookup(&k, &store), Lookup::Resident { .. }));
    }

    /// The invariant the fix establishes, checked over a crowded table rather
    /// than the hand-built fixture: after a rebuild, every live entry is within
    /// `max_probe` of its home, so `probe` and `put` can always see it.
    #[test]
    fn a_rebuild_never_places_an_entry_beyond_the_probe_budget() {
        let mut idx = ColoredIndex::with_capacity(512); // 1024 slots
        idx.max_probe = 8;
        let store = SlabStore::new();

        // Crowd the table hard enough that an uncapped reinsert would have to
        // walk a long way: 900 keys landing in 128 adjacent buckets, which is
        // one dense cluster rather than a generally full table.
        let mut inserted = 0usize;
        for n in 0..900u64 {
            let home = (n % 128) as usize;
            let k = key_at_home(idx.mask, home, (n / 128) as usize, None);
            let slot = store.alloc(k);
            if idx.insert_resident(&k, slot, &store).is_ok() {
                inserted += 1;
            } else {
                store.free(slot);
            }
        }
        assert!(inserted > 100, "the fixture has to actually fill the table");

        idx.compact(&store);

        let budget = idx.max_probe.min(idx.slots.len());
        for i in 0..idx.slots.len() {
            let e = idx.load(i);
            if e.is_empty() || e.tier() == Tier::Tombstone {
                continue;
            }
            let key = store.key_at(e.arena_slot()).expect("a live entry has a record");
            let home = hash_key(&key) as usize & idx.mask;
            let distance = (i + idx.slots.len() - home) & idx.mask;
            assert!(
                distance < budget,
                "entry at {i} is {distance} from its home {home}, past the                  {budget}-step budget, so no probe could ever reach it"
            );
        }
    }

    /// A key can end up holding a `Ram` entry and an `Absent` one at once,
    /// because stranding is exactly what lets a second entry in. Dropping the
    /// wrong one of those is a wrong answer, not a slow path.
    #[test]
    fn a_resident_entry_outranks_a_negative_cache_entry_for_the_same_key() {
        let mut idx = ColoredIndex::with_capacity(32); // 64 slots
        idx.max_probe = 4;
        let store = SlabStore::new();
        let home = 10usize;
        let k = key_at_home(idx.mask, home, 0, None);
        let fp = fingerprint_of(hash_key(&k));

        // The negative-cache entry is the one stranded out of reach, so a
        // lookup for the key misses and nothing can replace it.
        let absent_slot = store.alloc(k);
        idx.slots[home + 5].store(
            Entry::new(Tier::Absent, fp, absent_slot).with_referenced(true).0,
            Ordering::Relaxed,
        );
        // And the account does exist, resident, at the home.
        let ram_slot = store.alloc(k);
        idx.slots[home].store(
            Entry::new(Tier::Ram, fp, ram_slot).with_referenced(true).0,
            Ordering::Relaxed,
        );
        idx.occupied.store(2, Ordering::Relaxed);
        idx.live.store(2, Ordering::Relaxed);

        let report = idx.compact(&store);

        assert_eq!(report.dropped_duplicates, 1);
        assert!(
            matches!(idx.lookup(&k, &store), Lookup::Resident { .. }),
            "the resident entry survived; keeping the Absent one would have              reported a live account as non-existent"
        );
        assert_eq!(store.key_at(ram_slot), Some(k), "its record is the one kept");
        assert_eq!(store.key_at(absent_slot), None, "and the other went back");
    }

    /// And the invariant holds for the shape that caused it: a stranded entry
    /// is not re-stranded, it is resolved.
    #[test]
    fn a_rebuild_brings_a_stranded_entry_back_within_reach() {
        let (mut idx, store, k, stranded_slot) = stranded(4);
        let home = hash_key(&k) as usize & idx.mask;
        assert!(
            !idx.load(home + 5).is_empty(),
            "the fixture put it at home + max_probe + 1"
        );

        let report = idx.compact(&store);

        assert_eq!(report.stranded_dirty, 0, "nothing had to be put out of reach");
        assert_eq!(store.key_at(stranded_slot), Some(k), "its record is untouched");
        assert!(matches!(idx.lookup(&k, &store), Lookup::Resident { .. }));
    }
}

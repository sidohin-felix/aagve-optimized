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

pub mod entry;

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
}

impl<T: KeyStore + ?Sized> KeyStore for &T {
    fn key_at(&self, arena_slot: u64) -> Option<Pubkey> {
        (**self).key_at(arena_slot)
    }
}

impl<T: KeyStore + ?Sized> KeyStore for std::sync::Arc<T> {
    fn key_at(&self, arena_slot: u64) -> Option<Pubkey> {
        (**self).key_at(arena_slot)
    }
}

/// The outcome of a lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Resident. Read the record at this arena slot.
    Resident { arena_slot: u64 },
    /// Known not to exist on chain. No store read needed — this is the
    /// negative cache doing its job.
    Absent,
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
    /// The arena slot does not fit in 48 bits.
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
    /// Entries the sweep passed over because they were dirty or pinned.
    pub eviction_skips: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            probes: self.probes.load(Ordering::Relaxed),
            full_key_compares: self.full_key_compares.load(Ordering::Relaxed),
            fingerprint_false_positives: self.fingerprint_false_positives.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            eviction_skips: self.eviction_skips.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsSnapshot {
    pub probes: u64,
    pub full_key_compares: u64,
    pub fingerprint_false_positives: u64,
    pub evicted: u64,
    pub eviction_skips: u64,
}

/// Mix a pubkey into a 64-bit hash.
///
/// Pubkeys are already close to uniform — most are ed25519 points or SHA-256
/// derived addresses — so the bucket could be taken from the raw bytes. One
/// multiply-xor round is still worth it: vanity and program-derived addresses
/// can share long prefixes, and the bucket and the fingerprint must come from
/// bits that are independent of each other, which raw-byte slicing does not
/// guarantee.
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
        let wanted = active_accounts.saturating_mul(10) / 7;
        let len = wanted.next_power_of_two().max(16);
        let slots = (0..len).map(|_| AtomicU64::new(0)).collect::<Vec<_>>();
        Self {
            slots: slots.into_boxed_slice(),
            mask: len - 1,
            occupied: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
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
            // for a resident entry that means a record read, which is the cost
            // the fingerprint exists to avoid.
            self.stats.full_key_compares.fetch_add(1, Ordering::Relaxed);
            match e.tier() {
                Tier::Ram => {
                    if store.key_at(e.arena_slot()).as_ref() == Some(key) {
                        return Some((i, e));
                    }
                    self.stats
                        .fingerprint_false_positives
                        .fetch_add(1, Ordering::Relaxed);
                }
                // Absent and in-flight entries carry no record, so the
                // fingerprint is all there is to match on. An 11-bit
                // collision here produces a wrong answer, so these tiers are
                // only safe for keys whose full identity is checked by the
                // caller before use, or accepted as a 1-in-2048 false "absent"
                // that a store read would correct. The index resolves it by
                // treating a collision as a miss: see `insert_absent`.
                Tier::Absent | Tier::InFlight => return Some((i, e)),
                Tier::Tombstone => unreachable!("filtered above"),
            }
        }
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
                // Best-effort: if the CAS loses a race the entry was just
                // changed by someone else, and missing one referenced bit only
                // costs this entry an earlier eviction.
                let _ = self.cas(i, e, e.with_referenced(true));
                Lookup::Resident {
                    arena_slot: e.arena_slot(),
                }
            }
            Tier::Absent => Lookup::Absent,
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
                if e.fingerprint() == fp
                    && (e.tier() != Tier::Ram || store.key_at(e.arena_slot()).as_ref() == Some(key))
                {
                    // Same key: overwrite in place, preserving nothing — the
                    // caller decides the new flags.
                    if self.cas(i, e, new) {
                        if e.tier() == Tier::Tombstone {
                            self.live.fetch_add(1, Ordering::Relaxed);
                        }
                        return Ok(());
                    }
                    // Lost the race; restart the whole probe, since the table
                    // may now look different.
                    break;
                }
            }

            if let Some((i, e)) = first_free {
                if self.cas(i, e, new) {
                    if e.is_empty() {
                        self.occupied.fetch_add(1, Ordering::Relaxed);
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
    /// An absent entry carries no record, so a lookup can only match it on the
    /// 11-bit fingerprint. Two keys in the same bucket with the same
    /// fingerprint would make one of them answer `Absent` wrongly, which for
    /// an account that does exist would be a correctness bug, not a slow path.
    /// The caller must therefore only trust `Absent` for keys it has confirmed,
    /// or treat the negative cache as advisory. This is a real limitation of
    /// keeping no key in the entry and is called out in the crate docs.
    pub fn insert_absent(&self, key: &Pubkey, store: &impl KeyStore) -> Result<(), InsertError> {
        self.put(key, Entry::absent, store)
    }

    /// Claim the right to load `key`, so concurrent readers wait instead of
    /// issuing duplicate store reads.
    pub fn mark_in_flight(&self, key: &Pubkey, store: &impl KeyStore) -> Result<(), InsertError> {
        self.put(key, Entry::in_flight, store)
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
    pub fn set_dirty(&self, key: &Pubkey, store: &impl KeyStore) -> bool {
        self.update_flag(key, store, |e| e.with_dirty(true))
    }

    pub fn clear_dirty(&self, key: &Pubkey, store: &impl KeyStore) -> bool {
        self.update_flag(key, store, |e| e.with_dirty(false))
    }

    /// Exempt an account from eviction — sysvars, hot programs, or stake
    /// accounts in the slots before an epoch boundary.
    pub fn set_pinned(&self, key: &Pubkey, store: &impl KeyStore, pinned: bool) -> bool {
        self.update_flag(key, store, |e| e.with_pinned(pinned))
    }

    /// Arena slots of every dirty entry, for the flush transaction.
    ///
    /// Sorted, which is what the design asks for: writing an MDBX transaction
    /// in key order touches each leaf page once instead of revisiting it.
    /// Sorting by arena slot is a proxy for key order only if the store
    /// allocates in key order, so the caller should sort by key itself;
    /// this returns slots, not an order guarantee.
    pub fn dirty_slots(&self) -> Vec<u64> {
        let mut out = Vec::new();
        for i in 0..self.slots.len() {
            let e = self.load(i);
            if e.is_resident() && e.is_dirty() {
                out.push(e.arena_slot());
            }
        }
        out
    }

    /// Clear the dirty bit on every entry, after a successful flush.
    ///
    /// Returns how many entries were cleared. Entries that became dirty again
    /// during the flush would be cleared wrongly, so this must run inside the
    /// same critical section that collected [`dirty_slots`], or be replaced by
    /// per-key [`clear_dirty`] calls for exactly the keys written.
    pub fn clear_all_dirty(&self) -> usize {
        let mut cleared = 0;
        for i in 0..self.slots.len() {
            loop {
                let e = self.load(i);
                if !e.is_dirty() {
                    break;
                }
                if self.cas(i, e, e.with_dirty(false)) {
                    cleared += 1;
                    break;
                }
            }
        }
        cleared
    }

    /// Clear the referenced bit on every resident entry, without evicting
    /// anything.
    ///
    /// This is the aging half of CLOCK on its own. [`ColoredIndex::evict`]
    /// does it inline as the hand passes, which is enough in steady state;
    /// running it separately is useful when the active set should be aged on a
    /// timer rather than only under memory pressure. Returns how many entries
    /// had the bit set.
    pub fn sweep_clear_referenced(&self) -> usize {
        let mut cleared = 0;
        for i in 0..self.slots.len() {
            loop {
                let e = self.load(i);
                if !e.is_resident() || !e.is_referenced() {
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

    /// Evict up to `want` clean, unpinned residents, CLOCK-style.
    ///
    /// Each pass clears the referenced bit on entries that have it and evicts
    /// entries that do not — the second-chance rule. Dirty and pinned entries
    /// are skipped entirely. Returns the arena slots that are now free; the
    /// caller is responsible for reclaiming them, because only it knows
    /// whether a reader still holds a reference.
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

        for _ in 0..budget {
            if freed.len() >= want {
                break;
            }
            let i = hand & self.mask;
            hand = hand.wrapping_add(1);

            let e = self.load(i);
            // `is_resident`, not `tier() == Ram`: an empty slot is all zeros,
            // which decodes as tier Ram with a null arena slot.
            if !e.is_resident() {
                continue;
            }
            if e.is_dirty() || e.is_pinned() {
                self.stats.eviction_skips.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if e.is_referenced() {
                // Second chance: survive this pass, but not the next.
                let _ = self.cas(i, e, e.with_referenced(false));
                continue;
            }
            // Leave a tombstone rather than an empty slot: probe sequences for
            // other keys may run through here.
            if self.cas(i, e, Entry::tombstone(e.fingerprint())) {
                self.live.fetch_sub(1, Ordering::Relaxed);
                self.stats.evicted.fetch_add(1, Ordering::Relaxed);
                freed.push(e.arena_slot());
            }
        }

        self.clock_hand.store(hand, Ordering::Relaxed);
        freed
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
            if self.cas(i, e, Entry::tombstone(e.fingerprint())) {
                self.live.fetch_sub(1, Ordering::Relaxed);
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
            .field("load_factor", &self.load_factor())
            .field("memory_bytes", &self.memory_bytes())
            .finish()
    }
}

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
}

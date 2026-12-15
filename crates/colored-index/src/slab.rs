//! A record store with lock-free reads.
//!
//! [`SlabStore`](crate::SlabStore) takes an `RwLock` on every record fetch,
//! which measured at roughly half the lookup throughput across eight threads.
//! This is the store that does not.
//!
//! # The invariant that makes it sound
//!
//! **A slot's contents are never mutated while any index entry can reach it.**
//!
//! That holds because of how the three operations are split:
//!
//! * [`RecordSlab::insert`] writes a slot that nothing references yet. A slot
//!   is only handed out by the allocator, and the allocator only hands out
//!   slots that are free — never ones a live entry points at.
//! * [`RecordSlab::get`] hands out `&T` into a slot that is occupied. Because
//!   of the first rule, nothing will write it while that reference lives.
//! * [`RecordSlab::retire`] does **not** free anything. It records the slot as
//!   pending. A reader that obtained the slot number just before the index
//!   entry was removed may still be dereferencing it, so reusing it there
//!   would be a use-after-free.
//! * [`RecordSlab::reclaim`] takes `&mut self`, which is Rust's proof that no
//!   `&T` into the slab exists anywhere. Only then do pending slots become
//!   allocatable and their old values drop.
//!
//! That last step is the whole reason this is safe without hazard pointers or
//! epoch counters: the borrow checker already provides the quiescence proof,
//! and the index is built to be quiesced between flushes anyway — the same
//! point where [`ColoredIndex::compact`](crate::ColoredIndex::compact) runs.
//!
//! # What it is not
//!
//! Capacity is fixed at construction. The slab pre-allocates, so growing means
//! building a bigger one and moving records across; there is no incremental
//! resize. Allocation takes a short lock on a shard of the free list, so
//! inserting is not lock-free — only reading is, which is the operation that
//! happens per account load rather than per cache miss.

use crate::{KeyStore, Pubkey};
use std::{
    cell::UnsafeCell,
    sync::{
        atomic::{AtomicPtr, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

/// Anything the slab can hold. The key is what the index needs for its
/// full-key compare, so a record has to be able to produce it.
pub trait Keyed {
    fn key(&self) -> Pubkey;
}

/// How many independent free lists. Allocation contends only within a shard,
/// so this is the factor by which insert contention drops.
const SHARDS: usize = 64;

/// Bytes a chunk aims to fill.
///
/// 8 MiB is a jemalloc large size class, and the classes below it in that
/// range are a whole MiB apart (4, 5, 6, 7, 8), so a chunk that overshoots one
/// pays up to a MiB for the privilege. Sizing the chunk in *slots* from this
/// target keeps the request at or just under a class however wide a record is:
/// a 120-byte `Option<AccountRecord>` gives 69,905 slots and an 8,388,600-byte
/// chunk, eight bytes inside the class.
const CHUNK_TARGET_BYTES: usize = 8 << 20;

/// How many slots one chunk holds, for this record type.
///
/// Slots are handed out monotonically from `next` and reused only from below
/// it, so the region no insert has reached yet is always a contiguous tail.
/// Chunking leaves that tail as address space the kernel never has to back.
/// One array covering the whole capacity could not: building it wrote `None`
/// into every slot, so on bc2 a store configured for 16,777,216 records
/// dirtied all 2.0 GB at startup, and 48 minutes after a restart the mapping
/// held 261 MB resident against 1.66 GB in swap -- the sum being the whole
/// array, for records the store had not yet stored.
///
/// The single array was also stuck with its own rounding: 16,777,217 slots of
/// 120 bytes is 2,013,266,040, which sits between the 1.75 GiB and 2 GiB
/// classes, so jemalloc served 2 GiB and ~128 MB of it was never addressable.
/// Dropping the `+1` would not have helped -- 16,777,216 slots is 2,013,265,920
/// and rounds to the same class. Chunks avoid the question entirely.
const fn chunk_slots<T>() -> usize {
    let slot = std::mem::size_of::<UnsafeCell<Option<T>>>();
    if slot == 0 || slot > CHUNK_TARGET_BYTES {
        return 1;
    }
    CHUNK_TARGET_BYTES / slot
}

/// A fixed-capacity record store whose reads take no locks.
pub struct RecordSlab<T> {
    /// Chunks of [`chunk_slots`] slots, each allocated when an insert first
    /// reaches it and freed only when the slab is dropped. A null entry means
    /// no insert has reached that chunk, so no reader can hold a slot in it.
    ///
    /// Slot 0 is never handed out: an all-zero index entry means "empty", so a
    /// live entry can never legitimately point at slot 0.
    chunks: Box<[AtomicPtr<UnsafeCell<Option<T>>>]>,
    /// Slots this slab will address, counting the burned slot 0. Chunks are
    /// whole, so the last one may reach past this; nothing above it is ever
    /// handed out.
    len: usize,
    /// Freed-and-reclaimed slots, ready to hand out again. Sharded so
    /// concurrent inserts do not serialise on one lock.
    free: [Mutex<Vec<u32>>; SHARDS],
    /// Slots retired since the last `reclaim`. Not allocatable yet: a reader
    /// may still hold a reference into one.
    pending: Mutex<Vec<u32>>,
    /// Bump pointer for slots never used before.
    next: AtomicUsize,
    /// Occupied slots.
    live: AtomicUsize,
}

// SAFETY: every `&self` method upholds the invariant documented at the top of
// this module — a slot is written only while unreachable, and read only while
// no writer can touch it. `UnsafeCell` is what makes the compiler ask; the
// invariant is what makes the answer yes. `T: Send` is required because a
// record allocated on one thread is dropped on another (in `reclaim`), and
// `T: Sync` because `get` hands out `&T` to several threads at once.
unsafe impl<T: Send + Sync> Sync for RecordSlab<T> {}
unsafe impl<T: Send> Send for RecordSlab<T> {}

/// Allocation failed because the slab is full.
#[derive(Debug, PartialEq, Eq)]
pub struct SlabFull;

impl<T> RecordSlab<T> {
    /// Pre-allocate room for `capacity` records.
    pub fn with_capacity(capacity: usize) -> Self {
        // +1 so slot 0 can be burned and `capacity` records still fit.
        let len = capacity.saturating_add(1);
        let chunks = (0..len.div_ceil(chunk_slots::<T>()))
            .map(|_| AtomicPtr::new(std::ptr::null_mut()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            chunks,
            len,
            free: std::array::from_fn(|_| Mutex::new(Vec::new())),
            pending: Mutex::new(Vec::new()),
            // Start at 1: slot 0 is reserved.
            next: AtomicUsize::new(1),
            live: AtomicUsize::new(0),
        }
    }

    pub fn capacity(&self) -> usize {
        self.len.saturating_sub(1)
    }

    /// Slots one chunk holds, which is how coarsely [`RecordSlab::memory_bytes`]
    /// can move.
    pub const fn chunk_slots() -> usize {
        chunk_slots::<T>()
    }

    pub fn len(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Slots retired but not yet reclaimed.
    pub fn pending_len(&self) -> usize {
        self.pending.lock().map(|p| p.len()).unwrap_or(0)
    }

    /// Bytes the slot array occupies, excluding whatever each record owns on
    /// the heap.
    ///
    /// Counts the chunks that exist rather than the configured capacity, so a
    /// slab sized for 16.7M records with 5M live reports the chunks it has
    /// actually allocated. Before chunking this was a constant, and the
    /// constant was the full capacity whether or not an insert had reached it.
    pub fn memory_bytes(&self) -> usize {
        let allocated = self
            .chunks
            .iter()
            .filter(|chunk| !chunk.load(Ordering::Relaxed).is_null())
            .count();
        allocated * chunk_slots::<T>() * std::mem::size_of::<UnsafeCell<Option<T>>>()
            + std::mem::size_of_val(&*self.chunks)
    }

    /// The cell holding `slot`, if the slot is addressable and its chunk
    /// exists.
    ///
    /// `None` for a slot past `len` and for one whose chunk no insert has
    /// reached -- both mean "no record here", which is what every caller of
    /// this already had to handle.
    fn cell(&self, slot: usize) -> Option<&UnsafeCell<Option<T>>> {
        if slot >= self.len {
            return None;
        }
        let base = self.chunks.get(slot / chunk_slots::<T>())?.load(Ordering::Acquire);
        if base.is_null() {
            return None;
        }
        // SAFETY: a non-null entry was published by `ensure_chunk` from a boxed
        // slice of exactly `chunk_slots::<T>()` cells, and `slot % chunk_slots::<T>()` is
        // inside it. Chunks are freed only in `Drop`, which takes `&mut self`,
        // so the chunk outlives this borrow.
        Some(unsafe { &*base.add(slot % chunk_slots::<T>()) })
    }

    /// The chunk holding `slot`, allocating it if this insert is the first to
    /// reach it.
    ///
    /// Two inserts can arrive at the same empty chunk at once. Both allocate,
    /// the compare-exchange picks one, and the loser frees its own: one wasted
    /// 7 MiB allocation at most once per chunk, in exchange for keeping the
    /// read path a plain pointer load instead of a lock.
    fn ensure_chunk(&self, slot: usize) -> Option<*mut UnsafeCell<Option<T>>> {
        let entry = self.chunks.get(slot / chunk_slots::<T>())?;
        let existing = entry.load(Ordering::Acquire);
        if !existing.is_null() {
            return Some(existing);
        }
        let fresh: Box<[UnsafeCell<Option<T>>]> = (0..chunk_slots::<T>())
            .map(|_| UnsafeCell::new(None))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let raw = Box::into_raw(fresh).cast::<UnsafeCell<Option<T>>>();
        match entry.compare_exchange(
            std::ptr::null_mut(),
            raw,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => Some(raw),
            Err(won) => {
                // SAFETY: `raw` came from `Box::into_raw` of a boxed slice of
                // exactly `chunk_slots::<T>()` cells and lost the race, so it was
                // never published and this is the only reference to it.
                unsafe {
                    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                        raw,
                        chunk_slots::<T>(),
                    )));
                }
                Some(won)
            }
        }
    }

    fn shard_of(slot: u32) -> usize {
        (slot as usize) % SHARDS
    }

    /// Store a record and return its slot.
    ///
    /// The slot is fresh or reclaimed, so nothing references it and writing is
    /// safe.
    pub fn insert(&self, value: T) -> Result<u32, SlabFull> {
        let slot = self.take_free_slot()?;
        let base = self.ensure_chunk(slot as usize).ok_or(SlabFull)?;

        // SAFETY: `slot` came from the bump pointer or a reclaimed free list,
        // so no index entry points at it and no `&T` into it can exist. This
        // is the only place a slot is written, and it writes exactly one slot,
        // so concurrent writes to *other* slots do not alias this one.
        // `base` is the chunk for this slot and was published before this
        // write, while the index entry naming the slot is published after it:
        // a reader that can reach the slot can reach its chunk.
        unsafe {
            *(*base.add(slot as usize % chunk_slots::<T>())).get() = Some(value);
        }
        self.live.fetch_add(1, Ordering::Relaxed);
        Ok(slot)
    }

    fn take_free_slot(&self) -> Result<u32, SlabFull> {
        // Try the shards first; they hold slots already proven quiescent.
        // Start from a different shard per call so threads spread out.
        let start = self.next.load(Ordering::Relaxed) % SHARDS;
        for k in 0..SHARDS {
            let shard = (start + k) % SHARDS;
            if let Ok(mut list) = self.free[shard].lock() {
                if let Some(slot) = list.pop() {
                    return Ok(slot);
                }
            }
        }
        // Otherwise take a never-used slot.
        let slot = self.next.fetch_add(1, Ordering::Relaxed);
        if slot >= self.len {
            // Put the counter back so repeated failures do not overflow it.
            self.next.fetch_sub(1, Ordering::Relaxed);
            return Err(SlabFull);
        }
        u32::try_from(slot).map_err(|_| SlabFull)
    }

    /// Borrow the record in `slot`.
    ///
    /// Lock-free: one bounds check and one dereference.
    pub fn get(&self, slot: u32) -> Option<&T> {
        let cell = self.cell(slot as usize)?;
        // SAFETY: by the module invariant, an occupied slot is not written
        // while this reference lives. `insert` only writes unreferenced slots,
        // and a slot cannot become unreferenced-and-reused without passing
        // through `reclaim`, which requires `&mut self` and therefore cannot
        // run while this `&self` borrow is alive.
        unsafe { (*cell.get()).as_ref() }
    }

    /// Borrow the record in `slot` mutably.
    ///
    /// `&mut self` is the whole safety argument, same as [`RecordSlab::reclaim`]:
    /// it is the compiler's proof that no `&T` into this slab exists, so handing
    /// out a `&mut T` cannot alias one. Used at a quiesce point to release the
    /// pre-images a settle has finished with -- those hold the previous
    /// record's `Arc` alive, and without this they would be retained for every
    /// account that was written once and then went idle.
    pub fn get_mut(&mut self, slot: u32) -> Option<&mut T> {
        let cell = self.cell(slot as usize)?;
        // SAFETY: `&mut self` means there is no outstanding borrow into any
        // slot, so this is the only reference to it.
        unsafe { (*cell.get()).as_mut() }
    }

    /// Mark a slot as no longer referenced by the index.
    ///
    /// This does not free it. A reader may have read the slot number from an
    /// index entry just before it was removed and still be dereferencing it,
    /// so the slot only becomes allocatable at the next
    /// [`RecordSlab::reclaim`].
    pub fn retire(&self, slot: u32) {
        if slot == 0 || slot as usize >= self.len {
            return;
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.push(slot);
        }
    }

    /// Make retired slots allocatable and drop the records in them.
    ///
    /// Returns how many were reclaimed. `&mut self` is the point: it is the
    /// compiler's proof that no `&T` into this slab exists, which is what
    /// makes reuse safe without epoch counters or hazard pointers. Call it at
    /// the same quiesce point as
    /// [`ColoredIndex::compact`](crate::ColoredIndex::compact).
    pub fn reclaim(&mut self) -> usize {
        let retired = match self.pending.get_mut() {
            Ok(pending) => std::mem::take(pending),
            Err(_) => return 0,
        };
        // A slot goes back on the free list only if THIS reclaim is the one
        // that took its record.
        //
        // `retire` appends unconditionally, so the same slot can be in
        // `retired` twice: two writers that both read the displaced slot out
        // of the index before either had written are both correct to retire
        // it. Pushing once per entry put it on the free list twice and
        // `take_free_slot` then handed one slot to two different keys. The
        // second `insert` overwrote the first key's record, and the first
        // key's index entry was left naming a slot holding someone else's
        // record -- which `put` matches with
        // `key_at(arena_slot) == Some(key)`, so that entry could never be
        // matched, never be replaced and never be freed.
        //
        // That is what made the index report `TableFull` at a fraction of a
        // percent occupancy. `rebuild_into` keeps such an entry (its slot
        // does hold *a* record) and rehashes it to the start position of
        // whichever key the slot now holds, so every unmatchable entry
        // naming one slot packs into a single contiguous run. Once the run
        // reached `max_probe` any key landing in it was refused, and because
        // each grow rebuilt the same run in the same place, doubling the
        // table did nothing: bc2 on 2026-12-11 grew to 2^31 slots across
        // four attempts, still refusing the same write at 0.2% occupancy,
        // peaked at 32 GB of index, and exited for a lost write.
        //
        // `take()` is the arbiter because it is already the thing that makes
        // the slot reusable: Some means this call emptied it, None means it
        // was empty before, which for a retired slot means it has already
        // been reclaimed. Dropping a duplicate leaks nothing -- the one
        // surviving copy is on the list.
        let mut freeable: Vec<u32> = Vec::with_capacity(retired.len());
        for slot in &retired {
            let idx = *slot as usize;
            if idx == 0 || idx >= self.len {
                continue;
            }
            let Some(cell) = self.cell(idx) else {
                // No chunk means no insert ever reached this slot, so there is
                // no record to take and nothing to put back on a free list.
                continue;
            };
            // SAFETY: `&mut self` means there is no outstanding borrow into any
            // slot, so dropping this record cannot invalidate a live reference.
            let had = unsafe { (*cell.get()).take() };
            if had.is_some() {
                freeable.push(*slot);
            }
        }
        let count = freeable.len();
        if count > 0 {
            self.live.fetch_sub(count, Ordering::Relaxed);
        }
        for slot in freeable {
            let shard = Self::shard_of(slot);
            if let Ok(list) = self.free[shard].get_mut() {
                list.push(slot);
            }
        }
        count
    }
}

impl<T> Drop for RecordSlab<T> {
    fn drop(&mut self) {
        for entry in self.chunks.iter() {
            let raw = entry.swap(std::ptr::null_mut(), Ordering::Relaxed);
            if raw.is_null() {
                continue;
            }
            // SAFETY: a non-null entry was published by `ensure_chunk` from
            // `Box::into_raw` of a boxed slice of exactly `chunk_slots::<T>()` cells.
            // `&mut self` is the proof that no borrow into the chunk is still
            // live, and the swap means no second drop can take the same one.
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                    raw,
                    chunk_slots::<T>(),
                )));
            }
        }
    }
}

impl<T: Keyed + Send + Sync> KeyStore for RecordSlab<T> {
    fn key_at(&self, arena_slot: u64) -> Option<Pubkey> {
        let slot = u32::try_from(arena_slot).ok()?;
        self.get(slot).map(Keyed::key)
    }

    fn retire_slot(&self, arena_slot: u64) {
        if let Ok(slot) = u32::try_from(arena_slot) {
            self.retire(slot);
        }
    }
}

impl<T> std::fmt::Debug for RecordSlab<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordSlab")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .field("pending", &self.pending_len())
            .finish()
    }
}

/// What the store held for a key *on disk* before the RAM tier was written.
///
/// The settle needs the previous value of every dirty record -- for the
/// lattice-hash delta, the running totals and the owner index -- and used to
/// recover it by reading each key back out of MDBX. On a mainnet follower that
/// is 200,000 to 400,000 random reads against a 523 GB tree per settle, and it
/// was the settle's dominant cost at 400-1,400 us/record against 42 us warm.
///
/// `put` already knows the answer. It looks the key up to retire the record it
/// displaces, so the previous value is in hand -- `put`'s own doc comment has
/// said so since it was written. This carries it to the settle instead of
/// throwing it away.
///
/// [`PreImage::Unknown`] is the default and means "ask the disk", which is
/// exactly the old behaviour. That matters: every construction site that does
/// not set this field keeps working and merely forgoes the optimisation, so a
/// missed site cannot produce a wrong hash.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PreImage {
    /// Nothing is known about what is on disk. The settle must read it.
    #[default]
    Unknown,
    /// The key provably does not exist on disk -- the displaced index entry was
    /// a negative-cache entry. Hashes to the identity and contributes nothing
    /// to the totals, with no read.
    Absent,
    /// The key held this, on disk, at the last settle.
    ///
    /// Indirect because `AccountRecord` would otherwise be infinitely sized,
    /// and cheap to carry because `data` is an `Arc`: holding the old record
    /// keeps its buffer alive but copies none of it.
    ///
    /// `Arc` rather than `Box`, which is not about sharing across threads but
    /// about what *cloning a record* costs. A dirty record is cloned twice per
    /// settle cycle -- once by `flush_prepare`, which takes the batch as a
    /// consistent cut, and once more by `put` when the same account is written
    /// again inside the cycle and inherits its predecessor's pre-image. With a
    /// `Box` each of those clones allocated and copied a whole record for the
    /// sole purpose of duplicating an immutable value nobody writes to; with
    /// an `Arc` they bump a refcount. On a settle of a million records that is
    /// a million allocations the seam no longer asks for.
    Was(Arc<AccountRecord>),
}

/// A Solana account record, as the design's `accounts` table stores one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountRecord {
    pub key: Pubkey,
    pub lamports: u64,
    pub owner: Pubkey,
    pub executable: bool,
    pub rent_epoch: u64,
    /// Shared, so a reader can hand the buffer out without copying it.
    ///
    /// Was `Box<[u8]>`. The seam's read path then had to copy it twice --
    /// once cloning the record out of the RAM tier, once more into the
    /// `AccountSharedData` Agave wants -- and those two memcpys were the
    /// dominant cost of replay: 1.94M minor page faults per slot, about
    /// 7.75 GB of fresh anonymous memory touched per slot, with the kernel's
    /// page allocation and zeroing underneath them taking 80% of the
    /// process's CPU while only 8% was in validator code.
    ///
    /// `Arc<Vec<u8>>` is the shape `AccountSharedData` holds internally, so a
    /// served read can share this allocation instead of duplicating it.
    pub data: Arc<Vec<u8>>,
    /// The slot this account was last written at.
    ///
    /// Carried because Agave's read path returns `(AccountSharedData, Slot)`
    /// and its callers use that slot — address-lookup-table deactivation
    /// checks, for one. A store that cannot say *when* an account was last
    /// written can verify Agave's answers but cannot replace them.
    ///
    /// Not part of the accounts lattice hash: Agave does not hash it, so
    /// adding it changes no hash this repo computes.
    pub slot: u64,
    /// What was on disk before this record displaced it, when that is known.
    ///
    /// RAM-only: the codec neither writes nor reads it, because it describes
    /// the relationship between RAM and disk rather than anything about the
    /// account. A record decoded from the store is itself the disk value, so it
    /// arrives as [`PreImage::Unknown`] and becomes some later record's
    /// `Was(..)`.
    pub pre_image: PreImage,
}

impl Keyed for AccountRecord {
    fn key(&self) -> Pubkey {
        self.key
    }
}

impl AccountRecord {
    /// A record with no data, for tests and for accounts that hold only
    /// lamports — which, measured over mainnet, is most of the accounts a
    /// transaction touches.
    /// `slot` is 0: this is a helper for tests and for accounts that hold only
    /// lamports, where the write slot is not what is under test. Production
    /// paths set it from the write that produced the record.
    pub fn empty(key: Pubkey, lamports: u64) -> Self {
        Self {
            key,
            lamports,
            owner: [0u8; 32],
            executable: false,
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(vec![]),
            slot: 0,
            pre_image: PreImage::Unknown,
        }
    }

    /// The same, at a known slot.
    pub fn empty_at(key: Pubkey, lamports: u64, slot: u64) -> Self {
        Self {
            slot,
            ..Self::empty(key, lamports)
        }
    }

    /// Bytes this record owns, for RAM accounting.
    pub fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.data.len()
    }
}

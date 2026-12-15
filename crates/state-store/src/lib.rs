//! A two-tier Solana account store: the colored-pointer RAM tier over MDBX on
//! NVMe.
//!
//! This is the storage layer from `docs/colored-pointers-mdbx-design.md`. MDBX
//! holds the full account state and *is* the index for cold state — its
//! interior B+tree pages measured at about 1% of tree pages, around 3.3 GB
//! extrapolated to a billion accounts, which the page cache keeps hot. RAM
//! holds only the active set, indexed by one 8-byte entry per resident
//! account.
//!
//! ```text
//!   get(key) ──► colored index ──hit──► RecordSlab ──► &AccountRecord
//!                      │
//!                      └──miss──► short MDBX read txn ──► insert into RAM
//!
//!   put(key, record) ──► RecordSlab ──► index entry marked dirty
//!
//!   flush(slot) ──► one MDBX write txn: dirty records sorted by key,
//!                   closed accounts deleted, checkpoint written, commit
//! ```
//!
//! # Why reads open a transaction each
//!
//! An MDBX read transaction pins the pages it can see, so a long-lived reader
//! stops the writer reclaiming anything and the file grows without bound. The
//! design calls this out and this honours it: every miss opens a read
//! transaction, reads one key, and drops it. That costs a transaction per
//! miss, which [`StateStore::stats`] counts so the price is visible.
//!
//! # Durability
//!
//! Not per commit. [`StateStore::flush`] writes the records *and* the
//! checkpoint slot in one transaction, so the store is always consistent with
//! some slot; anything after that checkpoint is recovered by replaying blocks,
//! which is what the node does anyway. That is why relaxed sync is acceptable
//! and why the flush interval can be long.
//!
//! # What this does not do yet
//!
//! * **No bootstrap from a snapshot.** Loading ~500 GB of unsorted account
//!   state wants an external sort first so MDBX can append rather than split
//!   pages on random inserts. [`StateStore::bulk_load`] exists and takes
//!   records in key order, but nothing reads Agave snapshot files.
//! * **No integration with the SVM.** Nothing serves accounts to a replayer
//!   through `AccountLoadCallback` yet, which the design names as the largest
//!   remaining risk.
//! * **No lattice hash.** The design needs each account's previous value at
//!   write time to update the accounts lattice hash. `put` returns the
//!   displaced record so a caller can do that, but the hash itself is not
//!   computed here.

pub mod codec;

use accounts_lt_hash::{record_lt_hash, Checksum, Delta, LtHash};
use colored_index::{
    AccountRecord,
    ColoredIndex,
    CompactionReport,
    InsertError,
    Lookup,
    PreImage,
    ProbeWindow,
    Pubkey,
    RecordSlab,
    SlabFull,
};
use libmdbx::{
    Database, DatabaseOptions, Mode, NoWriteMap, PageSize, ReadWriteOptions, SyncMode, WriteFlags,
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

/// One reusable read buffer per thread, instead of one allocation per read.
///
/// # What this is for
///
/// Three of the store's MDBX reads asked libmdbx for a `Vec<u8>`, which copies
/// the record out of the memory map into a buffer allocated for that one call
/// and freed at the end of it. Two of the three then threw the buffer away.
/// Per settle on a mainnet follower that is 900,000 to 1,400,000 separate
/// variable-sized requests to the allocator, spread across every size class,
/// and the read path adds 300,000 to 400,000 a minute whenever the RAM tier is
/// not absorbing. `docs/what-is-left-open.md`'s investigation 2 is about that
/// count rather than about how much memory is held: `MALLOC_CONF=retain:false`
/// made the consequences cheap without making the seam ask for less.
///
/// A thread-local buffer grows once to the largest record that thread has
/// seen and is reused for every read after it. The bytes are still copied --
/// see below, that copy is load-bearing for the prefetch -- but the allocation
/// happens a handful of times per thread instead of once per record.
///
/// # Why not skip the copy entirely
///
/// libmdbx has two decoders that look like they would be cheaper. Both are
/// wrong *for the prefetch*, which is the heaviest caller:
///
/// * `()` overrides `decode_val` and returns without forming the slice at all.
/// * `ObjectLength` reads `iov_len`, which is a field of the `MDBX_val`
///   struct, not of the page.
///
/// Neither dereferences the data pointer, so neither faults the page in --
/// and faulting the page in is the prefetch's entire purpose. A record that
/// lives on an overflow page would not be touched at all. Copying the bytes
/// is what proves they are resident, so the pool keeps the copy and removes
/// only the allocation. (Touching one byte per 4 KB page would do as well and
/// cost less memcpy; that is a change to what warming *means* and is left
/// alone here, since this change is meant to be behaviour-preserving.)
///
/// # Borrow discipline
///
/// [`Scratched`]'s decoder takes the buffer mutably for the duration of one
/// `get`, and callers read it immutably afterwards through [`with_scratch`].
/// The two never overlap, because libmdbx calls the decoder inside `get` and
/// returns before the caller looks. A caller must not start another scratched
/// read while holding the buffer; `RefCell` turns that mistake into a panic
/// at the call site rather than silent corruption, and there is one such
/// caller per read path.
mod scratch {
    use std::cell::RefCell;

    thread_local! {
        static BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    /// A record read into the calling thread's buffer. Carries the length so a
    /// caller that only needs that never looks at the bytes.
    pub struct Scratched(pub usize);

    impl libmdbx::Decodable<'_> for Scratched {
        fn decode(bytes: &[u8]) -> Result<Self, libmdbx::Error> {
            BUF.with(|b| {
                let mut b = b.borrow_mut();
                b.clear();
                // Copies into capacity the thread already has, after the first
                // few records. This is also the touch that makes a prefetch a
                // prefetch.
                b.extend_from_slice(bytes);
                Ok(Scratched(b.len()))
            })
        }
    }

    /// Read the record a scratched `get` just put in this thread's buffer.
    ///
    /// Takes the [`Scratched`] the `get` returned, so the bytes cannot be
    /// looked at without the proof that a read produced them -- the buffer
    /// outlives any single read and would otherwise hand out the previous
    /// record to a caller whose own `get` found nothing.
    pub fn with_scratch<R>(read: &Scratched, f: impl FnOnce(&[u8]) -> R) -> R {
        BUF.with(|b| f(&b.borrow()[..read.0]))
    }
}

use scratch::{with_scratch, Scratched};

/// Table holding `pubkey -> encoded record`.
const TABLE_ACCOUNTS: &str = "accounts";
/// Table holding fixed-key bookkeeping, currently just the checkpoint.
const TABLE_META: &str = "meta";

/// `owner ‖ pubkey -> ()`, for a small, configured set of owners only.
///
/// Agave asks index generation for the accounts owned by the stake and vote
/// programs, and nothing else. Keeping those two lists is bounded -- a few
/// million keys -- and makes them a prefix range scan instead of a full pass.
///
/// This is NOT the general `getProgramAccounts` index. That would mean an
/// entry per account rather than per account of two specific owners, and it
/// stays deliberately unbuilt.
const TABLE_OWNER_INDEX: &str = "owner_index";
/// Key in `meta` for the checkpoint slot.
const META_CHECKPOINT_SLOT: &[u8] = b"checkpoint_slot";
/// Key in `meta` for the store's schema version.
const META_SCHEMA: &[u8] = b"schema_version";
/// The accounts lattice hash of the state as of the checkpoint slot. Written in
/// the same transaction as the records it summarises, so a store is never
/// consistent with a hash it has not fully written.
const META_LT_HASH: &[u8] = b"accounts_lt_hash";

/// Running totals, so startup does not have to scan the whole store to learn
/// them. Before these existed, supplying Agave's index generation meant a full
/// pass over 190 GB -- measured at 2,237 seconds on mainnet, every start.
///
/// All three are maintained by the same write that maintains the lattice hash,
/// which already reads the old record to compute its delta. The extra cost is
/// arithmetic on numbers that read is already paying for.
const META_CAPITALIZATION: &[u8] = b"capitalization";
const META_DATA_LEN: &[u8] = b"accounts_data_len";
const META_LIVE_ACCOUNTS: &[u8] = b"live_accounts";
/// Owners the store's owner index actually covers, for every record in it.
///
/// Kept because the fast path's precondition is a property of the *store*, not
/// of whoever opened it. It used to ask `self.config.indexed_owners` -- the
/// current opener's intention -- which says nothing about whether the index was
/// ever populated. `store-bootstrap` opened with `StoreConfig::default()`, so
/// `bulk_load` established the totals and built no index at all; the seam then
/// opened claiming stake and vote, its own config satisfied the check, and the
/// fast path was one step from answering with empty owner lists. Agave builds
/// the stakes cache from those lists.
const META_INDEXED_OWNERS: &[u8] = b"indexed_owners";

/// Agave's `INDEX_OWNERS_OF_INTEREST`: the owners `generate_index` asks a store
/// to list accounts for, because the stakes cache is built from those lists. A
/// store whose owner index does not cover them cannot answer the question
/// startup asks, and pays a full scan instead.
///
/// This lives here, beside the claim it has to agree with, because of where it
/// used to live. It was a `const` inside `store-bootstrap`'s argument parser,
/// which made it unimportable: `follower-up` -- the path systemd actually runs
/// -- could not share it, opened with no owners at all, and so every
/// production bootstrap silently paid the scan that the fix in
/// `store-bootstrap` had been written to prevent. Measured on a store
/// bootstrapped by `follower-up` and opened by nothing since: all three totals
/// present, `indexed_owners` absent, `owner_index` holding zero entries.
///
/// Two callers needing the same answer is the reason to have one definition,
/// not two that agree on the day they are written.
pub const INDEX_OWNERS_OF_INTEREST: [&str; 2] = [
    "Stake11111111111111111111111111111111111111",
    "Vote111111111111111111111111111111111111111",
];

/// [`INDEX_OWNERS_OF_INTEREST`], decoded.
///
/// Returned rather than stored as bytes so the ids stay readable at the point
/// of definition -- an owner index that covers the wrong program is a bug no
/// test on a synthetic store would catch, because both sides would be wrong
/// together.
pub fn index_owners_of_interest() -> Vec<Pubkey> {
    INDEX_OWNERS_OF_INTEREST
        .iter()
        .map(|s| {
            let mut out = [0u8; 32];
            bs58::decode(s)
                .onto(&mut out)
                .expect("the built-in owner ids are valid 32-byte base58");
            out
        })
        .collect()
}

/// Bumped when the on-disk layout changes in a way an older build would
/// misread. Checked on open.
/// Deliberately NOT bumped for the running totals and the owner index.
///
/// A mismatch is a hard error, so bumping it would have forced a 190 GB store
/// to be rebuilt -- 74 minutes -- for additions that are backward compatible
/// in both directions. An older binary ignores a table and meta keys it does
/// not know; a newer one treats their absence as "not yet established" and
/// settles it with one scan that then persists. Bump this when the meaning of
/// existing bytes changes, not when bytes are added.
pub const SCHEMA_VERSION: u64 = 2;

/// How the store is sized and tuned.
#[derive(Clone, Debug)]
pub struct StoreConfig {
    /// Accounts the RAM tier is sized to hold. The index costs 8 bytes per
    /// slot at a 50% target load, so this times 16 bytes, rounded up to a
    /// power of two.
    pub active_accounts: usize,
    /// Records the slab pre-allocates. Must be at least `active_accounts`;
    /// extra room absorbs retired-but-not-yet-reclaimed slots.
    pub record_capacity: usize,
    /// MDBX page size. 4 KB; larger pages raise write amplification for random
    /// keys, which pubkeys are.
    pub page_size: usize,
    /// Upper bound on the database file. MDBX reserves address space, not
    /// disk, so this can be generous.
    pub max_size_bytes: isize,
    /// How much the file grows at a time, in bytes.
    ///
    /// Left unset, MDBX picks a heuristic that grows aggressively: a mainnet
    /// bootstrap was observed holding **133 GB of file for 49 GB of data**.
    /// That is not leaked space -- MDBX reuses its free pages -- but it is a
    /// high-water mark that never comes back without a shrink threshold, and
    /// on a shared box it looks exactly like a disk leak.
    pub growth_step_bytes: isize,
    /// Give space back when at least this many bytes are free at the end of
    /// the file. Unset, MDBX never shrinks.
    pub shrink_threshold_bytes: isize,
    /// Owners whose accounts are tracked in [`TABLE_OWNER_INDEX`].
    ///
    /// Empty by default: the index costs a put and a delete per write for each
    /// matching account, so it is only worth keeping for owners somebody
    /// actually asks about. Agave's index generation asks about exactly two,
    /// the stake and vote programs.
    pub indexed_owners: Vec<Pubkey>,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            active_accounts: 1 << 20,
            record_capacity: (1 << 20) + (1 << 16),
            page_size: 4096,
            // 1 GiB steps: a 130 GB store then grows in ~130 predictable
            // increments rather than by doubling. Each growth is a remap,
            // which is cheap; an unpredictable file size is not.
            growth_step_bytes: 1 << 30,
            // Shrink once 4 GiB is free at the tail. Larger than the growth
            // step on purpose, so a store hovering near a boundary does not
            // grow and shrink repeatedly.
            shrink_threshold_bytes: 4 << 30,
            indexed_owners: Vec::new(),
            // 2 TiB of address space; mainnet state measured ~690 B/account on
            // disk, so this is room for well over a billion accounts.
            max_size_bytes: 2 * 1024 * 1024 * 1024 * 1024,
        }
    }
}

/// Where the store was last known consistent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    /// The slot whose rooted state is fully written. Replay resumes at
    /// `slot + 1`.
    pub slot: u64,
}

/// What one flush wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlushReport {
    /// Records written.
    pub written: usize,
    /// Accounts deleted because they were closed.
    pub deleted: usize,
    /// Bytes of encoded record handed to MDBX. Not the bytes the device wrote,
    /// which is page-granular — `mdbx-bench` measures that.
    pub value_bytes: usize,
    /// The checkpoint this flush recorded.
    pub checkpoint_slot: u64,
    /// Accounts whose lattice hash actually moved. Lower than `written` when a
    /// record was rewritten with the same hashed fields.
    pub lt_hash_changes: usize,
}

/// A dirty set taken out of the index and put in MDBX's key order, ready to be
/// written.
///
/// Holds arena slots rather than copies of the records. That is sound for as
/// long as the shared borrow the batch was prepared under is alive -- see
/// [`StateStore::flush_prepare`] -- and it is what keeps preparing a settle at
/// ~180,000 records a matter of a sort rather than a copy.
#[derive(Debug)]
pub struct FlushBatch {
    /// Exactly what `take_dirty` handed over, for `restore_dirty` if the write
    /// fails. Kept separate from `batch` because a slot whose record has gone
    /// is dropped from `batch` but still has to be restorable.
    dirty: Vec<u64>,
    /// What to write, sorted by key.
    batch: Vec<BatchEntry>,
    /// The highest `AccountRecord::slot` in the batch, or `None` when it is
    /// empty.
    ///
    /// This is what makes the checkpoint checkable. A commit labelled slot `X`
    /// claims the store holds the state as of `X`, and the label comes from the
    /// caller -- the bank slot of whichever snapshot request asked for the
    /// settle -- while the batch is simply everything dirty. Nothing connected
    /// the two, so a batch reaching past `X` was committed under `X` and the
    /// store then held state from after the slot it claimed. Recorded here at
    /// no cost, because `flush_prepare` already has every record in hand.
    reaches: Option<u64>,
}

/// One record a flush will write, copied as of [`StateStore::flush_prepare`].
///
/// The copy is what lets a cut be *held*. A cut taken and written in one go
/// can safely point at arena slots: `put` inserts a new value at a fresh slot
/// and only `retire`s the old one, and `reclaim` takes `&mut self`, so nothing
/// can free a pinned slot while the write phase holds `&self`. A cut that is
/// held across an unbounded window has no such guarantee -- `flush_install`
/// reclaims, the eviction after it reclaims, and the `settle_budget` escape
/// hatch can reach both straight from the write path while a cut is waiting
/// for its snapshot request. The held cut's records would be freed underneath
/// it and silently dropped from the batch.
///
/// Copying is cheap because `data` is an `Arc`: about 112 bytes per record,
/// ~35 MB for the ~315,000-record cut a 3,000-root cadence produces, against
/// the ~0.8 GB the data would cost if it were copied too. What it does retain
/// is the data buffer of any record rewritten before the cut is written, which
/// would otherwise be freed when `put` displaced it. That retention is the
/// cost of holding a consistent image of an earlier slot, which is the whole
/// point.
#[derive(Clone, Debug)]
pub struct BatchEntry {
    pub key: Pubkey,
    /// Where the record lived when the cut was taken. Needed after the write,
    /// not during it: a closed account's index entry becomes a negative-cache
    /// entry pointing at this slot.
    pub arena_slot: u64,
    pub record: AccountRecord,
}

impl FlushBatch {
    /// Records this batch will write.
    pub fn len(&self) -> usize {
        self.batch.len()
    }

    /// True when nothing was dirty, which a caller can use to skip the write
    /// phase entirely. Writing it anyway is also correct and does nothing.
    pub fn is_empty(&self) -> bool {
        self.dirty.is_empty()
    }

    /// Where this cut ends, for a caller holding it until a bank snapshot is
    /// written for that slot.
    pub fn cut_at(&self) -> Option<u64> {
        self.reaches
    }

    /// The newest slot this batch would commit, or `None` when it is empty.
    ///
    /// A caller deciding which checkpoint to ask for wants this: a batch that
    /// reaches past the slot a bank snapshot is being written for cannot be
    /// committed under that slot, and [`StateStore::flush_write`] refuses it.
    pub fn reaches(&self) -> Option<u64> {
        self.reaches
    }
}

/// A committed flush, waiting for its in-memory hash to be installed.
///
/// Returned by [`StateStore::flush_write`] and consumed by
/// [`StateStore::flush_install`]. The records and the checkpoint are already
/// durable by the time this exists; what is left is one assignment.
#[derive(Debug)]
pub struct FlushCommit {
    report: FlushReport,
    timing: FlushTiming,
    /// Arena slots this flush committed, so `flush_install` can release the
    /// pre-images they are still holding. Without that, every account written
    /// once and then left alone retains its predecessor's `Arc` for as long as
    /// it stays resident.
    spent: Vec<u64>,
    /// `None` when nothing was dirty: no transaction ran, so the hash on disk
    /// and the one in RAM are both still right.
    new_lt_hash: Option<LtHash>,
}

impl FlushCommit {
    /// What the write phase did. Available before the hash is installed so a
    /// caller can log the settle without having to take the store exclusively
    /// first.
    pub fn report(&self) -> &FlushReport {
        &self.report
    }

    /// Where the write phase spent its time. Diagnostic; deliberately not part
    /// of [`FlushReport`], which is compared for equality in tests and must
    /// not carry a clock.
    pub fn timing(&self) -> &FlushTiming {
        &self.timing
    }
}

/// What [`StateStore::prefetch_pre_images`] managed to do.
///
/// It used to do all of this silently, including failing silently: both of its
/// early returns swallowed an error, so a prefetch that opened no read
/// transaction at all was indistinguishable in the logs from one that warmed
/// every page. There was no way to tell whether the function had ever done a
/// useful read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefetchReport {
    /// Keys handed to the prefetch. Zero means it declined -- the batch was
    /// below `MIN_BATCH` and the flush was going to be quick anyway.
    pub keys: usize,
    /// Threads that opened a read transaction and a table.
    pub readers_ok: usize,
    /// Threads that could not, and returned having read nothing. Non-zero is
    /// the silent failure this type exists to make loud.
    pub readers_failed: usize,
    pub elapsed_us: u64,
}

/// Where the write phase's time went, in tenths of the batch.
///
/// The batch is walked in key order, so decile `k` is the time spent on the
/// `k`-th tenth of the sorted keys. The shape is the question: a prefetch that
/// warms the whole batch up front and is then overtaken by ARC eviction should
/// show cost *rising* across the deciles, because the pages warmed first are
/// gone by the time the serial cursor reaches them. A flat profile means the
/// prefetch is either working throughout or not working at all, and
/// [`PrefetchReport`] says which.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlushTiming {
    pub prefetch: PrefetchReport,
    /// Microseconds spent in each tenth of the batch, in key order.
    pub decile_us: [u64; 10],
    /// Records in each tenth, so the per-record cost can be derived rather
    /// than assumed uniform.
    pub decile_records: [u32; 10],
    /// Records whose previous value `put` had already carried forward, so the
    /// settle needed no read for them.
    pub pre_image_hits: usize,
    /// Records whose previous value had to be read back from the store. In
    /// steady state this should be a small minority; a large share means the
    /// RAM tier is being evicted between a write and its settle.
    pub pre_image_reads: usize,
    /// Microseconds in `txn.commit()` -- MDBX writing its dirty pages,
    /// reconciling the freelist and landing the meta page.
    pub commit_us: u64,
    /// Microseconds in `write_batch` outside both the record loop and the
    /// commit: opening the transaction and its tables, the lattice-hash
    /// arithmetic, the meta and totals writes. Expected small; if it is not,
    /// one of those is worth looking at and none of them has been.
    pub other_us: u64,
}

impl FlushTiming {
    /// Microseconds in the record loop, summed across the deciles.
    pub fn loop_us(&self) -> u64 {
        self.decile_us.iter().sum()
    }
}

impl FlushTiming {
    /// Per-record microseconds for each tenth, for a caller that wants to see
    /// the slope rather than the totals.
    pub fn decile_us_per_record(&self) -> [f64; 10] {
        let mut out = [0.0; 10];
        for k in 0..10 {
            if self.decile_records[k] > 0 {
                out[k] = self.decile_us[k] as f64 / f64::from(self.decile_records[k]);
            }
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct StoreStats {
    /// Lookups served from the RAM tier.
    pub ram_hits: AtomicU64,
    /// Lookups that needed an MDBX read transaction.
    pub store_reads: AtomicU64,
    /// MDBX reads that found nothing, so the account does not exist.
    pub store_misses: AtomicU64,
    /// Lookups answered from the negative cache without touching MDBX.
    pub negative_hits: AtomicU64,
    /// Times a record could not be made resident because the slab was full.
    pub ram_full: AtomicU64,
}

impl StoreStats {
    pub fn snapshot(&self) -> StoreStatsSnapshot {
        StoreStatsSnapshot {
            ram_hits: self.ram_hits.load(Ordering::Relaxed),
            store_reads: self.store_reads.load(Ordering::Relaxed),
            store_misses: self.store_misses.load(Ordering::Relaxed),
            negative_hits: self.negative_hits.load(Ordering::Relaxed),
            ram_full: self.ram_full.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreStatsSnapshot {
    pub ram_hits: u64,
    pub store_reads: u64,
    pub store_misses: u64,
    pub negative_hits: u64,
    pub ram_full: u64,
}

impl StoreStatsSnapshot {
    /// Fraction of lookups that did not touch the store. This is the number
    /// the RAM-tier sizing lives or dies by.
    pub fn hit_rate(&self) -> f64 {
        let served = self.ram_hits + self.negative_hits;
        let total = served + self.store_reads;
        if total == 0 {
            0.0
        } else {
            served as f64 / total as f64
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("mdbx: {0}")]
    Mdbx(#[from] libmdbx::Error),
    #[error("record codec: {0}")]
    Codec(#[from] codec::CodecError),
    #[error("cannot open store at {path}: {source}")]
    Open {
        path: String,
        source: libmdbx::Error,
    },
    #[error(
        "store schema is version {found}, this build writes {SCHEMA_VERSION}; \
         refusing to open rather than misread it"
    )]
    Schema { found: u64 },
    #[error("the RAM tier is full: {0:?}. Evict and reclaim at a quiesce point.")]
    RamFull(SlabFull),
    #[error("the index is full: {0:?}. Grow or compact at a quiesce point.")]
    IndexFull(InsertError),
    #[error("record_capacity ({records}) must be at least active_accounts ({active})")]
    BadConfig { records: usize, active: usize },
    #[error("the stored accounts lattice hash is unreadable: {0}")]
    BadLtHash(String),
    #[error(
        "refusing to commit a checkpoint of slot {checkpoint} for a batch that \
         reaches slot {batch_reaches}: the store would hold state from after \
         the slot it claims, and a collapsed view cannot be rolled back to meet \
         a bank"
    )]
    BatchAboveCheckpoint {
        checkpoint: u64,
        batch_reaches: u64,
    },
}

/// The index's internal state. See [`StateStore::index_report`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IndexReport {
    pub slots: usize,
    pub live: usize,
    pub tombstones: usize,
    /// `(live + tombstones) / slots` — the figure that governs probe length,
    /// and therefore whether an insert succeeds.
    pub occupancy: f64,
}

/// What a write batch produced, beyond the report the caller sees.
struct BatchOutcome {
    report: FlushReport,
    /// The lattice hash the committed state now has.
    new_total: LtHash,
    /// Accounts deleted by this batch, with the record slot their index entry
    /// points at, so the entry can become a negative-cache entry.
    closed: Vec<(Pubkey, u64)>,
    /// Microseconds and records per tenth of the sorted batch.
    decile_us: [u64; 10],
    decile_records: [u32; 10],
    /// What the window readers managed, summed across threads.
    prefetch: PrefetchReport,
    pre_image_hits: usize,
    pre_image_reads: usize,
    commit_us: u64,
    total_us: u64,
}

/// The store.
///
/// Reads take `&self` and are safe to call from several replay threads at
/// once. Everything that reclaims memory or rewrites the index takes
/// `&mut self`, which is how the RAM tier proves no reader is live — see
/// [`colored_index::RecordSlab`].
pub struct StateStore {
    index: ColoredIndex,
    records: RecordSlab<AccountRecord>,
    db: Database<NoWriteMap>,
    path: PathBuf,
    config: StoreConfig,
    /// The accounts lattice hash of the state as of the last flush. Only
    /// `flush` and `bulk_load` move it, and only once their MDBX transaction
    /// has committed, so it never describes state that is not on disk.
    lt_hash: LtHash,
    pub stats: StoreStats,
}

/// What [`StateStore::scan_for_bootstrap`] found: Agave's `IndexGenerationInfo`,
/// computed from this store.
///
/// The field names match Agave's so the correspondence is checkable by eye.
#[derive(Clone, Debug, PartialEq)]
pub struct BootstrapInfo {
    /// The accounts lattice hash over every live account.
    pub lt_hash: LtHash,
    /// Total data length of live accounts.
    pub accounts_data_len: u64,
    /// Total lamports of live accounts. Agave compares this against the bank's
    /// recorded capitalization.
    pub capitalization: u64,
    /// For each requested owner, the accounts it owns: sorted, deduplicated.
    /// Agave asks only for the stake and vote programs, which is what makes
    /// this affordable without a secondary index.
    pub pubkeys_by_owner: std::collections::HashMap<Pubkey, Vec<Pubkey>>,
    /// Live accounts seen. Reported so a bootstrap can be sanity-checked
    /// against the snapshot it came from.
    pub live_accounts: u64,
    /// Records skipped because they hold no lamports.
    pub zero_lamport_records: u64,
}

/// Where the database file's space has gone.
///
/// MDBX never returns pages to the filesystem on its own: it reuses them from
/// a freelist. So a file far larger than the live data is normal and not a
/// leak -- but it is also the number an operator sees, and without a way to
/// tell "reusable" from "lost" there is no way to know which it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaceReport {
    pub page_size: usize,
    /// Address space reserved. Not disk; `max_size_bytes` decides this.
    pub map_size_bytes: u64,
    /// The high-water mark: how far into the file MDBX has ever written. This
    /// is what the file actually occupies.
    pub high_water_bytes: u64,
    /// Bytes inside that mark which are free and will be reused.
    pub reusable_bytes: u64,
    /// Live entries in the accounts table.
    pub entries: u64,
}

impl SpaceReport {
    /// Bytes holding live data: the high-water mark less what is reusable.
    pub fn live_bytes(&self) -> u64 {
        self.high_water_bytes.saturating_sub(self.reusable_bytes)
    }

    /// What fraction of the occupied file is reusable rather than live.
    ///
    /// Climbing steadily over time is the signal that matters: it means churn
    /// is freeing pages faster than they are being taken up again.
    pub fn reusable_fraction(&self) -> f64 {
        if self.high_water_bytes == 0 {
            return 0.0;
        }
        self.reusable_bytes as f64 / self.high_water_bytes as f64
    }
}

/// What a write found already stored under a key.
#[derive(Clone, Debug)]
struct StoredSummary {
    lt_hash: LtHash,
    lamports: u64,
    data_len: u64,
    /// `None` when nothing was stored.
    owner: Option<Pubkey>,
}

impl StoredSummary {
    /// What an absent key summarises to: hashes to the identity and
    /// contributes nothing to any total, which is also what a zero-lamport
    /// account does -- so creation needs no special case anywhere.
    fn absent() -> Self {
        Self {
            lt_hash: LtHash::identity(),
            lamports: 0,
            data_len: 0,
            owner: None,
        }
    }

    /// What a record that *was* on disk summarises to.
    fn of(rec: &AccountRecord) -> Self {
        Self {
            lt_hash: record_lt_hash(rec),
            lamports: rec.lamports,
            data_len: rec.data.len() as u64,
            owner: Some(rec.owner),
        }
    }
}

/// The running totals that let startup skip a full scan.
///
/// Signed deltas because a write can remove more than it adds -- a closed
/// account subtracts its lamports and its data. An i128 so the intermediate
/// cannot wrap even if every account in the batch is being deleted.
#[derive(Clone, Copy, Debug, Default)]
struct Totals {
    capitalization: i128,
    data_len: i128,
    live_accounts: i128,
}

impl StateStore {
    /// Open or create the store.
    pub fn open(path: impl AsRef<Path>, config: StoreConfig) -> Result<Self, StoreError> {
        if config.record_capacity < config.active_accounts {
            return Err(StoreError::BadConfig {
                records: config.record_capacity,
                active: config.active_accounts,
            });
        }
        let path = path.as_ref().to_path_buf();
        std::fs::create_dir_all(&path).ok();

        let options = DatabaseOptions {
            page_size: Some(PageSize::Set(config.page_size)),
            max_tables: Some(8),
            mode: Mode::ReadWrite(ReadWriteOptions {
                // Durability comes from the checkpoint plus replay, not from
                // each commit. See the module docs.
                sync_mode: SyncMode::NoMetaSync,
                min_size: None,
                max_size: Some(config.max_size_bytes),
                growth_step: Some(config.growth_step_bytes),
                shrink_threshold: Some(config.shrink_threshold_bytes),
            }),
            ..Default::default()
        };
        let db: Database<NoWriteMap> =
            Database::open_with_options(&path, options).map_err(|source| StoreError::Open {
                path: path.display().to_string(),
                source,
            })?;

        // Create the tables, settle the schema version and read back the
        // lattice hash in one transaction, so a fresh store is never left
        // half-initialised.
        let lt_hash;
        {
            let txn = db.begin_rw_txn()?;
            let accounts = txn.create_table(Some(TABLE_ACCOUNTS), Default::default())?;
            let meta = txn.create_table(Some(TABLE_META), Default::default())?;
            // Created unconditionally even when no owners are indexed: an
            // absent table would make every later open_table fail, and a
            // store whose config gains an owner later must not need a rebuild.
            let _owner_index = txn.create_table(Some(TABLE_OWNER_INDEX), Default::default())?;
            let _ = accounts;
            match txn.get::<Vec<u8>>(&meta, META_SCHEMA)? {
                None => {
                    txn.put(
                        &meta,
                        META_SCHEMA,
                        SCHEMA_VERSION.to_le_bytes(),
                        WriteFlags::UPSERT,
                    )?;
                    // A new store's totals are known exactly: it is empty.
                    // Seeding them is what lets every later write maintain
                    // them, instead of a scan having to establish a base
                    // first. An EXISTING store is left alone -- absent totals
                    // there mean "unknown", which is the truth.
                    for key in [META_CAPITALIZATION, META_DATA_LEN, META_LIVE_ACCOUNTS] {
                        txn.put(&meta, key, 0u64.to_le_bytes(), WriteFlags::UPSERT)?;
                    }
                }
                Some(bytes) => {
                    let found = u64::from_le_bytes(
                        bytes
                            .get(0..8)
                            .and_then(|b| b.try_into().ok())
                            .unwrap_or([0; 8]),
                    );
                    if found != SCHEMA_VERSION {
                        return Err(StoreError::Schema { found });
                    }
                }
            }
            // A store written before the hash existed has no entry, which is
            // indistinguishable from an empty store. Both start at the
            // identity; see `lt_hash` for why that is a real caveat and not a
            // detail.
            lt_hash = match txn.get::<Vec<u8>>(&meta, META_LT_HASH)? {
                Some(bytes) => accounts_lt_hash::decode(&bytes)
                    .map_err(|e| StoreError::BadLtHash(e.to_string()))?,
                None => LtHash::identity(),
            };
            txn.commit()?;
        }

        Ok(Self {
            index: ColoredIndex::with_capacity(config.active_accounts),
            records: RecordSlab::with_capacity(config.record_capacity),
            db,
            path,
            config,
            lt_hash,
            stats: StoreStats::default(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &StoreConfig {
        &self.config
    }

    /// Bytes the RAM tier occupies: index slots plus the record slot array.
    /// Excludes the account data each record owns on the heap.
    pub fn ram_bytes(&self) -> usize {
        self.index.memory_bytes() + self.records.memory_bytes()
    }

    /// Accounts currently resident.
    pub fn resident(&self) -> usize {
        self.index.len()
    }

    /// Records occupying arena slots.
    ///
    /// Deliberately not the same number as [`StateStore::resident`], and the
    /// gap is the interesting part: a negative-cache entry owns a record too,
    /// and a replaced record keeps its slot until the next reclaim. A gap that
    /// grows without bound is a slot leak, which shows up as `RamFull` long
    /// before the configured capacity is really in use.
    pub fn record_slots_live(&self) -> usize {
        self.records.len()
    }

    pub fn stats(&self) -> StoreStatsSnapshot {
        self.stats.snapshot()
    }

    /// The index's own counters. Separate from [`StateStore::stats`] because
    /// these describe the index, not the store: probes that ran the whole
    /// budget, and entries retired for naming a slot they no longer describe.
    pub fn index_stats(&self) -> colored_index::StatsSnapshot {
        self.index.stats.snapshot()
    }

    /// The longest run of slots an insert cannot use.
    ///
    /// This, not the load factor, is what decides whether an insert succeeds,
    /// and until now nothing reported it: bc2 refused a write on 2026-12-15 at
    /// 18.9% live load and the only evidence was the `TableFull` itself, after
    /// the fact. A run approaching `max_probe` is the warning that was missing.
    ///
    /// O(capacity) — a scan of every slot — so this belongs in a per-settle
    /// report, never on a read path.
    pub fn index_longest_blocking_run(&self) -> usize {
        self.index.longest_blocking_run()
    }

    /// Read an account, making it resident if it was not.
    ///
    /// On a RAM hit this is a lookup and a dereference, no locks. On a miss it
    /// opens a short MDBX read transaction, decodes the record into the slab,
    /// and records the result — including a negative-cache entry when the
    /// account does not exist, so a repeated miss costs nothing.
    pub fn get(&self, key: &Pubkey) -> Result<Option<&AccountRecord>, StoreError> {
        match self.index.lookup(key, &self.records) {
            Lookup::Resident { arena_slot, .. } => {
                self.stats.ram_hits.fetch_add(1, Ordering::Relaxed);
                // The entry exists, so its record does -- but a record with
                // zero lamports is a closed account, which is to say no
                // account. Returning it would make the answer depend on
                // whether the record happened to have been evicted yet, and a
                // replayer whose view of an account's existence depends on
                // cache state is not deterministic.
                Ok(self.record_at(arena_slot).filter(|r| r.lamports != 0))
            }
            Lookup::Absent { .. } => {
                self.stats.negative_hits.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
            // Another thread is loading it. Rather than block, fall through to
            // our own read: duplicate work is cheaper than a wait here, and
            // whichever insert lands second simply replaces the first.
            Lookup::InFlight | Lookup::Miss => self.load_from_store(key),
        }
    }

    /// Read without making the account resident.
    ///
    /// For a caller that wants one account and does not want it to displace
    /// something hot — a one-off RPC-style query rather than replay.
    pub fn get_uncached(&self, key: &Pubkey) -> Result<Option<AccountRecord>, StoreError> {
        match self.index.lookup(key, &self.records) {
            Lookup::Resident { arena_slot, .. } => {
                self.stats.ram_hits.fetch_add(1, Ordering::Relaxed);
                // Same rule as `get`: zero lamports is not an account.
                return Ok(self
                    .record_at(arena_slot)
                    .filter(|r| r.lamports != 0)
                    .cloned());
            }
            Lookup::Absent { .. } => {
                self.stats.negative_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            Lookup::InFlight | Lookup::Miss => {}
        }
        self.read_store(key)
    }

    fn record_at(&self, arena_slot: u64) -> Option<&AccountRecord> {
        u32::try_from(arena_slot)
            .ok()
            .and_then(|s| self.records.get(s))
    }

    /// One short read transaction. Kept deliberately brief: an open reader
    /// pins pages and stops the writer reclaiming them.
    fn read_store(&self, key: &Pubkey) -> Result<Option<AccountRecord>, StoreError> {
        self.stats.store_reads.fetch_add(1, Ordering::Relaxed);
        let txn = self.db.begin_ro_txn()?;
        let table = txn.open_table(Some(TABLE_ACCOUNTS))?;
        // `Cow`, not `Vec<u8>`, and decoded before the transaction is dropped.
        //
        // In a read-only transaction libmdbx hands back `Cow::Borrowed`
        // pointing into the memory map, which is sound for as long as the
        // transaction lives -- the crate's own zero-copy contract says so, and
        // says why it must copy in a read-write one. `decode` then makes the
        // single allocation the returned record actually owns: its account
        // data. Asking for a `Vec<u8>` instead copied the whole record into a
        // buffer allocated for this one call, which `decode` immediately
        // copied again. Two allocations and one full copy per store read, on
        // the path that runs 300,000 to 400,000 times a minute when the RAM
        // tier is not absorbing.
        let found = txn.get::<std::borrow::Cow<[u8]>>(&table, key)?;
        let decoded = match &found {
            Some(bytes) => Some(codec::decode(*key, bytes)?),
            None => None,
        };
        drop(found);
        drop(txn);
        match decoded {
            Some(record) => {
                // A zero-lamport row is a closed account, which is to say no
                // account -- the same rule `get` and `get_uncached` apply to a
                // resident record. It has to be applied *here* too, because
                // this is the cold path: without it the first read of such a
                // key returned the record and the second returned None, once
                // the resident filter started applying. An account's existence
                // would then depend on whether it had been read before, which
                // is not something a replayer can be allowed to disagree with
                // itself about.
                //
                // Reachable whenever a zero-lamport row is in the table, which
                // `bulk_load` produces: snapshot-reader feeds it append-vec
                // contents, and append-vecs do store zero-lamport accounts. So
                // this is the state an authoritative-mode node starts from.
                if record.lamports == 0 {
                    self.stats.store_misses.fetch_add(1, Ordering::Relaxed);
                    return Ok(None);
                }
                Ok(Some(record))
            }
            None => {
                self.stats.store_misses.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
        }
    }

    fn load_from_store(&self, key: &Pubkey) -> Result<Option<&AccountRecord>, StoreError> {
        match self.read_store(key)? {
            Some(record) => {
                let slot = self.records.insert(record).map_err(|e| {
                    self.stats.ram_full.fetch_add(1, Ordering::Relaxed);
                    StoreError::RamFull(e)
                })?;
                self.index
                    .insert_resident(key, u64::from(slot), &self.records)
                    .map_err(|e| {
                        self.records.retire(slot);
                        StoreError::IndexFull(e)
                    })?;
                Ok(self.records.get(slot))
            }
            None => {
                // Negative-cache it, which costs a slot because the entry has
                // to carry its key for the match to be exact.
                let placeholder = AccountRecord::empty(*key, 0);
                let slot = self.records.insert(placeholder).map_err(|e| {
                    self.stats.ram_full.fetch_add(1, Ordering::Relaxed);
                    StoreError::RamFull(e)
                })?;
                self.index
                    .insert_absent(key, u64::from(slot), &self.records)
                    .map_err(|e| {
                        self.records.retire(slot);
                        StoreError::IndexFull(e)
                    })?;
                Ok(None)
            }
        }
    }

    /// Make a record resident and mark it as changed since the last flush.
    ///
    /// Returns the slot of the record it displaced, if any, so the caller can
    /// retire it — the previous value is also what an accounts lattice hash
    /// update needs, and it is already in hand here.
    pub fn put(&self, mut record: AccountRecord) -> Result<(), StoreError> {
        let key = record.key;
        // An absent entry counts here exactly as a resident one does. A
        // negative-cache entry owns a placeholder record that carries its key,
        // and overwriting the entry is the last thing that references that
        // slot. Leaving it unretired leaks one arena slot for every account
        // that was read before it existed -- which is most new accounts -- and
        // nothing reclaims it later: `reclaim` only returns retired slots, and
        // eviction only retires what the index still points at. The arena then
        // fills monotonically until `put` fails with RamFull, which the seam
        // treats as a lost write and stops serving over.
        // Carry the disk value forward instead of making the settle read it
        // back. See `PreImage`: this is the information `put`'s own doc comment
        // has always said is "already in hand here", and the settle was
        // spending 200,000-400,000 random reads per cycle recovering it.
        //
        // The dirty bit is what makes this sound. A *clean* resident entry was
        // either read from the store or written by the last settle, so its
        // record is what is on disk -- `take_dirty` clears the bit at the start
        // of every flush, which is what makes "clean" mean "flushed". A *dirty*
        // entry is an intra-cycle rewrite, so the disk value is whatever that
        // record already carries, and inheriting it collapses the chain to one
        // old record per key however many times the account is written.
        let previous = match self.index.lookup(&key, &self.records) {
            Lookup::Resident { arena_slot, dirty } => {
                let slot32 = u32::try_from(arena_slot).ok();
                record.pre_image = match slot32.and_then(|s| self.records.get(s)) {
                    Some(old) if !dirty => PreImage::Was(std::sync::Arc::new(old.clone())),
                    Some(old) => old.pre_image.clone(),
                    // The entry pointed at a slot that is gone. Nothing is
                    // known, so the settle reads it, exactly as before.
                    None => PreImage::Unknown,
                };
                slot32
            }
            Lookup::Absent { arena_slot } => {
                // A negative-cache entry is a proof that the store holds
                // nothing for this key, which is all the settle needs.
                record.pre_image = PreImage::Absent;
                u32::try_from(arena_slot).ok()
            }
            _ => None,
        };
        let slot = self.records.insert(record).map_err(|e| {
            self.stats.ram_full.fetch_add(1, Ordering::Relaxed);
            StoreError::RamFull(e)
        })?;
        self.index
            .insert_resident(&key, u64::from(slot), &self.records)
            .map_err(|e| {
                self.records.retire(slot);
                StoreError::IndexFull(e)
            })?;
        self.index.set_dirty(&key, &self.records);
        if let Some(old) = previous {
            // The index no longer points at it; it becomes allocatable at the
            // next reclaim, not now, because a reader may still hold it.
            self.records.retire(old);
        }
        Ok(())
    }

    /// Accounts changed since the last flush.
    pub fn dirty_len(&self) -> usize {
        self.index.dirty_len()
    }

    /// Write every dirty record to MDBX and record `slot` as the checkpoint,
    /// in one transaction.
    ///
    /// Records are sorted by key before writing: MDBX stores them in key
    /// order, so a sorted batch touches each leaf page once instead of
    /// revisiting it. An account whose lamports are zero is deleted rather
    /// than stored — a closed account should not survive in the store.
    ///
    /// Either the whole batch and the checkpoint land, or neither does. On
    /// failure the dirty marks are restored, so the next flush retries them
    /// rather than losing the changes.
    pub fn flush(&mut self, slot: u64) -> Result<FlushReport, StoreError> {
        let prepared = self.flush_prepare();
        let commit = self.flush_write(&prepared, slot)?;
        Ok(self.flush_install(commit))
    }

    /// Take the dirty set and put it in the order MDBX wants it.
    ///
    /// The first of the three phases `flush` is made of. They are separate so
    /// that a caller holding the store behind a lock can take the long one
    /// ([`StateStore::flush_write`]) under a *shared* borrow, leaving reads and
    /// writes running while the settle is in flight. On a mainnet follower the
    /// write transaction takes 60-100 s, and a settle that holds the store
    /// exclusively for that long costs about a quarter of wall-clock
    /// throughput -- which is the whole margin the node had over the cluster.
    ///
    /// What makes the shared borrow sound is the arena's own rule: a retired
    /// slot becomes allocatable only in `RecordSlab::reclaim`, which takes
    /// `&mut self`. So while this borrow lives, no slot in the batch can be
    /// reused or dropped, and every `records.get` in the write phase is still
    /// looking at the value this phase saw. The borrow checker is the proof;
    /// there is no epoch counter and nothing to get wrong at runtime.
    ///
    /// A concurrent `put` to a key in the batch allocates a *new* slot, retires
    /// the old one and marks the new one dirty. The batch keeps the old slot,
    /// so the settle commits the value as of this moment and the newer value
    /// goes out with the next settle. That is a consistent cut, which is what
    /// a checkpoint has to be.
    #[must_use = "a prepared batch must be written or restored, or its changes stay only in RAM"]
    pub fn flush_prepare(&self) -> FlushBatch {
        let dirty = self.index.take_dirty();
        // Collect and sort by key for page locality.
        let mut reaches: Option<u64> = None;
        let mut batch: Vec<BatchEntry> = dirty
            .iter()
            .filter_map(|s| {
                let slot32 = u32::try_from(*s).ok()?;
                let rec = self.records.get(slot32)?;
                reaches = Some(reaches.map_or(rec.slot, |r: u64| r.max(rec.slot)));
                Some(BatchEntry {
                    key: rec.key,
                    arena_slot: *s,
                    record: rec.clone(),
                })
            })
            .collect();
        batch.sort_unstable_by_key(|e| e.key);
        FlushBatch {
            dirty,
            batch,
            reaches,
        }
    }

    /// Give a prepared cut back without writing it.
    ///
    /// Restores the dirty marks `flush_prepare` cleared, so the next settle
    /// picks the records up again. A caller that holds a cut waiting for a
    /// bank snapshot needs this for the case where the snapshot never comes:
    /// dropping the `FlushBatch` on its own would leave every record in it
    /// clean and unwritten, which is a silent loss of exactly the writes the
    /// cut was taken to protect.
    ///
    /// Returns how many marks were restored. An entry evicted in the meantime
    /// is skipped, as in [`ColoredIndex::restore_dirty`].
    pub fn flush_discard(&self, prepared: FlushBatch) -> usize {
        self.index.restore_dirty(&prepared.dirty)
    }

    /// Write a prepared batch and commit it, without needing the store
    /// exclusively.
    ///
    /// The second and longest phase. On failure the dirty marks are put back
    /// here, so a caller that drops the batch after an error has still lost
    /// nothing. On success the committed hash is returned rather than stored:
    /// moving the in-memory one needs [`StateStore::flush_install`], and the
    /// order matters -- see its comment.
    pub fn flush_write(
        &self,
        prepared: &FlushBatch,
        slot: u64,
    ) -> Result<FlushCommit, StoreError> {
        if prepared.dirty.is_empty() {
            // Nothing dirty, so the hash cannot have moved and the stored
            // one is already right. The checkpoint slot is not advanced on
            // disk either, which is correct: no new state was committed.
            return Ok(FlushCommit {
                report: FlushReport {
                    checkpoint_slot: slot,
                    ..Default::default()
                },
                timing: FlushTiming::default(),
                spent: Vec::new(),
                new_lt_hash: None,
            });
        }

        // The checkpoint must describe what is being committed under it.
        //
        // The label is the caller's: the bank slot of whichever snapshot
        // request asked for this settle. The batch is everything that was
        // dirty. Those are set minutes apart -- a snapshot request is created
        // when its bank roots and the flush may not start until a previous one
        // finishes -- and replay keeps rooting slots in between, so the batch
        // routinely reaches past the label. Committed anyway, the store holds
        // state from after the slot it claims, and because this is one
        // collapsed view keyed by pubkey it cannot be rolled back to meet a
        // bank: the pair is unbootable and costs a re-bootstrap. Measured once
        // at 196 GB, with the checkpoint at 477172097 and the batch reaching
        // 477172740 -- 0.78 SOL of fee burn apart, which is all the error
        // message said.
        //
        // Refusing is the right outcome and not a new one: the caller already
        // declines to take a snapshot it cannot vouch for, and the slots above
        // the last bank are re-replayed from the blockstore on the next start.
        // `flush_write` restores the dirty marks on the way out, so nothing is
        // lost by refusing -- the next settle retries them.
        if let Some(reaches) = prepared.reaches {
            if reaches > slot {
                self.index.restore_dirty(&prepared.dirty);
                return Err(StoreError::BatchAboveCheckpoint {
                    checkpoint: slot,
                    batch_reaches: reaches,
                });
            }
        }

        // The batch is sorted, so the window readers walk the tree in key
        // order too, and `write_batch` warms it as it goes rather than all at
        // once up front -- see the window comment there.
        match self.write_batch(&prepared.batch, slot) {
            Ok(outcome) => {
                // A closed account is gone from MDBX, so its index entry
                // becomes a negative-cache entry: a later lookup answers "no
                // such account" without a disk read. The entry keeps pointing
                // at its record, which is what the index needs for its
                // full-key compare, so this costs no extra memory -- it is the
                // same slot, relabelled.
                //
                // Conditional on the slot, because this phase does not hold the
                // store exclusively: an account closed at `slot` can have been
                // created again while the transaction was committing, and
                // labelling *that* entry absent would answer "no such account"
                // for an account that exists. `insert_absent_if_at` declines
                // when the entry has moved on, and the newer write carries its
                // own dirty mark to the next settle.
                for (key, arena_slot) in &outcome.closed {
                    self.index
                        .insert_absent_if_at(key, *arena_slot, &self.records);
                }
                Ok(FlushCommit {
                    report: outcome.report,
                    spent: prepared.dirty.clone(),
                    timing: FlushTiming {
                        prefetch: outcome.prefetch,
                        decile_us: outcome.decile_us,
                        decile_records: outcome.decile_records,
                        pre_image_hits: outcome.pre_image_hits,
                        pre_image_reads: outcome.pre_image_reads,
                        commit_us: outcome.commit_us,
                        other_us: outcome.total_us.saturating_sub(
                            outcome.commit_us + outcome.decile_us.iter().sum::<u64>(),
                        ),
                    },
                    new_lt_hash: Some(outcome.new_total),
                })
            }
            Err(e) => {
                // Put the marks back: those changes exist only in RAM. The
                // hash is untouched, so it still matches what is on disk.
                self.index.restore_dirty(&prepared.dirty);
                Err(e)
            }
        }
    }

    /// Move the in-memory lattice hash onto the state the write phase
    /// committed.
    ///
    /// The third phase, and the only one that needs the store exclusively --
    /// one field assignment, microseconds. It is separate because the hash must
    /// not move before the transaction commits: until then the in-memory hash
    /// still describes what is actually on disk, and that is the invariant the
    /// field's own comment states. Between the commit and this call the
    /// relationship is inverted -- disk is ahead of RAM by one settle -- which
    /// is the safe direction: the hash still describes state that is durably
    /// stored, just not the newest.
    ///
    /// Takes the commit by value so it cannot be installed twice.
    pub fn flush_install(&mut self, commit: FlushCommit) -> FlushReport {
        if let Some(hash) = commit.new_lt_hash {
            self.lt_hash = hash;
        }
        // Release the pre-images this flush consumed. Each one holds the
        // previous record's `Arc` alive, and the records are now themselves the
        // disk value -- their index entries are clean, so the next `put` takes
        // its pre-image from them rather than from this field. Keeping them
        // would retain a second copy of every account written once and then
        // left idle, which on a memory-bound box is the difference between this
        // change paying for itself and not.
        //
        // `&mut self` is what makes writing into the arena sound at all; see
        // `RecordSlab::get_mut`.
        for slot in &commit.spent {
            if let Some(s32) = u32::try_from(*slot).ok() {
                if let Some(rec) = self.records.get_mut(s32) {
                    rec.pre_image = PreImage::Unknown;
                }
            }
        }
        commit.report
    }

    /// Write the batch and return the report together with the lattice hash
    /// the committed state now has.
    ///
    /// The hash is computed here, rather than in `put`, because this is the one
    /// place the *previous* value of every changed account is cheaply in hand:
    /// MDBX is about to be asked for that key's page anyway, so reading the old
    /// record first is a warm read. Computing it in `put` would instead turn
    /// every blind write into a disk read, since a non-resident account's
    /// absence from RAM says nothing about whether it exists on disk — and
    /// getting that wrong would silently omit the old state from the hash.
    /// Warm the page cache for the records `write_batch` is about to read.
    ///
    /// The flush reads the *old* value of every dirty record -- for the
    /// lattice-hash delta and the running totals -- and does it one key at a
    /// time inside the write transaction. Measured on a mainnet follower, that
    /// is what the flush spends its time on, and the cost is latency rather
    /// than bandwidth:
    ///
    /// ```text
    /// 236,519 records in 171.17s  =  1,382 records/s  (723.7 us/record)
    /// device: r/s ~4,500  w/s ~1,400  util only ~35%
    /// ARC: hits 39.26M  misses 1.24M  (96.9% hit rate)
    /// ```
    ///
    /// 4,500 reads/s over 1,382 records/s is 3.3 reads per record, the ARC
    /// misses match the device read rate exactly, and 3.4 misses at ~0.21ms
    /// each predicts 720 us/record against the 723.7 measured. Utilisation
    /// stays at 35% because the reads are issued serially at queue depth ~1 --
    /// an NVMe that serves 4,800 serial reads/s serves far more in parallel.
    ///
    /// The same flush costs 42.4 us/record when the cache is already warm,
    /// which happened once by accident: the first flush after `bulk_load`,
    /// while the ARC still held the pages it had just written. 17x, from cache
    /// residency alone.
    ///
    /// So this reads the same keys first, in parallel, and throws the values
    /// away. Nothing is computed from them and nothing is written; the only
    /// effect is that the pages are resident when the serial pass asks. A
    /// failed prefetch is not an error -- the flush then reads from disk
    /// exactly as it did before, which is the behaviour this replaces.
    ///
    /// Not worth its thread setup for a small batch, which is also the case
    /// where the flush is already fast.
    /// One reader thread, following the write cursor.
    ///
    /// Reads keys `t`, `t+threads`, `t+2*threads`, ... but never behind the
    /// cursor and never more than `window` ahead of it. Behind is wasted work,
    /// because the writer has already read that key; too far ahead is the
    /// original bug, because the page is evicted before the writer arrives.
    ///
    /// Sleeps rather than spins when it is at the window edge: eight threads
    /// spinning would take eight cores from a box that has sixteen and is
    /// running two other chains, to save a wait that is measured in
    /// microseconds.
    ///
    /// Every failure returns a report rather than panicking. A reader that
    /// cannot open a transaction contributes nothing and says so, and the
    /// writer's own serial read still produces the correct answer -- the
    /// prefetch is an optimisation and is never load-bearing for correctness.
    fn warm_ahead(
        &self,
        batch: &[BatchEntry],
        cursor: &AtomicUsize,
        stop: &AtomicBool,
        t: usize,
        threads: usize,
        window: usize,
    ) -> PrefetchReport {
        let started = std::time::Instant::now();
        let fail = |started: std::time::Instant| PrefetchReport {
            keys: 0,
            readers_ok: 0,
            readers_failed: 1,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
        let Ok(txn) = self.db.begin_ro_txn() else {
            return fail(started);
        };
        let Ok(accounts) = txn.open_table(Some(TABLE_ACCOUNTS)) else {
            return fail(started);
        };
        let mut i = t;
        let mut keys = 0usize;
        while !stop.load(Ordering::Relaxed) {
            let c = cursor.load(Ordering::Relaxed);
            if i < c {
                // The writer has overtaken this thread; rejoin ahead of it.
                i = c + t;
            }
            if i >= batch.len() {
                break;
            }
            if i >= c.saturating_add(window) {
                std::thread::sleep(std::time::Duration::from_micros(200));
                continue;
            }
            // Into the thread's own buffer rather than a fresh `Vec` per
            // key. See `mod scratch`, including why the cheaper-looking
            // decoders do not warm anything.
            let _ = txn.get::<Scratched>(&accounts, &batch[i].key);
            keys += 1;
            i += threads;
        }
        PrefetchReport {
            keys,
            readers_ok: 1,
            readers_failed: 0,
            elapsed_us: started.elapsed().as_micros() as u64,
        }
    }

    fn write_batch(&self, batch: &[BatchEntry], slot: u64) -> Result<BatchOutcome, StoreError> {
        // Decile timing, because the question about the prefetch is a question
        // about *shape*. See `FlushTiming`.
        let t_batch = std::time::Instant::now();
        let mut marks = [0u64; 10];
        let mut mark_records = [0u32; 10];
        let mut next_k = 1usize;
        let n_total = batch.len();

        let txn = self.db.begin_rw_txn()?;
        let accounts = txn.open_table(Some(TABLE_ACCOUNTS))?;
        let meta = txn.open_table(Some(TABLE_META))?;
        let owner_index = txn.open_table(Some(TABLE_OWNER_INDEX))?;

        let mut buf = Vec::with_capacity(codec::FIXED_LEN + 256);
        let mut written = 0usize;
        let mut deleted = 0usize;
        let mut value_bytes = 0usize;
        let mut delta = Delta::new();
        let mut totals = Totals::default();
        let mut closed: Vec<(Pubkey, u64)> = Vec::new();
        let mut pre_image_hits = 0usize;
        let mut pre_image_reads = 0usize;

        // Sliding window. The prefetch used to be one pass over the whole
        // batch before the write loop started, and that is the wrong lifetime:
        // it warmed ~180,000 pre-images in about three seconds and the serial
        // write then took 125 s to consume them, during which the pool moves
        // ~18 GB through a 16 GB ARC shared with two other chains. The pages
        // warmed first were evicted long before the cursor reached them, so the
        // batch got queue depth 8 for three seconds and queue depth 1 for the
        // remaining 122.
        //
        // So the warming follows the cursor instead. Eight threads read ahead
        // of the write position, bounded to WINDOW keys, which keeps two things
        // true at once: the read-ahead distance is short enough that a warmed
        // page is still resident when the write arrives, and there are always
        // eight reads outstanding rather than one. Measured on this pool,
        // random 4 KiB reads go 8,477 IOPS at one thread to 82,185 at eight.
        //
        // It degrades to the old behaviour rather than failing: if the readers
        // cannot keep up, or cannot open a transaction at all, the serial
        // `stored_summary` read below still happens exactly as it did before.
        const WINDOW: usize = 16_384;
        const THREADS: usize = 8;
        // Below this, the flush is already quick and eight threads plus eight
        // read transactions cost more than they save.
        const MIN_BATCH: usize = 8_192;
        let cursor = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let prefetch = std::thread::scope(|scope| -> Result<PrefetchReport, StoreError> {
            let readers: Vec<_> = if n_total >= MIN_BATCH {
                (0..THREADS)
                    .map(|t| {
                        let (cursor, stop) = (&cursor, &stop);
                        scope.spawn(move || {
                            self.warm_ahead(batch, cursor, stop, t, THREADS, WINDOW)
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };

        for (n, entry) in batch.iter().enumerate() {
            cursor.store(n, Ordering::Relaxed);
                // At the top, so the `continue`s below cannot skip a boundary.
                while next_k <= 10 && n >= n_total * next_k / 10 {
                    marks[next_k - 1] = t_batch.elapsed().as_micros() as u64;
                    mark_records[next_k - 1] = u32::try_from(n).unwrap_or(u32::MAX);
                    next_k += 1;
                }
                // The copy taken when the cut was made, not whatever the
                // arena holds now. See `BatchEntry`.
                let (key, rec) = (&entry.key, &entry.record);
                // The previous state, from the cheapest source that knows it.
                //
                // `put` carries the disk value forward when it displaced it, so
                // in steady state this is a struct field rather than a random
                // read in a 523 GB tree -- which is what the settle spent 400
                // to 1,400 us per record on, against 42 us when the page
                // happened to be warm. `Unknown` still reads, so a record whose
                // predecessor was never resident costs exactly what it did
                // before.
                //
                // A key that is absent hashes to the identity, which is also
                // what a zero-lamport account hashes to, so creation needs no
                // special case.
                let before = match &rec.pre_image {
                    PreImage::Was(old) => {
                        pre_image_hits += 1;
                        StoredSummary::of(old)
                    }
                    PreImage::Absent => {
                        pre_image_hits += 1;
                        StoredSummary::absent()
                    }
                    PreImage::Unknown => {
                        pre_image_reads += 1;
                        Self::stored_summary(&txn, &accounts, key)?
                    }
                };
                delta.change(&before.lt_hash, &record_lt_hash(rec));

                // The totals move by the difference, so creation, update and
                // deletion are the same arithmetic. `before` is zeroed when
                // nothing was stored, which makes creation fall out for free.
                totals.capitalization += i128::from(rec.lamports) - i128::from(before.lamports);
                totals.data_len += i128::from(rec.data.len() as u64) - i128::from(before.data_len);
                let was_live = before.owner.is_some() && before.lamports != 0;
                let is_live = rec.lamports != 0;
                totals.live_accounts += i128::from(is_live) - i128::from(was_live);

                // The owner index tracks only configured owners, and an account
                // can change owner, so the stale entry has to go whether or not
                // the new owner is tracked.
                if !self.indexed_owners().is_empty() {
                    // Nested rather than a let-chain: this crate is on an
                    // older edition than the fork and they are not allowed here.
                    if let Some(old_owner) = before.owner {
                        if old_owner != rec.owner && self.indexed_owners().contains(&old_owner) {
                            let _ = txn.del(&owner_index, Self::owner_key(&old_owner, key), None)?;
                        }
                    }
                    if is_live && self.indexed_owners().contains(&rec.owner) {
                        txn.put(
                            &owner_index,
                            Self::owner_key(&rec.owner, key),
                            [],
                            WriteFlags::UPSERT,
                        )?;
                    }
                }

                if rec.lamports == 0 {
                    // A closed account. Deleting is what keeps the store from
                    // accumulating husks, and the index holds it as a
                    // negative-cache entry. Its hash is the identity, so the delta
                    // above has already removed it from the total.
                    if txn.del(&accounts, key, None)? {
                        deleted += 1;
                    }
                    // A closed account owns nothing, so its index entry goes too.
                    if !self.indexed_owners().is_empty()
                        && self.indexed_owners().contains(&rec.owner)
                    {
                        let _ = txn.del(&owner_index, Self::owner_key(&rec.owner, key), None)?;
                    }
                    closed.push((*key, entry.arena_slot));
                    continue;
                }
                codec::encode(rec, &mut buf);
                value_bytes += buf.len();
                txn.put(&accounts, key, &buf, WriteFlags::UPSERT)?;
                written += 1;
        }

            stop.store(true, Ordering::Relaxed);
            Ok(readers
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .fold(PrefetchReport::default(), |a, b| PrefetchReport {
                    keys: a.keys + b.keys,
                    readers_ok: a.readers_ok + b.readers_ok,
                    readers_failed: a.readers_failed + b.readers_failed,
                    elapsed_us: a.elapsed_us.max(b.elapsed_us),
                }))
        })?;

        while next_k <= 10 {
            marks[next_k - 1] = t_batch.elapsed().as_micros() as u64;
            mark_records[next_k - 1] = u32::try_from(n_total).unwrap_or(u32::MAX);
            next_k += 1;
        }
        let mut decile_us = [0u64; 10];
        let mut decile_records = [0u32; 10];
        for k in 0..10 {
            let (prev_us, prev_n) = if k == 0 {
                (0, 0)
            } else {
                (marks[k - 1], mark_records[k - 1])
            };
            decile_us[k] = marks[k].saturating_sub(prev_us);
            decile_records[k] = mark_records[k].saturating_sub(prev_n);
        }

        let new_total = delta.applied_to(&self.lt_hash);

        // The checkpoint and the hash go in the same transaction as the
        // records, so the store is never consistent with a slot — or a hash —
        // it has not fully written.
        txn.put(
            &meta,
            META_CHECKPOINT_SLOT,
            slot.to_le_bytes(),
            WriteFlags::UPSERT,
        )?;
        txn.put(
            &meta,
            META_LT_HASH,
            accounts_lt_hash::encode(&new_total),
            WriteFlags::UPSERT,
        )?;
        // Same transaction as the records and the hash: a total that could be
        // committed without the writes it describes would be worse than no
        // total at all, because it would be believed.
        Self::apply_totals(&txn, &meta, &totals)?;
        // And for the same reason as in `bulk_load`: a flush that maintained
        // no owner's index must not leave the store claiming coverage.
        Self::narrow_owner_claim(&txn, &meta, &self.config.indexed_owners)?;
        // Timed on its own. The record loop is ~50% of the settle and the rest
        // has never been attributed to anything -- three guesses so far, all
        // about the loop. MDBX holds every modified page in its dirty list
        // until here, so for a 250,000-record batch this is where ~8 GB of
        // 32 KB pages are written, the freelist is reconciled and the meta page
        // goes down. Whether that is the other half is now answerable.
        let t_commit = std::time::Instant::now();
        txn.commit()?;
        let commit_us = t_commit.elapsed().as_micros() as u64;

        Ok(BatchOutcome {
            report: FlushReport {
                written,
                deleted,
                value_bytes,
                checkpoint_slot: slot,
                lt_hash_changes: delta.changes(),
            },
            new_total,
            closed,
            decile_us,
            decile_records,
            prefetch,
            pre_image_hits,
            pre_image_reads,
            commit_us,
            total_us: t_batch.elapsed().as_micros() as u64,
        })
    }

    /// The accounts lattice hash of the state as of the last flush.
    ///
    /// This is the number the cluster also publishes, so a follower that
    /// computes a different one has diverged. It is bit-identical to Agave's
    /// -- pinned against Agave's own known-answer vector in
    /// `accounts-lt-hash/tests/vectors.rs`.
    ///
    /// Two caveats, both real:
    ///
    /// * It describes the state **as of the last flush**, not after the last
    ///   `put`. The hash is computed inside the flush transaction, because that
    ///   is the only place the previous on-disk value of every changed account
    ///   is cheaply in hand. A per-slot hash therefore needs a per-slot flush.
    /// * It is only meaningful if the store's whole history was hashed. A store
    ///   whose accounts arrived before this existed, or through a path that did
    ///   not maintain it, reports a hash over the changes it saw rather than
    ///   over its contents, and there is no way to tell the two apart from the
    ///   value. Rebuilding it means scanning every account.
    pub fn lt_hash(&self) -> &LtHash {
        &self.lt_hash
    }

    /// A 32-byte digest of [`StateStore::lt_hash`], for logging and comparison
    /// where 2 KiB is unwieldy.
    pub fn lt_hash_checksum(&self) -> Checksum {
        self.lt_hash.checksum()
    }

    /// Recompute the lattice hash by scanning every stored account.
    ///
    /// This is the ground truth the incrementally maintained
    /// [`StateStore::lt_hash`] is supposed to equal, and the only way to
    /// establish a hash for a store whose history was not hashed. It reads the
    /// whole table, so it costs a full pass over the store — minutes at
    /// mainnet scale, not something to do per slot.
    ///
    /// Note that it hashes what is **on disk**, so anything dirty in RAM is not
    /// included. Flush first, or the two will differ by exactly those changes.
    pub fn recompute_lt_hash(&self) -> Result<LtHash, StoreError> {
        let txn = self.db.begin_ro_txn()?;
        let accounts = txn.open_table(Some(TABLE_ACCOUNTS))?;
        let mut cursor = txn.cursor(&accounts)?;
        let mut total = LtHash::identity();
        for row in cursor.iter_start::<Vec<u8>, Vec<u8>>() {
            let (key, value) = row?;
            let key: Pubkey = key
                .as_slice()
                .try_into()
                .map_err(|_| StoreError::BadLtHash(format!("a key is {} bytes", key.len())))?;
            total.mix_in(&record_lt_hash(&codec::decode(key, &value)?));
        }
        Ok(total)
    }

    /// Everything Agave's index generation computes, **without scanning** when
    /// the store already knows it.
    ///
    /// This is what startup should call. The full scan it replaces was
    /// measured at **2,237 seconds** on a 190 GB mainnet store -- paid on
    /// every single start, single-threaded, for numbers that are three running
    /// sums and two bounded key ranges.
    ///
    /// Falls back to [`StateStore::scan_for_bootstrap`] when the totals are
    /// absent, which is the case for any store written before they existed,
    /// and **persists the result** so the fallback happens at most once per
    /// store rather than once per start.
    pub fn bootstrap_info(&mut self, owners: &[Pubkey]) -> Result<BootstrapInfo, StoreError> {
        if let Some(info) = self.bootstrap_info_from_metadata(owners)? {
            return Ok(info);
        }
        let info = self.scan_for_bootstrap(owners)?;
        self.persist_totals(&info)?;
        Ok(info)
    }

    /// The fast path: three totals and two prefix scans, or `None` if the
    /// totals have never been established.
    fn bootstrap_info_from_metadata(
        &self,
        owners: &[Pubkey],
    ) -> Result<Option<BootstrapInfo>, StoreError> {
        let txn = self.db.begin_ro_txn()?;
        let meta = txn.open_table(Some(TABLE_META))?;

        // Owner lists can only come from the index, so an owner that is asked
        // about but not indexed means the fast path cannot answer. Returning a
        // partial list would be worse than scanning: Agave builds the stakes
        // cache from it.
        //
        // Asked of the STORE, not of `self.config.indexed_owners`. The config
        // is what this opener intends to maintain from now on, which says
        // nothing about the records already in the store -- and a store
        // bootstrapped by a tool that configured no owners has established
        // totals and an empty index, which the opener's own config cannot
        // detect.
        let covered = Self::read_owner_claim(&txn, &meta)?;
        if owners.iter().any(|o| !covered.contains(o)) {
            return Ok(None);
        }
        let (Some(capitalization), Some(accounts_data_len), Some(live_accounts)) = (
            Self::read_total(&txn, &meta, META_CAPITALIZATION)?,
            Self::read_total(&txn, &meta, META_DATA_LEN)?,
            Self::read_total(&txn, &meta, META_LIVE_ACCOUNTS)?,
        ) else {
            return Ok(None);
        };

        let owner_index = txn.open_table(Some(TABLE_OWNER_INDEX))?;
        let mut pubkeys_by_owner: std::collections::HashMap<Pubkey, Vec<Pubkey>> =
            owners.iter().map(|o| (*o, Vec::new())).collect();
        for owner in owners {
            let mut cursor = txn.cursor(&owner_index)?;
            let start = Self::owner_key(owner, &[0u8; 32]);
            let mut list = Vec::new();
            // MDBX iterates in key order and the key is `owner ‖ pubkey`, so
            // one owner's accounts are contiguous and already sorted -- which
            // is what Agave documents the list as being.
            for row in cursor.iter_from::<Vec<u8>, Vec<u8>>(&start[..]) {
                let (k, _) = row?;
                if k.len() != 64 || &k[..32] != &owner[..] {
                    break;
                }
                let mut pk = [0u8; 32];
                pk.copy_from_slice(&k[32..]);
                list.push(pk);
            }
            pubkeys_by_owner.insert(*owner, list);
        }

        Ok(Some(BootstrapInfo {
            lt_hash: self.lt_hash.clone(),
            accounts_data_len,
            capitalization,
            pubkeys_by_owner,
            live_accounts,
            // Not tracked incrementally: a zero-lamport record is deleted on
            // flush, so the count is only meaningful for a store loaded
            // straight from append-vecs. Reported as 0 rather than guessed.
            zero_lamport_records: 0,
        }))
    }

    /// Drop the running totals, to exercise the path a store written before
    /// they existed takes. Test-only: there is no legitimate reason to make a
    /// store forget something true about itself.
    pub fn forget_totals_for_test(&mut self) -> Result<(), StoreError> {
        self.forget_bootstrap_for_test(false)
    }

    /// As above, and optionally drop the owner index too -- which is what a
    /// store bootstrapped before any of this existed actually looks like.
    pub fn forget_bootstrap_for_test(&mut self, drop_owner_index: bool) -> Result<(), StoreError> {
        let txn = self.db.begin_rw_txn()?;
        let meta = txn.open_table(Some(TABLE_META))?;
        for key in [META_CAPITALIZATION, META_DATA_LEN, META_LIVE_ACCOUNTS] {
            let _ = txn.del(&meta, key, None)?;
        }
        if drop_owner_index {
            let owner_index = txn.open_table(Some(TABLE_OWNER_INDEX))?;
            txn.clear_table(&owner_index)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Record everything a scan established, so the scan is not repeated.
    ///
    /// The owner index is written here too, and that is not optional. Writing
    /// only the totals would leave a store whose totals say "established"
    /// while its owner index is empty -- and the fast path, trusting the
    /// totals, would then answer with empty owner lists. A wrong answer
    /// delivered quickly, on a list Agave builds the stakes cache from.
    fn persist_totals(&mut self, info: &BootstrapInfo) -> Result<(), StoreError> {
        let txn = self.db.begin_rw_txn()?;
        let meta = txn.open_table(Some(TABLE_META))?;
        let owner_index = txn.open_table(Some(TABLE_OWNER_INDEX))?;
        for (owner, keys) in &info.pubkeys_by_owner {
            if !self.config.indexed_owners.contains(owner) {
                // Scanned on request but not tracked, so there is nothing to
                // persist and nothing will later read it.
                continue;
            }
            for key in keys {
                txn.put(
                    &owner_index,
                    Self::owner_key(owner, key),
                    [],
                    WriteFlags::UPSERT,
                )?;
            }
        }
        // Written last, in the same transaction: the totals are what the fast
        // path trusts, so they must not become visible before the index they
        // imply exists.
        for (key, value) in [
            (META_CAPITALIZATION, info.capitalization),
            (META_DATA_LEN, info.accounts_data_len),
            (META_LIVE_ACCOUNTS, info.live_accounts),
        ] {
            txn.put(&meta, key, value.to_le_bytes(), WriteFlags::UPSERT)?;
        }
        // The scan just built the index for every configured owner over the
        // whole store, so this is the one place the claim is set outright
        // rather than narrowed.
        let owners = self.config.indexed_owners.clone();
        Self::narrow_owner_claim(&txn, &meta, &[])?;
        Self::narrow_owner_claim(&txn, &meta, &owners)?;
        txn.commit()?;
        Ok(())
    }

    /// Everything Agave's index generation computes, derived from this store
    /// instead of from append-vec files.
    ///
    /// This is the other half of authoritative mode, and without it that mode
    /// does not save any memory. `AccountsDb::generate_index` is a *separate*
    /// path from the write path: at startup it scans every storage file and
    /// calls `insert_new_if_missing_into_primary_index` directly, so bypassing
    /// the flush path stops new index entries while leaving the whole
    /// snapshot's worth of them to be built anyway. Supplying these four
    /// values is what lets that scan be skipped entirely.
    ///
    /// One pass over the table produces all of them, because the expensive
    /// part is reading the records, not the arithmetic on them.
    ///
    /// Costs a full scan — minutes at mainnet scale. That is the same order as
    /// the work it replaces, which reads every append-vec.
    pub fn scan_for_bootstrap(&self, owners: &[Pubkey]) -> Result<BootstrapInfo, StoreError> {
        let txn = self.db.begin_ro_txn()?;
        let accounts = txn.open_table(Some(TABLE_ACCOUNTS))?;
        let mut cursor = txn.cursor(&accounts)?;

        let mut info = BootstrapInfo {
            lt_hash: LtHash::identity(),
            accounts_data_len: 0,
            capitalization: 0,
            pubkeys_by_owner: owners.iter().map(|o| (*o, Vec::new())).collect(),
            live_accounts: 0,
            zero_lamport_records: 0,
        };

        for row in cursor.iter_start::<Vec<u8>, Vec<u8>>() {
            let (key, value) = row?;
            let key: Pubkey = key
                .as_slice()
                .try_into()
                .map_err(|_| StoreError::BadLtHash(format!("a key is {} bytes", key.len())))?;
            let record = codec::decode(key, &value)?;

            // A zero-lamport record is not an account: `get` filters it out, so
            // it must not count toward capitalization, data length or an owner
            // list either. Its lattice hash is the identity, so mixing it in
            // would be a no-op regardless -- it is skipped for clarity, not to
            // change the hash.
            if record.lamports == 0 {
                info.zero_lamport_records += 1;
                continue;
            }

            info.lt_hash.mix_in(&record_lt_hash(&record));
            info.live_accounts += 1;
            info.accounts_data_len += record.data.len() as u64;
            // Agave sums lamports the same way and compares the result against
            // the bank's recorded capitalization, so a wrapping add here would
            // be a silent mismatch rather than a crash.
            info.capitalization = info
                .capitalization
                .checked_add(record.lamports)
                .ok_or_else(|| {
                    StoreError::BadLtHash("capitalization overflowed u64".to_string())
                })?;

            if let Some(list) = info.pubkeys_by_owner.get_mut(&record.owner) {
                list.push(record.key);
            }
        }

        // Agave documents this as "sorted, no repeats". The consumer builds the
        // stakes cache from it, and a different order would make two nodes
        // disagree about nothing.
        for list in info.pubkeys_by_owner.values_mut() {
            list.sort_unstable();
            list.dedup();
        }

        Ok(info)
    }

    /// Adopt a hash computed by [`StateStore::recompute_lt_hash`], persisting
    /// it alongside the current checkpoint.
    ///
    /// For a store that was built before the hash was maintained: scan, then
    /// adopt, and from then on the incremental path keeps it current.
    pub fn adopt_lt_hash(&mut self, hash: LtHash) -> Result<(), StoreError> {
        let txn = self.db.begin_rw_txn()?;
        let meta = txn.open_table(Some(TABLE_META))?;
        txn.put(
            &meta,
            META_LT_HASH,
            accounts_lt_hash::encode(&hash),
            WriteFlags::UPSERT,
        )?;
        txn.commit()?;
        self.lt_hash = hash;
        Ok(())
    }

        /// Account for the database file's space.
    ///
    /// Cheap: three MDBX calls, no scan. Safe to log periodically, which is
    /// the point -- unbounded growth is a slow outage and the only way to see
    /// it coming is to watch the numbers.
    pub fn space(&self) -> Result<SpaceReport, StoreError> {
        let info = self.db.info()?;
        let stat = self.db.stat()?;
        let free_pages = self.db.freelist()?;
        let page_size = stat.page_size() as usize;
        Ok(SpaceReport {
            page_size,
            map_size_bytes: info.map_size() as u64,
            high_water_bytes: (info.last_pgno() as u64).saturating_mul(page_size as u64),
            reusable_bytes: (free_pages as u64).saturating_mul(page_size as u64),
            entries: stat.entries() as u64,
        })
    }

    /// The slot the store is consistent with, or `None` for a fresh store.
    ///
    /// Replay resumes at `slot + 1`. The ledger window has to cover more than
    /// one flush interval or there is nothing to replay from.
    pub fn checkpoint(&self) -> Result<Option<Checkpoint>, StoreError> {
        let txn = self.db.begin_ro_txn()?;
        let meta = txn.open_table(Some(TABLE_META))?;
        let found = txn.get::<Vec<u8>>(&meta, META_CHECKPOINT_SLOT)?;
        drop(txn);
        Ok(found.and_then(|bytes| {
            bytes
                .get(0..8)
                .and_then(|b| b.try_into().ok())
                .map(|b| Checkpoint {
                    slot: u64::from_le_bytes(b),
                })
        }))
    }

    /// Load records straight into MDBX, bypassing the RAM tier.
    ///
    /// For bootstrap. Records **must** arrive in ascending key order so MDBX
    /// can append instead of splitting pages on random inserts; the design
    /// calls for an external sort of the snapshot first for exactly this
    /// reason. Out-of-order input is not an error here — MDBX falls back to a
    /// normal insert — but it is much slower, so the count of out-of-order
    /// keys is returned.
    /// `slot` is the slot the loaded state corresponds to, and is recorded as
    /// the checkpoint in the same transaction as the records.
    ///
    /// It is a parameter rather than something a later `flush` supplies
    /// because `bulk_load` **commits state**: it writes straight to MDBX
    /// without marking the index dirty, so a following `flush` finds nothing
    /// to do and returns early without advancing the checkpoint. A store that
    /// held a bootstrapped state but reported no checkpoint would leave replay
    /// with no idea where to resume — which is exactly what happened before
    /// this took a slot.
    pub fn bulk_load(
        &mut self,
        slot: u64,
        records: impl IntoIterator<Item = AccountRecord>,
    ) -> Result<BulkLoadReport, StoreError> {
        let txn = self.db.begin_rw_txn()?;
        let accounts = txn.open_table(Some(TABLE_ACCOUNTS))?;
        let owner_index = txn.open_table(Some(TABLE_OWNER_INDEX))?;
        let mut buf = Vec::with_capacity(codec::FIXED_LEN + 256);
        let mut loaded = 0usize;
        let mut out_of_order = 0usize;
        let mut value_bytes = 0usize;
        let mut last: Option<Pubkey> = None;

        let mut delta = Delta::new();
        let mut totals = Totals::default();
        for rec in records {
            let append = match last {
                Some(prev) if rec.key <= prev => {
                    out_of_order += 1;
                    false
                }
                _ => true,
            };
            last = Some(rec.key);
            codec::encode(&rec, &mut buf);
            value_bytes += buf.len();
            // APPEND is only an optimisation: it tells MDBX the key is past
            // the end so it can fill pages instead of splitting them. If MDBX
            // disagrees — its comparator, not ours, decides — fall back rather
            // than fail the load, and count it, since a load that cannot
            // append is much slower and the caller should know.
            // A successful APPEND proves the key was past the end of the
            // table, so nothing was stored under it and the old hash is the
            // identity. Only the fallback paths can be overwriting something,
            // and only those pay for a read to find out.
            let mut before = StoredSummary {
                lt_hash: LtHash::identity(),
                lamports: 0,
                data_len: 0,
                owner: None,
            };
            if append {
                match txn.put(&accounts, rec.key, &buf, WriteFlags::APPEND) {
                    Ok(()) => {}
                    Err(libmdbx::Error::KeyMismatch) => {
                        out_of_order += 1;
                        before = Self::stored_summary(&txn, &accounts, &rec.key)?;
                        txn.put(&accounts, rec.key, &buf, WriteFlags::UPSERT)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                before = Self::stored_summary(&txn, &accounts, &rec.key)?;
                txn.put(&accounts, rec.key, &buf, WriteFlags::UPSERT)?;
            }
            delta.change(&before.lt_hash, &record_lt_hash(&rec));

            // The same arithmetic as the flush path, so a store bootstrapped
            // here needs no scan to learn its totals. Without this a fresh
            // 190 GB bootstrap would still pay 2,237 seconds on its first
            // start, which is most of the point of having them.
            totals.capitalization += i128::from(rec.lamports) - i128::from(before.lamports);
            totals.data_len += i128::from(rec.data.len() as u64) - i128::from(before.data_len);
            let was_live = before.owner.is_some() && before.lamports != 0;
            let is_live = rec.lamports != 0;
            totals.live_accounts += i128::from(is_live) - i128::from(was_live);

            if !self.config.indexed_owners.is_empty() {
                if let Some(old_owner) = before.owner {
                    if old_owner != rec.owner && self.config.indexed_owners.contains(&old_owner) {
                        let _ = txn.del(&owner_index, Self::owner_key(&old_owner, &rec.key), None)?;
                    }
                }
                if is_live && self.config.indexed_owners.contains(&rec.owner) {
                    txn.put(
                        &owner_index,
                        Self::owner_key(&rec.owner, &rec.key),
                        [],
                        WriteFlags::UPSERT,
                    )?;
                }
            }
            loaded += 1;
        }
        let new_total = delta.applied_to(&self.lt_hash);
        {
            let meta = txn.open_table(Some(TABLE_META))?;
            txn.put(
                &meta,
                META_LT_HASH,
                accounts_lt_hash::encode(&new_total),
                WriteFlags::UPSERT,
            )?;
            // The records, the hash and the slot they belong to, in one
            // transaction, exactly as `flush` does it.
            txn.put(
                &meta,
                META_CHECKPOINT_SLOT,
                slot.to_le_bytes(),
                WriteFlags::UPSERT,
            )?;
            Self::apply_totals(&txn, &meta, &totals)?;
            // Establishing the totals without this would leave the store
            // looking bootstrapped while its owner index is empty.
            Self::narrow_owner_claim(&txn, &meta, &self.config.indexed_owners)?;
        }
        txn.commit()?;
        self.lt_hash = new_total;
        Ok(BulkLoadReport {
            loaded,
            out_of_order,
            value_bytes,
            lt_hash_changes: delta.changes(),
        })
    }

    /// The lattice hash of whatever is stored under `key`, or the identity if
    /// nothing is.
    /// `owner ‖ pubkey`, so one owner's accounts form a contiguous range.
    fn owner_key(owner: &Pubkey, key: &Pubkey) -> [u8; 64] {
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(owner);
        out[32..].copy_from_slice(key);
        out
    }

    /// Owners whose accounts this store keeps an index for.
    fn indexed_owners(&self) -> &[Pubkey] {
        &self.config.indexed_owners
    }

    /// Owners the store claims its owner index covers.
    ///
    /// Absent means "covers nothing", which is the right answer for a store
    /// written before this existed: its index may be empty or partial and
    /// nothing recorded which.
    fn read_owner_claim<K: libmdbx::TransactionKind>(
        txn: &libmdbx::Transaction<'_, K, NoWriteMap>,
        meta: &libmdbx::Table<'_>,
    ) -> Result<Vec<Pubkey>, StoreError> {
        let Some(bytes) = txn.get::<Vec<u8>>(meta, META_INDEXED_OWNERS)? else {
            return Ok(Vec::new());
        };
        Ok(bytes
            .chunks_exact(32)
            .map(|c| {
                let mut k = [0u8; 32];
                k.copy_from_slice(c);
                k
            })
            .collect())
    }

    /// Narrow the claim to what this write actually maintained.
    ///
    /// Intersection, not replacement: a store is only covered for an owner if
    /// *every* write into it maintained that owner's index. One `bulk_load`
    /// with no owners configured is enough to make the whole store uncovered,
    /// and saying so is the point -- the alternative is a confident empty list.
    fn narrow_owner_claim(
        txn: &libmdbx::Transaction<'_, libmdbx::RW, NoWriteMap>,
        meta: &libmdbx::Table<'_>,
        maintained: &[Pubkey],
    ) -> Result<(), StoreError> {
        if maintained.is_empty() {
            let _ = txn.del(meta, META_INDEXED_OWNERS, None)?;
            return Ok(());
        }
        let existing = Self::read_owner_claim(txn, meta)?;
        let kept: Vec<Pubkey> = if txn
            .get::<Vec<u8>>(meta, META_INDEXED_OWNERS)?
            .is_none()
        {
            maintained.to_vec()
        } else {
            existing
                .into_iter()
                .filter(|o| maintained.contains(o))
                .collect()
        };
        if kept.is_empty() {
            let _ = txn.del(meta, META_INDEXED_OWNERS, None)?;
            return Ok(());
        }
        let mut flat = Vec::with_capacity(kept.len() * 32);
        for o in &kept {
            flat.extend_from_slice(o);
        }
        txn.put(meta, META_INDEXED_OWNERS, flat, WriteFlags::UPSERT)?;
        Ok(())
    }

    /// Read a running total, treating absent as unknown rather than zero.
    ///
    /// The distinction matters: a store written before these existed has no
    /// totals, and zero would be a confident wrong answer.
    fn read_total<K: libmdbx::TransactionKind>(
        txn: &libmdbx::Transaction<'_, K, NoWriteMap>,
        meta: &libmdbx::Table<'_>,
        key: &[u8],
    ) -> Result<Option<u64>, StoreError> {
        match txn.get::<Vec<u8>>(meta, key)? {
            Some(bytes) if bytes.len() == 8 => {
                Ok(Some(u64::from_le_bytes(bytes[..8].try_into().unwrap())))
            }
            _ => Ok(None),
        }
    }

    /// Add a batch's deltas to the stored totals.
    ///
    /// Skipped entirely when the totals are absent, because applying a delta
    /// to an unknown base would invent a number. A store in that state gets
    /// its totals from the one scan in `bootstrap_info`, which then persists
    /// them and makes every later start cheap.
    fn apply_totals(
        txn: &libmdbx::Transaction<'_, libmdbx::RW, NoWriteMap>,
        meta: &libmdbx::Table<'_>,
        delta: &Totals,
    ) -> Result<(), StoreError> {
        for (key, change) in [
            (META_CAPITALIZATION, delta.capitalization),
            (META_DATA_LEN, delta.data_len),
            (META_LIVE_ACCOUNTS, delta.live_accounts),
        ] {
            let Some(current) = Self::read_total(txn, meta, key)? else {
                continue;
            };
            let updated = i128::from(current) + change;
            // A negative or overflowing total means the deltas and the data
            // have diverged. Dropping the key is the honest response: the next
            // bootstrap_info rescans and re-establishes the truth, where
            // clamping would preserve a number that is already wrong.
            if let Ok(v) = u64::try_from(updated) {
                txn.put(meta, key, v.to_le_bytes(), WriteFlags::UPSERT)?;
            } else {
                let _ = txn.del(meta, key, None)?;
            }
        }
        Ok(())
    }

    fn stored_lt_hash<K: libmdbx::TransactionKind>(
        txn: &libmdbx::Transaction<'_, K, NoWriteMap>,
        accounts: &libmdbx::Table<'_>,
        key: &Pubkey,
    ) -> Result<LtHash, StoreError> {
        Ok(Self::stored_summary(txn, accounts, key)?.lt_hash)
    }

    /// Everything a write needs to know about the record it is replacing, from
    /// one read.
    ///
    /// The hash was already being read to compute its delta; lamports, data
    /// length and owner come free from the same decode. Reading them
    /// separately would triple the cost of the write path for no reason.
    fn stored_summary<K: libmdbx::TransactionKind>(
        txn: &libmdbx::Transaction<'_, K, NoWriteMap>,
        accounts: &libmdbx::Table<'_>,
        key: &Pubkey,
    ) -> Result<StoredSummary, StoreError> {
        // Into the thread's buffer, and read in place from there.
        //
        // This runs inside the settle's read-write transaction, where libmdbx
        // may relocate pages on the next write, so the bytes have to be
        // copied -- but they do not have to be copied into a fresh allocation,
        // and the record they describe does not have to be built at all. What
        // a write needs is four header fields and a hash over the data;
        // `codec::decode` would allocate an `Arc<Vec<u8>>` for data this
        // caller never keeps. Was three allocations and two copies per
        // pre-image read, which is 200,000 to 400,000 of them in a settle
        // whose predecessors were not resident.
        match txn.get::<Scratched>(accounts, key)? {
            Some(read) => with_scratch(&read, |bytes| {
                let f = codec::fields(bytes)?;
                Ok(StoredSummary {
                    lt_hash: accounts_lt_hash::account_lt_hash(
                        key,
                        f.lamports,
                        f.data,
                        f.executable,
                        &f.owner,
                    ),
                    lamports: f.lamports,
                    data_len: f.data.len() as u64,
                    owner: Some(f.owner),
                })
            }),
            None => Ok(StoredSummary {
                lt_hash: LtHash::identity(),
                lamports: 0,
                data_len: 0,
                owner: None,
            }),
        }
    }

    /// Double the index and rebuild it.
    ///
    /// For a caller that has hit [`StoreError::IndexFull`] and wants to carry
    /// on rather than fail. An open-addressed table refuses an insert when
    /// every slot in the probe window is taken, which depends on *clustering*
    /// and not only on load — so `IndexFull` can arrive at a load factor that
    /// looks comfortable. Growing rebuilds the table, which redistributes
    /// everything and is the one response that always helps.
    ///
    /// Returns the new slot count.
    pub fn grow_index(&mut self) -> usize {
        self.index.grow(&self.records);
        self.index.capacity()
    }

    /// What the index looks like inside: slots, live entries, tombstones and
    /// the load factor.
    ///
    /// Exposed because the number that decides whether an insert succeeds is
    /// **occupancy**, live plus tombstones, and neither
    /// [`StateStore::resident`] nor the config shows it. An index with plenty
    /// of free slots still refuses inserts once probe chains grow past
    /// `max_probe`, and without this there is no way to see that coming.
    /// What the probe window for `key` holds.
    ///
    /// For diagnosing an `IndexFull` at the moment it is refused: the caller
    /// must read this BEFORE compacting or growing, because a rebuild moves
    /// every entry and the window that refused the write stops existing.
    ///
    /// Tombstones are not the answer and this is how to stop looking: the seam
    /// only reaches `grow_index` when `index_report().tombstones == 0`, and a
    /// tombstone is free space for an insert anyway, so a window full of them
    /// accepts a write. What refuses one is `max_probe` consecutive live
    /// entries, and `worst_slot` says whether they are naming distinct records
    /// or all naming one -- the latter being a double-retired record whose
    /// unmatchable entries a rebuild packs into a single run.
    pub fn probe_window(&self, key: &Pubkey) -> ProbeWindow {
        self.index.probe_window(key)
    }

    pub fn index_report(&self) -> IndexReport {
        let live = self.index.len();
        let tombstones = self.index.tombstone_len();
        let slots = self.index.capacity();
        IndexReport {
            slots,
            live,
            tombstones,
            occupancy: if slots == 0 {
                0.0
            } else {
                (live + tombstones) as f64 / slots as f64
            },
        }
    }

    /// Rebuild the index, dropping every tombstone.
    ///
    /// Eviction cannot blank an entry — open addressing needs the tombstone so
    /// probe chains running through it still work — so a caller that evicts
    /// has to compact afterwards or the table fills with them. That matters
    /// more than the tombstone *count* suggests: what breaks is probe length,
    /// not capacity. With `max_probe` at 64 an insert starts failing somewhere
    /// above 60% *occupancy*, and occupancy counts tombstones, so a table with
    /// plenty of free slots still reports [`StoreError::IndexFull`].
    ///
    /// [`StateStore::maintain`] only compacts past its own threshold, which is
    /// the right policy for ordinary churn and the wrong one straight after an
    /// eviction sweep.
    ///
    /// Returns the whole report, not just the tombstone count, because
    /// tombstones are no longer the only thing a same-size rebuild clears:
    /// `dropped_orphans` counts entries retired for naming a slot whose record
    /// belongs to another key. A caller deciding between compacting and
    /// growing needs to see that number — on bc2 a refusal arrived with zero
    /// tombstones every time, so a count of tombstones alone said compaction
    /// had nothing to offer when in fact it had everything.
    pub fn compact_index(&mut self) -> CompactionReport {
        self.index.compact(&self.records)
    }

    /// Free RAM by evicting clean, unpinned residents and reclaiming their
    /// records.
    ///
    /// `&mut self` because reclaiming a record slot has to prove no reader
    /// holds it, and the borrow checker is that proof. Returns how many
    /// accounts were dropped from RAM.
    pub fn evict(&mut self, want: usize) -> usize {
        let freed = self.index.evict(want);
        for slot in &freed {
            if let Ok(s) = u32::try_from(*slot) {
                self.records.retire(s);
            }
        }
        self.records.reclaim();
        freed.len()
    }

    /// Age the active set: clear the referenced bit so the next eviction can
    /// tell what has been used since.
    pub fn age(&self) -> usize {
        self.index.sweep_clear_referenced()
    }

    /// Maintenance that needs the store quiesced: compact the index if
    /// tombstones have built up, grow it if the active set has outgrown it,
    /// and reclaim retired record slots.
    ///
    /// The natural place to call this is between flushes, which is also where
    /// the design puts it.
    pub fn maintain(&mut self) -> Maintenance {
        let reclaimed = self.records.reclaim();
        let mut grew = false;
        let mut compacted = false;
        if self.index.needs_growth() {
            self.index.grow(&self.records);
            grew = true;
        } else if self.index.needs_compaction() {
            self.index.compact(&self.records);
            compacted = true;
        }
        Maintenance {
            records_reclaimed: reclaimed,
            index_grew: grew,
            index_compacted: compacted,
        }
    }
}

/// What [`StateStore::bulk_load`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BulkLoadReport {
    pub loaded: usize,
    /// Keys that arrived out of order, so MDBX could not append. Non-zero
    /// means the input was not sorted and the load was slower than it needed
    /// to be.
    pub out_of_order: usize,
    pub value_bytes: usize,
    /// Accounts mixed into the lattice hash.
    pub lt_hash_changes: usize,
}

/// What [`StateStore::maintain`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Maintenance {
    pub records_reclaimed: usize,
    pub index_grew: bool,
    pub index_compacted: bool,
}

impl std::fmt::Debug for StateStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateStore")
            .field("path", &self.path)
            .field("resident", &self.resident())
            .field("dirty", &self.dirty_len())
            .field("ram_bytes", &self.ram_bytes())
            .finish()
    }
}

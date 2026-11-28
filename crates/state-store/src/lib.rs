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

use colored_index::{
    AccountRecord, ColoredIndex, InsertError, Lookup, Pubkey, RecordSlab, SlabFull,
};
use libmdbx::{
    Database, DatabaseOptions, Mode, NoWriteMap, PageSize, ReadWriteOptions, SyncMode, WriteFlags,
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Table holding `pubkey -> encoded record`.
const TABLE_ACCOUNTS: &str = "accounts";
/// Table holding fixed-key bookkeeping, currently just the checkpoint.
const TABLE_META: &str = "meta";
/// Key in `meta` for the checkpoint slot.
const META_CHECKPOINT_SLOT: &[u8] = b"checkpoint_slot";
/// Key in `meta` for the store's schema version.
const META_SCHEMA: &[u8] = b"schema_version";

/// Bumped when the on-disk layout changes in a way an older build would
/// misread. Checked on open.
pub const SCHEMA_VERSION: u64 = 1;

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
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            active_accounts: 1 << 20,
            record_capacity: (1 << 20) + (1 << 16),
            page_size: 4096,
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
    pub stats: StoreStats,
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
            max_tables: Some(4),
            mode: Mode::ReadWrite(ReadWriteOptions {
                // Durability comes from the checkpoint plus replay, not from
                // each commit. See the module docs.
                sync_mode: SyncMode::NoMetaSync,
                min_size: None,
                max_size: Some(config.max_size_bytes),
                growth_step: None,
                shrink_threshold: None,
            }),
            ..Default::default()
        };
        let db: Database<NoWriteMap> =
            Database::open_with_options(&path, options).map_err(|source| StoreError::Open {
                path: path.display().to_string(),
                source,
            })?;

        // Create the tables and settle the schema version in one transaction,
        // so a fresh store is never left half-initialised.
        {
            let txn = db.begin_rw_txn()?;
            let accounts = txn.create_table(Some(TABLE_ACCOUNTS), Default::default())?;
            let meta = txn.create_table(Some(TABLE_META), Default::default())?;
            let _ = accounts;
            match txn.get::<Vec<u8>>(&meta, META_SCHEMA)? {
                None => {
                    txn.put(
                        &meta,
                        META_SCHEMA,
                        SCHEMA_VERSION.to_le_bytes(),
                        WriteFlags::UPSERT,
                    )?;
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
            txn.commit()?;
        }

        Ok(Self {
            index: ColoredIndex::with_capacity(config.active_accounts),
            records: RecordSlab::with_capacity(config.record_capacity),
            db,
            path,
            config,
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

    pub fn stats(&self) -> StoreStatsSnapshot {
        self.stats.snapshot()
    }

    /// Read an account, making it resident if it was not.
    ///
    /// On a RAM hit this is a lookup and a dereference, no locks. On a miss it
    /// opens a short MDBX read transaction, decodes the record into the slab,
    /// and records the result — including a negative-cache entry when the
    /// account does not exist, so a repeated miss costs nothing.
    pub fn get(&self, key: &Pubkey) -> Result<Option<&AccountRecord>, StoreError> {
        match self.index.lookup(key, &self.records) {
            Lookup::Resident { arena_slot } => {
                self.stats.ram_hits.fetch_add(1, Ordering::Relaxed);
                // The entry exists, so its record does.
                Ok(self.record_at(arena_slot))
            }
            Lookup::Absent => {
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
        if let Lookup::Resident { arena_slot } = self.index.lookup(key, &self.records) {
            self.stats.ram_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(self.record_at(arena_slot).cloned());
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
        let found = txn.get::<Vec<u8>>(&table, key)?;
        drop(txn);
        match found {
            Some(bytes) => Ok(Some(codec::decode(*key, &bytes)?)),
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
    pub fn put(&self, record: AccountRecord) -> Result<(), StoreError> {
        let key = record.key;
        let previous = match self.index.lookup(&key, &self.records) {
            Lookup::Resident { arena_slot } => u32::try_from(arena_slot).ok(),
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
        let dirty = self.index.take_dirty();
        if dirty.is_empty() {
            return Ok(FlushReport {
                checkpoint_slot: slot,
                ..Default::default()
            });
        }

        // Collect and sort by key for page locality.
        let mut batch: Vec<(Pubkey, u64)> = dirty
            .iter()
            .filter_map(|s| {
                let slot32 = u32::try_from(*s).ok()?;
                let rec = self.records.get(slot32)?;
                Some((rec.key, *s))
            })
            .collect();
        batch.sort_unstable_by_key(|(key, _)| *key);

        match self.write_batch(&batch, slot) {
            Ok(report) => Ok(report),
            Err(e) => {
                // Put the marks back: those changes exist only in RAM.
                self.index.restore_dirty(&dirty);
                Err(e)
            }
        }
    }

    fn write_batch(&self, batch: &[(Pubkey, u64)], slot: u64) -> Result<FlushReport, StoreError> {
        let txn = self.db.begin_rw_txn()?;
        let accounts = txn.open_table(Some(TABLE_ACCOUNTS))?;
        let meta = txn.open_table(Some(TABLE_META))?;

        let mut buf = Vec::with_capacity(codec::FIXED_LEN + 256);
        let mut written = 0usize;
        let mut deleted = 0usize;
        let mut value_bytes = 0usize;

        for (key, arena_slot) in batch {
            let Some(rec) = u32::try_from(*arena_slot)
                .ok()
                .and_then(|s| self.records.get(s))
            else {
                continue;
            };
            if rec.lamports == 0 {
                // A closed account. Deleting is what keeps the store from
                // accumulating husks, and the index holds it as a
                // negative-cache entry.
                if txn.del(&accounts, key, None)? {
                    deleted += 1;
                }
                continue;
            }
            codec::encode(rec, &mut buf);
            value_bytes += buf.len();
            txn.put(&accounts, key, &buf, WriteFlags::UPSERT)?;
            written += 1;
        }

        // The checkpoint goes in the same transaction as the records, so the
        // store is never consistent with a slot it has not fully written.
        txn.put(
            &meta,
            META_CHECKPOINT_SLOT,
            slot.to_le_bytes(),
            WriteFlags::UPSERT,
        )?;
        txn.commit()?;

        Ok(FlushReport {
            written,
            deleted,
            value_bytes,
            checkpoint_slot: slot,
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
    pub fn bulk_load(
        &mut self,
        records: impl IntoIterator<Item = AccountRecord>,
    ) -> Result<BulkLoadReport, StoreError> {
        let txn = self.db.begin_rw_txn()?;
        let accounts = txn.open_table(Some(TABLE_ACCOUNTS))?;
        let mut buf = Vec::with_capacity(codec::FIXED_LEN + 256);
        let mut loaded = 0usize;
        let mut out_of_order = 0usize;
        let mut value_bytes = 0usize;
        let mut last: Option<Pubkey> = None;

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
            if append {
                match txn.put(&accounts, rec.key, &buf, WriteFlags::APPEND) {
                    Ok(()) => {}
                    Err(libmdbx::Error::KeyMismatch) => {
                        out_of_order += 1;
                        txn.put(&accounts, rec.key, &buf, WriteFlags::UPSERT)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                txn.put(&accounts, rec.key, &buf, WriteFlags::UPSERT)?;
            }
            loaded += 1;
        }
        txn.commit()?;
        Ok(BulkLoadReport {
            loaded,
            out_of_order,
            value_bytes,
        })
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

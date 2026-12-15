//! The shadow store: `state-store` running beside Agave's `accounts-db`, and
//! checking itself against it.
//!
//! [Route 2](../../../docs/storage-integration-route.md) ends with
//! `state-store` *replacing* `accounts-db` inside a forked Agave. This is the
//! step before that, and it is deliberately not a replacement: the validator
//! behaves exactly as it did, while the new storage layer is fed the same
//! account updates and made to prove it arrives at the same state.
//!
//! # It needs no changes to Agave
//!
//! That was the surprise. Agave's Geyser plugin interface already carries
//! everything required:
//!
//! | what the shadow store needs | where it comes from |
//! | --- | --- |
//! | every account at startup | [`GeyserPlugin::update_account_from_snapshot`] |
//! | startup finished | [`GeyserPlugin::notify_end_of_startup`] |
//! | every account write during replay | [`GeyserPlugin::update_account_for_bank`] |
//! | slot finality | [`GeyserPlugin::update_slot_status`] with [`SlotStatus::Rooted`] |
//!
//! So the bootstrap costs nothing either: Agave reads the snapshot with its own
//! code and hands over each account, which means the shadow store needs no
//! snapshot parser at runtime. `snapshot-reader` stays what it is — the thing
//! that verified the format offline.
//!
//! # How it knows whether it is right
//!
//! Agave names a snapshot archive `snapshot-<slot>-<hash>.tar.zst`, and that
//! hash is not decoration: `SnapshotHash::new` takes an
//! `AccountsLtHashChecksum`, and `snapshot_package.rs` builds it from
//! `bank_fields_to_serialize.accounts_lt_hash.0.checksum()`. So the filename
//! carries the base58 of the bank's own recorded accounts-lattice-hash
//! checksum.
//!
//! Point `shadow.snapshot_archives_dir` at the archives and the plugin finds
//! the one matching the slot it booted from, reads the hash out of the name,
//! and compares. No bank file is parsed and no accessor is patched into Agave.
//!
//! # What it does not yet do
//!
//! Compare at **every** slot. The plugin interface carries no per-slot
//! accounts lattice hash, so the comparison happens where Agave publishes one:
//! at a snapshot. Between snapshots the plugin reports its own hash per rooted
//! slot, which is enough to see *that* a divergence happened and roughly
//! where, but not to pin the slot exactly. Doing better means exposing the
//! bank's hash to plugins — a change to Agave, and therefore a thing to do in
//! the fork once this is carrying its weight.

use {
    accounts_lt_hash::LtHash,
    agave_geyser_plugin_interface::geyser_plugin_interface::{
        GeyserPlugin, GeyserPluginError, ReplicaAccountInfoVersions, Result as PluginResult,
        SlotStatus,
    },
    colored_index::{AccountRecord, Pubkey},
    follower_config::{Document, ShadowConfig},
    state_store::{StateStore, StoreConfig, StoreError},
    std::{
        collections::VecDeque,
        fmt,
        path::Path,
        sync::{
            Mutex, RwLock,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
    },
};

mod pending;
mod read_source;
mod report;
pub use pending::{BufferFull, Pending};
pub use read_source::{LoadedAccount, ReadStats, ReadVerdict, ReadVerifier};
pub use report::{Report, Verdict};

/// How a borrowed Geyser account becomes a stored record.
///
/// Copies the data: the notification borrows it and `AccountRecord` owns it.
/// `rent_epoch` is carried even though the lattice hash does not include it,
/// because the store's business is to hold accounts faithfully, not only to
/// hash them.
fn to_record(
    pubkey: &[u8],
    lamports: u64,
    owner: &[u8],
    executable: bool,
    rent_epoch: u64,
    data: &[u8],
    slot: u64,
) -> Result<AccountRecord, GeyserPluginError> {
    let key: Pubkey = pubkey
        .try_into()
        .map_err(|_| GeyserPluginError::AccountsUpdateError {
            msg: format!("a pubkey was {} bytes, not 32", pubkey.len()),
        })?;
    let owner: Pubkey = owner
        .try_into()
        .map_err(|_| GeyserPluginError::AccountsUpdateError {
            msg: format!("an owner was {} bytes, not 32", owner.len()),
        })?;
    Ok(AccountRecord {
        pre_image: colored_index::PreImage::Unknown,
        key,
        lamports,
        owner,
        executable,
        rent_epoch,
        data: std::sync::Arc::new(data.to_vec()),
        slot,
    })
}

/// Pull the fields out of whichever version of the notification arrived.
///
/// Matched exhaustively on purpose: a new `ReplicaAccountInfoVersions` variant
/// should be a compile error here rather than an account silently skipped.
fn record_from(
    account: ReplicaAccountInfoVersions,
    slot: u64,
) -> Result<AccountRecord, GeyserPluginError> {
    match account {
        ReplicaAccountInfoVersions::V0_0_1(a) => to_record(
            a.pubkey,
            a.lamports,
            a.owner,
            a.executable,
            a.rent_epoch,
            a.data,
            slot,
        ),
        ReplicaAccountInfoVersions::V0_0_2(a) => to_record(
            a.pubkey,
            a.lamports,
            a.owner,
            a.executable,
            a.rent_epoch,
            a.data,
            slot,
        ),
        ReplicaAccountInfoVersions::V0_0_3(a) => to_record(
            a.pubkey,
            a.lamports,
            a.owner,
            a.executable,
            a.rent_epoch,
            a.data,
            slot,
        ),
        ReplicaAccountInfoVersions::V0_0_4(a) => to_record(
            a.pubkey,
            a.lamports,
            a.owner,
            a.executable,
            a.rent_epoch,
            a.data,
            slot,
        ),
        // V5 dropped `rent_epoch` altogether, which is consistent with it
        // always being u64::MAX now and its setter being deprecated. The
        // lattice hash never included it, so the hash is unaffected; the
        // record carries the modern value.
        ReplicaAccountInfoVersions::V0_0_5(a) => to_record(
            a.pubkey,
            a.lamports,
            a.owner,
            a.executable,
            u64::MAX,
            a.data,
            slot,
        ),
    }
}

#[derive(Default)]
struct Counters {
    from_snapshot: AtomicU64,
    from_replay: AtomicU64,
    rooted_slots: AtomicU64,
    flush_failures: AtomicU64,
    put_failures: AtomicU64,
    evicted: AtomicU64,
    index_grown: AtomicU64,
}

/// The plugin.
///
/// `RwLock` rather than `Mutex` because `StateStore::put` takes `&self` and so
/// runs under a read lock, while `flush` needs `&mut self` and therefore the
/// write lock. Account writes are the frequent operation and they do not block
/// each other.
pub struct ShadowStorePlugin {
    config: ShadowConfig,
    store: Option<RwLock<StateStore>>,
    counters: Counters,
    /// The slot the last flush settled, so a report can name it.
    last_flushed: AtomicU64,
    /// Our checksum at each recently rooted slot.
    ///
    /// A snapshot archive for slot N appears some time *after* N is rooted, so
    /// the comparison cannot be made at root time. Keeping the last few
    /// slots' hashes means that when the archive does turn up, there is
    /// something to check it against.
    recent: Mutex<VecDeque<(u64, String)>>,
    /// The archive slot most recently compared, so each is reported once.
    last_checked_archive: AtomicU64,
    /// Writes waiting for their bank to root. See [`pending`].
    pending: Mutex<Pending>,
    /// Cleared the moment a write is lost. Once false no verdict is issued,
    /// because a hash over an incomplete state says nothing about whether
    /// consensus state diverged.
    trustworthy: AtomicBool,
    /// Accounts taken from the snapshot since the last restore flush.
    since_restore_flush: AtomicU64,
}

/// How many rooted slots' hashes to keep for a later archive comparison. A
/// snapshot archive lags its slot by far less than this.
const RECENT_SLOTS: usize = 256;

impl Default for ShadowStorePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ShadowStorePlugin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShadowStorePlugin")
            .field("store_path", &self.config.store_path)
            .field("enabled", &self.config.enabled)
            .finish()
    }
}

impl ShadowStorePlugin {
    pub fn new() -> Self {
        Self {
            config: ShadowConfig::default(),
            store: None,
            counters: Counters::default(),
            last_flushed: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::new()),
            last_checked_archive: AtomicU64::new(u64::MAX),
            pending: Mutex::new(Pending::new()),
            trustworthy: AtomicBool::new(true),
            since_restore_flush: AtomicU64::new(0),
        }
    }

    /// Build a plugin around an already-open store.
    ///
    /// `on_load` is how a validator starts one; this is how a test or an
    /// embedder does, without a config file on disk.
    pub fn with_store(config: ShadowConfig, store: StateStore) -> Self {
        Self {
            config,
            store: Some(RwLock::new(store)),
            counters: Counters::default(),
            last_flushed: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::new()),
            last_checked_archive: AtomicU64::new(u64::MAX),
            pending: Mutex::new(Pending::new()),
            trustworthy: AtomicBool::new(true),
            since_restore_flush: AtomicU64::new(0),
        }
    }

    /// The hash the store currently holds, for a caller that wants to check it
    /// without going through a report.
    pub fn current_checksum(&self) -> Option<String> {
        let store = self.store.as_ref()?;
        let guard = store.read().ok()?;
        Some(guard.lt_hash_checksum().to_string())
    }

    /// Whether this store's state is still complete.
    pub fn is_trustworthy(&self) -> bool {
        self.trustworthy.load(Ordering::Relaxed)
    }

    /// Record that a write was lost, once.
    ///
    /// Agave logs a plugin's error and carries on, so returning one stops
    /// nothing — which means a lost write would otherwise leave a hole in the
    /// state while the plugin went on reporting confident, wrong hashes. From
    /// here it reports [`Verdict::Untrusted`] instead, and releases the buffer
    /// because holding it serves no purpose.
    fn lose_track(&self, why: &str) {
        if self.trustworthy.swap(false, Ordering::Relaxed) {
            log::error!(
                "shadow-store: lost a write ({why}); this store's state is now \
                 incomplete and it will report no further verdicts"
            );
            if let Ok(mut pending) = self.pending.lock() {
                pending.clear();
            }
        }
    }

    /// Apply a rooted bank's buffered writes, in the order they arrived.
    fn apply_rooted(&self, slot: u64, bank_id: u64) -> PluginResult<usize> {
        let batch = {
            let mut pending =
                self.pending
                    .lock()
                    .map_err(|_| GeyserPluginError::AccountsUpdateError {
                        msg: "the shadow store's pending buffer is poisoned".to_string(),
                    })?;
            let batch = pending.take(slot, bank_id);
            // Nothing at or below a rooted slot can root any more, so whatever
            // is still buffered down there is an abandoned fork.
            let pruned = pending.prune_through(slot);
            if pruned > 0 {
                log::debug!(
                    "shadow-store: dropped {pruned} writes from forks at or below slot {slot}"
                );
            }
            batch
        };
        let Some(batch) = batch else {
            return Ok(0);
        };
        let n = batch.len();

        // Taken once for the whole batch: `put` only needs `&self`, but a
        // retry after growing needs `&mut`, and reacquiring per record would
        // make the growth racy.
        let store = self.store()?;
        let mut guard = store
            .write()
            .map_err(|_| GeyserPluginError::AccountsUpdateError {
                msg: "the shadow store lock is poisoned".to_string(),
            })?;

        for record in batch {
            match guard.put(record.clone()) {
                Ok(()) => {}
                Err(StoreError::IndexFull(_)) => {
                    // An open-addressed table refuses an insert when every
                    // slot in the probe window is taken, which depends on
                    // clustering rather than load alone -- so this arrives at
                    // load factors that look fine. Growing rebuilds and
                    // redistributes, which is the response that always works.
                    // See docs/shadow-store.md for the unresolved question of
                    // why repeated evict-and-compact cycles cluster at all.
                    let slots = guard.grow_index();
                    self.counters.index_grown.fetch_add(1, Ordering::Relaxed);
                    log::warn!(
                        "shadow-store: index full at {} resident; grew to {slots} slots",
                        guard.resident()
                    );
                    if let Err(e) = guard.put(record) {
                        drop(guard);
                        self.counters.put_failures.fetch_add(1, Ordering::Relaxed);
                        self.lose_track(&format!("put failed even after growing: {e}"));
                        return Err(GeyserPluginError::AccountsUpdateError {
                            msg: format!("shadow store put failed after growing: {e}"),
                        });
                    }
                }
                Err(e) => {
                    drop(guard);
                    self.counters.put_failures.fetch_add(1, Ordering::Relaxed);
                    self.lose_track(&format!("put failed: {e}"));
                    return Err(GeyserPluginError::AccountsUpdateError {
                        msg: format!("shadow store put failed: {e}"),
                    });
                }
            }
        }
        Ok(n)
    }

    fn store(&self) -> Result<&RwLock<StateStore>, GeyserPluginError> {
        self.store
            .as_ref()
            .ok_or_else(|| GeyserPluginError::AccountsUpdateError {
                msg: "the shadow store was never opened; on_load did not run".to_string(),
            })
    }

    fn put(&self, record: AccountRecord) -> PluginResult<()> {
        let store = self.store()?;
        let guard = store
            .read()
            .map_err(|_| GeyserPluginError::AccountsUpdateError {
                msg: "the shadow store lock is poisoned".to_string(),
            })?;
        if let Err(e) = guard.put(record) {
            // A full RAM tier is the expected failure. Agave will log the
            // error we return and carry on, so the only thing keeping this
            // honest is marking ourselves incomplete.
            self.counters.put_failures.fetch_add(1, Ordering::Relaxed);
            drop(guard);
            self.lose_track(&format!("put failed: {e}"));
            return Err(GeyserPluginError::AccountsUpdateError {
                msg: format!("shadow store put failed: {e}"),
            });
        }
        Ok(())
    }

    /// Flush at `slot` and return the hash the store now holds.
    fn flush(&self, slot: u64) -> Result<LtHash, GeyserPluginError> {
        let store = self.store()?;
        let mut guard = store
            .write()
            .map_err(|_| GeyserPluginError::AccountsUpdateError {
                msg: "the shadow store lock is poisoned".to_string(),
            })?;
        guard
            .flush(slot)
            .map_err(|e| GeyserPluginError::AccountsUpdateError {
                msg: format!("shadow store flush failed at slot {slot}: {e}"),
            })?;
        // Bound the RAM tier. A clean flushed record stays resident, so
        // without this the tier holds every distinct account ever written and
        // the run ends when `record_capacity` is reached. The flush above is
        // what makes eviction safe: a dirty record is the only copy of a
        // change, and `evict` refuses to drop one.
        //
        // Eviction comes *before* `maintain`, which is the opposite of the
        // obvious order and the reason a first attempt failed with the index
        // reporting `TableFull`. Evicting an entry from an open-addressed
        // table leaves a tombstone, because blanking it would break the probe
        // chains running through it. Those tombstones occupy slots until
        // something compacts them, and `maintain` is what compacts. Evicting
        // after it meant a slot's worth of tombstones survived until the next
        // flush, and the inserts in between ran out of room.
        // The basis is `active_accounts`, not `record_capacity`. That is what
        // the colored index was sized for -- `ColoredIndex::with_capacity`
        // targets 50% load on it -- while the slab is deliberately larger to
        // leave headroom for retired records awaiting reclamation. Measuring
        // the thresholds against the slab instead let residents reach 1.6x the
        // index's design point at the default 2:1 ratio, and the index hit
        // `TableFull` long before the slab filled. Inserts start failing
        // somewhere above 60% load, which is why the index is built for half.
        let capacity = guard.config().active_accounts;
        let high = capacity.saturating_mul(usize::from(self.config.evict_above_percent)) / 100;
        if capacity > 0 && guard.resident() > high {
            let target =
                capacity.saturating_mul(usize::from(self.config.evict_down_to_percent)) / 100;
            let want = guard.resident().saturating_sub(target);
            // CLOCK: clear the referenced bits first, or everything looks hot
            // and nothing is evictable.
            guard.age();
            let freed = guard.evict(want);
            self.counters
                .evicted
                .fetch_add(freed as u64, Ordering::Relaxed);
            log::debug!(
                "shadow-store: evicted {freed} of {want} wanted at slot {slot}, \
                 {} resident of {capacity}",
                guard.resident()
            );
            // Compact straight away. The sweep just turned `freed` live
            // entries into tombstones, and an open-addressed table fails
            // inserts on probe length rather than on free slots, so leaving
            // them until some threshold trips means the next slot's writes hit
            // `IndexFull` with the table two-thirds empty. That is exactly how
            // a first attempt at this failed.
            if freed > 0 {
                let r = guard.compact_index();
                log::debug!(
                    "shadow-store: compacted {} tombstones, {} orphaned entries and \
                     {} duplicates after eviction ({} unplaceable, {} stranded dirty)",
                    r.tombstones_dropped,
                    r.dropped_orphans,
                    r.dropped_duplicates,
                    r.dropped_unplaceable,
                    r.stranded_dirty
                );
            }
            if freed == 0 && guard.resident() >= capacity {
                // Nothing could be freed and there is no room left, so the
                // next write will fail. Say so now rather than at the failure.
                drop(guard);
                self.lose_track(&format!(
                    "the RAM tier is full at {capacity} records and nothing was evictable"
                ));
                return Err(GeyserPluginError::AccountsUpdateError {
                    msg: "shadow store RAM tier is full".to_string(),
                });
            }
        }

        // Last, so it compacts away any tombstones the eviction just made and
        // grows the index if the active set outgrew it.
        guard.maintain();

        self.last_flushed.store(slot, Ordering::Relaxed);
        Ok(guard.lt_hash().clone())
    }

    /// If the validator has written a snapshot archive we have not yet
    /// checked, compare our hash at that slot against the one in its name.
    ///
    /// Returns an error only when a mismatch is found and the operator asked
    /// for that to be fatal.
    fn check_against_any_new_archive(&self) -> PluginResult<()> {
        let Some(dir) = self.config.snapshot_archives_dir.as_deref() else {
            return Ok(());
        };
        let Some((archive_slot, theirs)) = report::newest_snapshot_hash(dir) else {
            return Ok(());
        };
        if self.last_checked_archive.load(Ordering::Relaxed) == archive_slot {
            return Ok(());
        }
        if !self.is_trustworthy() {
            // Say so once, rather than reporting a mismatch that would be
            // blamed on consensus when the cause is here.
            self.last_checked_archive
                .store(archive_slot, Ordering::Relaxed);
            let report = Report {
                slot: archive_slot,
                checksum: String::from("-"),
                accounts_from_snapshot: self.snapshot_count(),
                accounts_from_replay: self.replay_count(),
                expected: Some(theirs),
                verdict: Verdict::Untrusted,
            };
            log::warn!("shadow-store: {report}");
            report.write(self.config.report_path.as_deref());
            return Ok(());
        }
        // Our hash *at that slot*, not our current one: the validator's hash
        // describes the state as of the snapshot's slot, and we have rooted
        // slots since.
        let ours = self.recent.lock().ok().and_then(|recent| {
            recent
                .iter()
                .find(|(slot, _)| *slot == archive_slot)
                .map(|(_, hash)| hash.clone())
        });
        let Some(ours) = ours else {
            // We have no hash for that slot -- it predates us, or was never
            // rooted here. Not a mismatch; nothing to say.
            return Ok(());
        };
        self.last_checked_archive
            .store(archive_slot, Ordering::Relaxed);

        let verdict = if ours == theirs {
            log::info!(
                "shadow-store: slot {archive_slot} hash MATCHES the validator's \
                 snapshot: {ours}"
            );
            Verdict::Match
        } else {
            log::error!(
                "shadow-store: slot {archive_slot} hash MISMATCH against the \
                 validator's snapshot: ours {ours}, theirs {theirs}"
            );
            Verdict::Mismatch
        };
        let report = Report {
            slot: archive_slot,
            checksum: ours,
            accounts_from_snapshot: self.snapshot_count(),
            accounts_from_replay: self.replay_count(),
            expected: Some(theirs),
            verdict,
        };
        report.write(self.config.report_path.as_deref());
        if verdict == Verdict::Mismatch && self.config.abort_on_mismatch {
            return Err(GeyserPluginError::Custom(Box::new(report)));
        }
        Ok(())
    }

    /// How many times the index had to grow because an insert was refused.
    pub fn index_grown(&self) -> u64 {
        self.counters.index_grown.load(Ordering::Relaxed)
    }

    /// Records dropped from the RAM tier to keep it bounded.
    pub fn evicted(&self) -> u64 {
        self.counters.evicted.load(Ordering::Relaxed)
    }

    /// The index's slots, live entries, tombstones and occupancy.
    pub fn index_report(&self) -> Option<state_store::IndexReport> {
        let store = self.store.as_ref()?;
        let guard = store.read().ok()?;
        Some(guard.index_report())
    }

    /// Residents and capacity, for a caller checking the tier is bounded.
    pub fn residency(&self) -> Option<(usize, usize)> {
        let store = self.store.as_ref()?;
        let guard = store.read().ok()?;
        Some((guard.resident(), guard.config().record_capacity))
    }

    fn snapshot_count(&self) -> u64 {
        self.counters.from_snapshot.load(Ordering::Relaxed)
    }

    fn replay_count(&self) -> u64 {
        self.counters.from_replay.load(Ordering::Relaxed)
    }
}

impl GeyserPlugin for ShadowStorePlugin {
    fn name(&self) -> &'static str {
        "shadow-store"
    }

    fn on_load(&mut self, config_file: &str, _is_reload: bool) -> PluginResult<()> {
        let document =
            Document::load(config_file).map_err(|e| GeyserPluginError::ConfigFileReadError {
                msg: format!("{e}"),
            })?;
        let config = document.shadow;
        config
            .validate()
            .map_err(|msg| GeyserPluginError::ConfigFileReadError { msg })?;

        if !config.enabled {
            log::warn!("shadow-store: disabled by config; loaded but inert");
            self.config = config;
            return Ok(());
        }

        let store = StateStore::open(
            &config.store_path,
            StoreConfig {
                active_accounts: config.active_accounts,
                record_capacity: config.record_capacity,
                ..StoreConfig::default()
            },
        )
        .map_err(|e| GeyserPluginError::ConfigFileReadError {
            msg: format!(
                "cannot open the shadow store at {:?}: {e}",
                config.store_path
            ),
        })?;

        log::info!(
            "shadow-store: opened {:?}, checkpoint {:?}, hash {}",
            config.store_path,
            store.checkpoint().ok().flatten().map(|c| c.slot),
            store.lt_hash_checksum(),
        );

        self.config = config;
        self.store = Some(RwLock::new(store));
        Ok(())
    }

    fn on_unload(&mut self) {
        // Settle whatever is dirty so the store is left consistent with a slot
        // rather than with nothing.
        let slot = self.last_flushed.load(Ordering::Relaxed);
        if let Ok(hash) = self.flush(slot) {
            log::info!(
                "shadow-store: unloading at slot {slot}, hash {}",
                hash.checksum()
            );
        }
        self.store = None;
    }

    fn account_data_notifications_enabled(&self) -> bool {
        self.config.enabled
    }

    fn account_data_snapshot_notifications_enabled(&self) -> bool {
        self.config.enabled && self.config.bootstrap_from_snapshot
    }

    fn update_account_from_snapshot(
        &self,
        account: ReplicaAccountInfoVersions,
        slot: u64,
    ) -> PluginResult<()> {
        if !self.config.enabled || !self.config.bootstrap_from_snapshot {
            return Ok(());
        }
        self.put(record_from(account, slot)?)?;
        let n = self.counters.from_snapshot.fetch_add(1, Ordering::Relaxed) + 1;
        // A snapshot restore has no slot boundary to flush on, so it flushes
        // on count instead. Without this the whole snapshot would sit in the
        // RAM tier at once, which a mainnet-sized one would exhaust long
        // before startup finished.
        let every = self.config.flush_every_snapshot_accounts.max(1) as u64;
        if self.since_restore_flush.fetch_add(1, Ordering::Relaxed) + 1 >= every {
            self.since_restore_flush.store(0, Ordering::Relaxed);
            if let Err(e) = self.flush(slot) {
                self.lose_track(&format!("restore flush at slot {slot}: {e}"));
                return Err(e);
            }
            log::debug!("shadow-store: restore flush after {n} accounts, slot {slot}");
        }
        Ok(())
    }

    /// Held, not applied.
    ///
    /// This update belongs to a slot that is merely *processed*. Applying it
    /// now would put the store ahead of the rooted frontier, which is the bug
    /// a live run caught — see [`pending`].
    fn update_account_for_bank(
        &self,
        account: ReplicaAccountInfoVersions,
        slot: u64,
        bank_id: u64,
    ) -> PluginResult<()> {
        if !self.config.enabled || !self.is_trustworthy() {
            return Ok(());
        }
        let record = record_from(account, slot)?;
        let limit = self.config.max_buffered_records;
        let full = {
            let mut pending =
                self.pending
                    .lock()
                    .map_err(|_| GeyserPluginError::AccountsUpdateError {
                        msg: "the shadow store's pending buffer is poisoned".to_string(),
                    })?;
            pending.buffer(slot, bank_id, record, limit).err()
        };
        if let Some(full) = full {
            self.lose_track(&format!(
                "{} writes buffered, at the {} limit; a bank is not rooting",
                full.records, full.limit
            ));
            return Err(GeyserPluginError::AccountsUpdateError {
                msg: format!("shadow store buffer full at {} records", full.records),
            });
        }
        self.counters.from_replay.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// The moment of truth: every account from the snapshot has arrived, so
    /// the store should now hold exactly the state the snapshot described —
    /// and the snapshot's filename says what that state hashes to.
    fn notify_end_of_startup(&self) -> PluginResult<()> {
        if !self.config.enabled {
            return Ok(());
        }
        let store = self.store()?;
        let slot = {
            let guard = store
                .read()
                .map_err(|_| GeyserPluginError::AccountsUpdateError {
                    msg: "the shadow store lock is poisoned".to_string(),
                })?;
            // The snapshot's slot, from whatever the store already knew plus
            // what just arrived. Agave does not pass it to this callback, so
            // it is taken from the archive when available.
            guard.checkpoint().ok().flatten().map(|c| c.slot)
        };

        let expected = self
            .config
            .snapshot_archives_dir
            .as_deref()
            .and_then(report::newest_snapshot_hash);

        let startup_slot = expected.as_ref().map(|(s, _)| *s).or(slot).unwrap_or(0);
        let hash = self.flush(startup_slot)?;

        if !self.is_trustworthy() {
            let report = Report {
                slot: 0,
                checksum: String::from("-"),
                accounts_from_snapshot: self.snapshot_count(),
                accounts_from_replay: self.replay_count(),
                expected: expected.map(|(_, h)| h),
                verdict: Verdict::Untrusted,
            };
            log::error!("shadow-store: {report}");
            report.write(self.config.report_path.as_deref());
            return Ok(());
        }

        let verdict = match &expected {
            Some((archive_slot, archive_hash)) => {
                let ours = hash.checksum().to_string();
                if &ours == archive_hash {
                    log::info!(
                        "shadow-store: startup hash MATCHES the validator's at slot \
                         {archive_slot}: {ours} ({} accounts from the snapshot)",
                        self.snapshot_count()
                    );
                    Verdict::Match
                } else {
                    log::error!(
                        "shadow-store: startup hash MISMATCH at slot {archive_slot}: \
                         ours {ours}, the validator's {archive_hash} ({} accounts \
                         from the snapshot)",
                        self.snapshot_count()
                    );
                    Verdict::Mismatch
                }
            }
            None => {
                log::info!(
                    "shadow-store: startup complete at slot {startup_slot}, hash {} \
                     ({} accounts); set shadow.snapshot_archives_dir to have this \
                     checked automatically",
                    hash.checksum(),
                    self.snapshot_count()
                );
                Verdict::Unchecked
            }
        };

        let report = Report {
            slot: startup_slot,
            checksum: hash.checksum().to_string(),
            accounts_from_snapshot: self.snapshot_count(),
            accounts_from_replay: self.replay_count(),
            expected: expected.map(|(_, h)| h),
            verdict,
        };
        report.write(self.config.report_path.as_deref());

        if verdict == Verdict::Mismatch && self.config.abort_on_mismatch {
            return Err(GeyserPluginError::Custom(Box::new(report)));
        }
        Ok(())
    }

    /// Bank-scoped statuses, which is where `Rooted` and `Dead` arrive.
    ///
    /// Overriding this rather than `update_slot_status` is the point: only
    /// this callback carries the `bank_id`, and without it a root cannot be
    /// matched to the fork whose writes should be applied. The default
    /// implementation forwards here to `update_slot_status`, which is how the
    /// first version of this plugin saw `Rooted` without ever learning which
    /// bank it belonged to.
    fn update_bank_status(
        &self,
        slot: u64,
        _parent: Option<u64>,
        status: &SlotStatus,
        bank_id: u64,
    ) -> PluginResult<()> {
        if !self.config.enabled {
            return Ok(());
        }
        if let SlotStatus::Dead(reason) = status {
            if let Ok(mut pending) = self.pending.lock() {
                let dropped = pending.drop_bank(slot, bank_id);
                if dropped > 0 {
                    log::debug!(
                        "shadow-store: dropped {dropped} writes from dead bank \
                         {bank_id} at slot {slot} ({reason})"
                    );
                }
            }
            return Ok(());
        }
        // Rooted is the one that matters: the slot will not be rolled back, so
        // its writes can be applied and the checkpoint advanced. Applying on
        // Processed would put the store ahead of consensus.
        if !matches!(status, SlotStatus::Rooted) {
            return Ok(());
        }
        if !self.is_trustworthy() {
            return Ok(());
        }
        let applied = self.apply_rooted(slot, bank_id)?;
        log::trace!("shadow-store: slot {slot} rooted, applied {applied} writes");
        let hash = match self.flush(slot) {
            Ok(hash) => hash,
            Err(e) => {
                self.counters.flush_failures.fetch_add(1, Ordering::Relaxed);
                // The writes were applied to RAM but did not reach disk, so
                // the store and its hash no longer describe the same state.
                self.lose_track(&format!("flush at slot {slot}: {e}"));
                return Err(e);
            }
        };
        let checksum = hash.checksum().to_string();
        if let Ok(mut recent) = self.recent.lock() {
            recent.push_back((slot, checksum.clone()));
            while recent.len() > RECENT_SLOTS {
                recent.pop_front();
            }
        }
        // A snapshot the validator wrote is the only thing that publishes its
        // own accounts lattice hash, so this is where a running node can be
        // checked rather than merely observed.
        self.check_against_any_new_archive()?;

        let n = self.counters.rooted_slots.fetch_add(1, Ordering::Relaxed) + 1;
        let every = self.config.report_every_slots.max(1);
        if n.is_multiple_of(every) {
            let report = Report {
                slot,
                checksum: checksum.clone(),
                accounts_from_snapshot: self.snapshot_count(),
                accounts_from_replay: self.replay_count(),
                expected: None,
                verdict: Verdict::Unchecked,
            };
            log::info!(
                "shadow-store: rooted slot {slot}, hash {}, {} accounts from replay",
                report.checksum,
                report.accounts_from_replay
            );
            report.write(self.config.report_path.as_deref());
        }
        Ok(())
    }
}

/// Agave's entry point. Returns a raw pointer it takes ownership of.
///
/// # Safety
///
/// Called by the Geyser plugin manager through the C ABI.
#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)]
pub unsafe extern "C" fn _create_plugin() -> *mut dyn GeyserPlugin {
    let plugin: Box<dyn GeyserPlugin> = Box::new(ShadowStorePlugin::new());
    Box::into_raw(plugin)
}

/// Read the slot and hash out of a `snapshot-<slot>-<hash>.tar.*` filename.
pub fn parse_snapshot_archive_name(name: &str) -> Option<(u64, String)> {
    let rest = name.strip_prefix("snapshot-")?;
    let (slot, rest) = rest.split_once('-')?;
    let hash = rest.split(".tar").next()?;
    if hash.is_empty() {
        return None;
    }
    Some((slot.parse().ok()?, hash.to_string()))
}

/// Re-exported for tests that want the store path logic without a validator.
pub fn open_store(
    path: &Path,
    config: &ShadowConfig,
) -> Result<StateStore, state_store::StoreError> {
    StateStore::open(
        path,
        StoreConfig {
            active_accounts: config.active_accounts,
            record_capacity: config.record_capacity,
            ..StoreConfig::default()
        },
    )
}

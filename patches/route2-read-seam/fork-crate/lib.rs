//! `state-store` as an alternative accounts store for a forked Agave.
//!
//! This is the glue route 2 needs and that neither side can own alone: the
//! trait lives in `accounts-db`, the store lives in this project's crates, and
//! something has to implement one in terms of the other.
//!
//! It covers **both halves of tier three**:
//!
//! * `store` takes every account reaching a storage file, from
//!   `write_accounts_to_storage` — the single funnel. So this store holds what
//!   the append-vecs hold.
//! * `observe` compares its own answer against the index and storage on every
//!   load, and `serve` can answer instead.
//!
//! Having the write half is what makes serving possible at all. Before it, a
//! source could only read a store somebody else had populated — the Geyser
//! plugin in another `dlopen`'d instance, or `snapshot-reader` offline — with
//! no way to stay current.
//!
//! # Verify first
//!
//! `AGAVE_STATE_STORE_SERVE` is unset by default, so `is_serving` is false:
//! the index and storage answer, and this store only checks itself. Set it to
//! `1` and the index is no longer consulted on the read path, which is where
//! the memory saving lives — and is only reasonable once `diverged` has stayed
//! at zero for a long run.
//!
//! # Flushing
//!
//! There is no second hook for slot boundaries. Writes arrive grouped by slot
//! as the write cache flushes, so this flushes when it sees a slot higher than
//! the last — which costs one comparison per write and no extra Agave surface.

use {
    shadow_store::{LoadedAccount, Pending, ReadVerifier},
    solana_account::{Account, AccountSharedData, ReadableAccount},
    solana_accounts_db::shadow_account_source::{ShadowAccountSource, ShadowIndexInfo},
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    state_store::{StateStore, StoreConfig},
    std::{
        fmt,
        path::Path,
        sync::{
            RwLock,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
    },
};

/// Where the store is, how large its RAM tier may be, and whether it serves.
pub struct Config {
    pub path: std::path::PathBuf,
    pub active_accounts: usize,
    pub record_capacity: usize,
    /// Answer reads instead of the index. Off unless explicitly asked for.
    pub serve: bool,
    /// Be the durable tier: no append-vec, no index entry. Strictly stronger
    /// than `serve`, and only honoured with `serve` and
    /// `accept_no_program_scans` both set.
    pub authoritative: bool,
    /// An explicit acknowledgement that `getProgramAccounts` and friends will
    /// stop working. Required for `authoritative`, because the cost is a
    /// capability loss rather than a performance trade and should not be
    /// possible to enable by accident.
    pub accept_no_program_scans: bool,
    /// Log a line every this many observed loads. 0 disables.
    pub report_every: u64,
}

/// `state-store` behind both halves of `accounts-db`'s tier three.
pub struct StateStoreSource {
    store: RwLock<StateStore>,
    verifier: ReadVerifier,
    /// Empty. Nothing is buffered on this side: a write arrives here only when
    /// Agave is already committing it to storage, so there is no window in
    /// which this store is deliberately behind. Every disagreement is
    /// therefore a real one.
    pending: Pending,
    serving: AtomicBool,
    authoritative: AtomicBool,
    /// The highest slot written so far, so a flush can be triggered when it
    /// advances.
    last_slot: AtomicU64,
    stored: AtomicU64,
    observed: AtomicU64,
    served: AtomicU64,
    flushes: AtomicU64,
    lost: AtomicBool,
    report_every: u64,
}

impl fmt::Debug for StateStoreSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateStoreSource")
            .field("serving", &self.serving.load(Ordering::Relaxed))
            .field("stored", &self.stored.load(Ordering::Relaxed))
            .field("observed", &self.observed.load(Ordering::Relaxed))
            .finish()
    }
}

impl StateStoreSource {
    pub fn open(config: &Config) -> Result<Self, state_store::StoreError> {
        let store = StateStore::open(
            &config.path,
            StoreConfig {
                active_accounts: config.active_accounts,
                record_capacity: config.record_capacity,
                // The two owners Agave's index generation asks about
                // (INDEX_OWNERS_OF_INTEREST). Indexing them is what lets
                // startup answer from metadata instead of scanning the whole
                // store -- measured at 2,237 seconds on a 190 GB mainnet
                // store, on every single start.
                indexed_owners: vec![
                    solana_sdk_ids::stake::ID.to_bytes(),
                    solana_sdk_ids::vote::ID.to_bytes(),
                ],
                ..StoreConfig::default()
            },
        )?;

        // A store with no checkpoint has never been bootstrapped, and neither
        // serving nor authoritative mode can be honoured from one.
        //
        // Serving would answer every read from an empty store. Authoritative
        // mode is worse: `generate_index_from` is answered from here, so the
        // node would rebuild its bank against an identity lattice hash and a
        // capitalization of zero -- a node that has no state at all and no
        // append-vec index to notice with.
        //
        // This is the precondition the config-level guards cannot see, because
        // it is a property of the store rather than of the configuration. It
        // is checked here, where the store is open.
        // A bootstrap flushes periodically, and every flush persists the
        // checkpoint -- so a store is checkpointed, and therefore looks
        // bootstrapped, from the first flush onwards. Observed for real: a
        // mainnet load was at slot 327066037 of 475287653 and the store
        // already reported itself ready. Serving from that, or being
        // authoritative over it, would be serving 69% of the state as if it
        // were all of it.
        //
        // The bootstrap tools write this marker for the duration of a load and
        // remove it only on success, so its presence means "incomplete",
        // whatever the checkpoint says.
        let in_progress = config.path.join(".bootstrap-in-progress");
        if in_progress.exists() {
            log::error!(
                "state-store source: {:?} exists, so a bootstrap of this store is \
                 either running or was interrupted. The checkpoint is therefore at a \
                 partial slot. Refusing to serve reads or act as the durable tier; \
                 observing only.",
                in_progress
            );
        }
        let bootstrapped = !in_progress.exists()
            && match store.checkpoint() {
            Ok(Some(checkpoint)) => {
                log::info!(
                    "state-store source: store is bootstrapped to slot {}",
                    checkpoint.slot
                );
                true
            }
            Ok(None) => {
                log::error!(
                    "state-store source: this store has no checkpoint, so it has \
                     never been bootstrapped. Refusing to serve reads or act as \
                     the durable tier from an empty store. Observing only. \
                     Bootstrap it from a snapshot first \
                     with `store-bootstrap --snapshot <extracted> --store \
                     <this path>`. NOT the `scan` example: that measures a \
                     snapshot without loading it and leaves no store behind."
                );
                false
            }
            Err(err) => {
                log::error!(
                    "state-store source: cannot read the store's checkpoint \
                     ({err}); refusing to serve or be authoritative"
                );
                false
            }
        };

        let authoritative = bootstrapped && decide_authoritative(&config);
        let serve = bootstrapped && config.serve;
        if config.serve && !bootstrapped {
            log::error!("state-store source: SERVE was asked for and is refused");
        }
        if config.authoritative && !bootstrapped {
            log::error!("state-store source: AUTHORITATIVE was asked for and is refused");
        }
        // Report what is IN EFFECT, and separately what was asked for. This
        // line used to print `config.serve` -- the request -- so a node whose
        // serving had just been refused still logged `serving=true` three
        // lines below the refusal. A status line that contradicts the lines
        // above it is worse than no status line.
        log::info!(
            "state-store source: opened {:?}, checkpoint {:?}, hash {}, \
             serving={serve} authoritative={authoritative} \
             (requested serve={} authoritative={})",
            config.path,
            store.checkpoint().ok().flatten().map(|c| c.slot),
            store.lt_hash_checksum(),
            config.serve,
            config.authoritative,
        );
        Ok(Self {
            store: RwLock::new(store),
            verifier: ReadVerifier::new(),
            pending: Pending::new(),
            serving: AtomicBool::new(serve),
            authoritative: AtomicBool::new(authoritative),
            last_slot: AtomicU64::new(0),
            stored: AtomicU64::new(0),
            observed: AtomicU64::new(0),
            served: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            lost: AtomicBool::new(false),
            report_every: config.report_every,
        })
    }

    /// Build from the environment, if `AGAVE_STATE_STORE_PATH` is set.
    ///
    /// Environment variables rather than command-line flags on purpose: this
    /// is an experimental seam and a flag would imply it is supported.
    pub fn from_env() -> Option<Self> {
        let path = std::env::var("AGAVE_STATE_STORE_PATH").ok()?;
        let num = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let config = Config {
            path: Path::new(&path).to_path_buf(),
            active_accounts: num("AGAVE_STATE_STORE_ACTIVE_ACCOUNTS", 1 << 20),
            record_capacity: num("AGAVE_STATE_STORE_RECORD_CAPACITY", 1 << 21),
            serve: std::env::var("AGAVE_STATE_STORE_SERVE").is_ok_and(|v| v == "1"),
            authoritative: std::env::var("AGAVE_STATE_STORE_AUTHORITATIVE")
                .is_ok_and(|v| v == "1"),
            accept_no_program_scans: std::env::var(
                "AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS",
            )
            .is_ok_and(|v| v == "1"),
            report_every: num("AGAVE_STATE_STORE_REPORT_EVERY", 100_000) as u64,
        };
        match Self::open(&config) {
            Ok(source) => Some(source),
            Err(e) => {
                log::error!("state-store source: cannot open {path:?}: {e}");
                None
            }
        }
    }

    /// Once a write is lost this store is incomplete, so it stops serving and
    /// stops claiming its comparisons mean anything.
    ///
    /// Agave logs and carries on, so nothing else would notice.
    fn lose_track(&self, why: &str) {
        if !self.lost.swap(true, Ordering::Relaxed) {
            self.serving.store(false, Ordering::Relaxed);
            // Also stop being the durable tier. If this store has a hole and
            // is the only copy, the node has to fail loudly rather than serve
            // an account it no longer has — and falling back to the index is
            // not available, because nothing has been writing one.
            self.authoritative.store(false, Ordering::Relaxed);
            log::error!(
                "state-store source: lost a write ({why}); no longer serving and \
                 no longer reporting verdicts"
            );
        }
    }

    pub fn is_trustworthy(&self) -> bool {
        !self.lost.load(Ordering::Relaxed)
    }

    /// Settle everything written for slots below `slot`.
    fn flush_through(&self, slot: Slot) {
        let Ok(mut guard) = self.store.write() else {
            self.lose_track("the store lock is poisoned");
            return;
        };
        if let Err(e) = guard.flush(slot) {
            self.lose_track(&format!("flush at slot {slot}: {e}"));
            return;
        }
        // Bound the RAM tier. The thresholds are against `active_accounts`,
        // which is what the index was sized for; the slab is larger on purpose.
        let active = guard.config().active_accounts;
        if active > 0 && guard.resident() > active * 75 / 100 {
            let want = guard.resident().saturating_sub(active / 2);
            guard.age();
            let freed = guard.evict(want);
            if freed > 0 {
                // Compact straight away: eviction leaves tombstones, and an
                // insert is refused on probe length rather than free space.
                guard.compact_index();
            }
        }
        guard.maintain();
        self.flushes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn report(&self) -> String {
        let serving = self.serving.load(Ordering::Relaxed);
        let authoritative = self.authoritative.load(Ordering::Relaxed);
        format!(
            "serving={serving} authoritative={authoritative} stored={} served={} flushes={} trustworthy={} {}",
            self.stored.load(Ordering::Relaxed),
            self.served.load(Ordering::Relaxed),
            self.flushes.load(Ordering::Relaxed),
            self.is_trustworthy(),
            self.verifier.line(),
        )
    }

    pub fn examples(&self) -> Vec<String> {
        self.verifier.examples()
    }
}

impl ShadowAccountSource for StateStoreSource {
    fn is_serving(&self) -> bool {
        self.serving.load(Ordering::Relaxed)
    }

    fn is_authoritative(&self) -> bool {
        self.authoritative.load(Ordering::Relaxed)
    }

    fn index_generation_info(&self, owners: &[Pubkey]) -> Option<ShadowIndexInfo> {
        // One pass over the whole store. At mainnet scale this is minutes, and
        // it replaces a scan of every append-vec, so it is the same order of
        // work -- not an addition to startup.
        // A write lock, because the fast path persists the totals it had to
        // scan for -- so a store that has never established them pays that
        // once rather than on every start.
        let mut guard = self.store.write().unwrap_or_else(|e| e.into_inner());
        let wanted: Vec<[u8; 32]> = owners.iter().map(|o| o.to_bytes()).collect();

        let info = match guard.bootstrap_info(&wanted) {
            Ok(info) => info,
            Err(err) => {
                // Falling back to Agave's own scan would be wrong here: in
                // authoritative mode the storage files are not the truth, so a
                // scan of them would produce an index describing state nobody
                // is maintaining. Lose track instead, which drops out of
                // authoritative mode and makes the node fail loudly.
                self.lose_track(&format!("bootstrap scan failed: {err}"));
                return None;
            }
        };

        log::warn!(
            "state-store source: supplying index generation from the store -- \
             {} live accounts, {} zero-lamport records skipped, data_len={}, \
             capitalization={}",
            info.live_accounts,
            info.zero_lamport_records,
            info.accounts_data_len,
            info.capitalization,
        );

        Some(ShadowIndexInfo {
            accounts_data_len: info.accounts_data_len,
            // `.0` rather than passing the LtHash: this crate's
            // solana-lattice-hash is the crates.io 4.4.2 and Agave's is the
            // workspace 5.0.0-alpha.1. Identical layout, different types.
            lt_hash: info.lt_hash.0,
            capitalization: info.capitalization,
            pubkeys_by_owner: info
                .pubkeys_by_owner
                .into_iter()
                .map(|(owner, keys)| {
                    (
                        Pubkey::new_from_array(owner),
                        keys.into_iter().map(Pubkey::new_from_array).collect(),
                    )
                })
                .collect(),
        })
    }

    fn serve(&self, pubkey: &Pubkey) -> Option<(AccountSharedData, Slot)> {
        let guard = self.store.read().ok()?;
        let record = match guard.get_uncached(&pubkey.to_bytes()) {
            Ok(found) => found?,
            Err(e) => {
                // A read failure must not be reported as "no such account":
                // that is a valid answer the runtime acts on, and answering it
                // wrongly would diverge silently.
                drop(guard);
                self.lose_track(&format!("read failed while serving: {e}"));
                return None;
            }
        };
        self.served.fetch_add(1, Ordering::Relaxed);
        let account = AccountSharedData::from(Account {
            lamports: record.lamports,
            data: record.data.to_vec(),
            owner: Pubkey::new_from_array(record.owner),
            executable: record.executable,
            rent_epoch: record.rent_epoch,
        });
        // The slot the account was last written at, which is why the record
        // carries one. Agave's callers use it.
        Some((account, record.slot))
    }

    fn observe(&self, pubkey: &Pubkey, authoritative: Option<(&AccountSharedData, Slot)>) {
        if !self.is_trustworthy() {
            return;
        }
        let Ok(guard) = self.store.read() else {
            self.lose_track("the store lock is poisoned");
            return;
        };
        let theirs = authoritative.map(|(account, _slot)| LoadedAccount {
            lamports: account.lamports(),
            owner: account.owner().as_ref(),
            executable: account.executable(),
            data: account.data(),
        });
        self.verifier
            .observe(&guard, &self.pending, &pubkey.to_bytes(), theirs);
        drop(guard);

        if self.report_every == 0 {
            return;
        }
        let n = self.observed.fetch_add(1, Ordering::Relaxed) + 1;
        if n % self.report_every == 0 {
            log::info!("state-store source: {}", self.report());
            for example in self.examples().iter().take(4) {
                log::info!("state-store source: diverged {example}");
            }
        }
    }

    fn store(
        &self,
        slot: Slot,
        pubkey: &Pubkey,
        lamports: u64,
        owner: &Pubkey,
        executable: bool,
        data: &[u8],
    ) {
        if !self.is_trustworthy() {
            return;
        }
        // Writes arrive grouped by slot as the write cache flushes, so a slot
        // higher than the last means everything below it is complete. That is
        // the flush point, and it needs no extra hook in Agave.
        let previous = self.last_slot.load(Ordering::Relaxed);
        if slot > previous {
            self.last_slot.store(slot, Ordering::Relaxed);
            if previous > 0 {
                self.flush_through(previous);
            }
        }

        let record = colored_index::AccountRecord {
            key: pubkey.to_bytes(),
            lamports,
            owner: owner.to_bytes(),
            executable,
            rent_epoch: u64::MAX,
            data: data.to_vec().into_boxed_slice(),
            slot,
        };
        let Ok(guard) = self.store.read() else {
            self.lose_track("the store lock is poisoned");
            return;
        };
        if let Err(e) = guard.put(record) {
            drop(guard);
            self.lose_track(&format!("put failed at slot {slot}: {e}"));
            return;
        }
        self.stored.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for StateStoreSource {
    fn drop(&mut self) {
        // Settle whatever is dirty, so the store is left consistent with a
        // slot rather than with nothing.
        let slot = self.last_slot.load(Ordering::Relaxed);
        if slot > 0 {
            self.flush_through(slot);
        }
        log::info!("state-store source: closing, {}", self.report());
    }
}

/// Whether authoritative mode may be turned on, given the config.
///
/// A pure function so the three rules can be tested without opening a store.
/// It refuses rather than silently downgrading, and the two preconditions are
/// not arbitrary:
///
/// * Without `serve`, reads would still go to the index -- which, with no
///   entries being written, answers "no such account" for *everything*. That
///   is not a degraded node, it is a node that has lost its state while
///   believing it is fine.
/// * Without the acknowledgement, a capability disappears silently:
///   `getProgramAccounts` resolves through the index's secondary owner map, and
///   this store is keyed by pubkey alone.
pub fn decide_authoritative(config: &Config) -> bool {
    if !config.authoritative {
        false
    } else if !config.serve {
        log::error!(
            "state-store source: refusing AUTHORITATIVE without SERVE. With no \
             index entries being written, reads through the index would report \
             every account as absent."
        );
        false
    } else if !config.accept_no_program_scans {
        log::error!(
            "state-store source: refusing AUTHORITATIVE without \
             ACCEPT_NO_PROGRAM_SCANS. This store is keyed by pubkey only, so \
             getProgramAccounts cannot be served from it; set that variable to \
             say so deliberately."
        );
        false
    } else {
        log::warn!(
            "state-store source: AUTHORITATIVE. No append-vec is written and no \
             index entry is made, so there is no fallback if this store is \
             wrong, and program-account scans will not work."
        );
        true
    }
}

#[cfg(test)]
mod authoritative_tests {
    use super::*;

    fn config(authoritative: bool, serve: bool, accept: bool) -> Config {
        Config {
            path: std::path::PathBuf::from("/nonexistent"),
            active_accounts: 1,
            record_capacity: 1,
            serve,
            authoritative,
            accept_no_program_scans: accept,
            report_every: 0,
        }
    }

    #[test]
    fn off_when_not_asked_for() {
        // The observe-only config, which is what AGAVE_STATE_STORE_PATH alone
        // produces.
        assert!(!decide_authoritative(&config(false, false, false)));
    }

    #[test]
    fn refused_without_serve() {
        // The dangerous case: writes stop going to the index while reads keep
        // consulting it, so every account reads as absent.
        assert!(!decide_authoritative(&config(true, false, true)));
    }

    #[test]
    fn refused_without_accepting_the_capability_loss() {
        assert!(!decide_authoritative(&config(true, true, false)));
    }

    #[test]
    fn granted_with_both_preconditions() {
        assert!(decide_authoritative(&config(true, true, true)));
    }

    #[test]
    fn neither_precondition_alone_enables_it() {
        assert!(!decide_authoritative(&config(true, false, false)));
        // And the preconditions do nothing on their own.
        assert!(!decide_authoritative(&config(false, true, true)));
    }
}

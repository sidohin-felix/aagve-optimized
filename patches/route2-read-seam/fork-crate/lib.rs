//! `state-store` as an alternative accounts store for a forked Agave.
//!
//! This is the glue that route 2 needs and that neither side can own alone:
//! the trait lives in `accounts-db`, the store lives in this project's own
//! crates, and something has to implement one in terms of the other.
//!
//! # What it does today
//!
//! Reads only, and verification only. It opens an existing store and, on every
//! tier-three load, compares its own answer against the index and the storage
//! files. `is_serving` returns false, so the validator's behaviour is
//! unchanged and the store is never asked to answer.
//!
//! # What it does not do
//!
//! **Writes.** Nothing here populates the store; it reads one that was
//! populated elsewhere — by `snapshot-reader` from a snapshot, or by the
//! `shadow-store` Geyser plugin in a previous run. So the store does not track
//! the validator as it advances, and once the validator replays past the slot
//! the store was built at, disagreements are expected rather than meaningful.
//!
//! That is why the first useful run halts the validator at the snapshot's own
//! slot: then every read is against state the store actually holds, and a
//! non-zero `diverged` count means something real.
//!
//! Closing that gap means taking over the *write* path too, so that
//! `store_accounts` reaches this store instead of the append-vecs. That is the
//! next step and it is what finally makes the index removable.

use {
    shadow_store::{LoadedAccount, Pending, ReadVerifier},
    solana_account::{AccountSharedData, ReadableAccount},
    solana_accounts_db::shadow_account_source::ShadowAccountSource,
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    state_store::{StateStore, StoreConfig},
    std::{
        fmt,
        path::Path,
        sync::atomic::{AtomicU64, Ordering},
    },
};

/// Where the store is and how big its RAM tier may be.
pub struct Config {
    pub path: std::path::PathBuf,
    pub active_accounts: usize,
    pub record_capacity: usize,
    /// Log a line every this many observed loads. 0 disables.
    pub report_every: u64,
}

/// A `state-store` behind `accounts-db`'s tier-three read path.
pub struct StateStoreSource {
    store: StateStore,
    verifier: ReadVerifier,
    /// Empty: nothing buffers writes on this side yet, so no answer can be
    /// explained away as "a pending write has not landed". Every disagreement
    /// is therefore reported as a divergence, which is the honest default
    /// until the write path is taken over.
    pending: Pending,
    observed: AtomicU64,
    report_every: u64,
}

impl fmt::Debug for StateStoreSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateStoreSource")
            .field("path", &self.store.path())
            .field("checkpoint", &self.store.checkpoint().ok().flatten().map(|c| c.slot))
            .finish()
    }
}

impl StateStoreSource {
    /// Open the store at `config.path`. It must already exist and hold state.
    pub fn open(config: &Config) -> Result<Self, state_store::StoreError> {
        let store = StateStore::open(
            &config.path,
            StoreConfig {
                active_accounts: config.active_accounts,
                record_capacity: config.record_capacity,
                ..StoreConfig::default()
            },
        )?;
        log::info!(
            "state-store source: opened {:?}, checkpoint {:?}, hash {}",
            config.path,
            store.checkpoint().ok().flatten().map(|c| c.slot),
            store.lt_hash_checksum(),
        );
        Ok(Self {
            store,
            verifier: ReadVerifier::new(),
            pending: Pending::new(),
            observed: AtomicU64::new(0),
            report_every: config.report_every,
        })
    }

    /// Build from `AGAVE_STATE_STORE_PATH`, if it is set.
    ///
    /// An environment variable rather than a command-line flag on purpose:
    /// this is an experimental seam, and a flag would imply it is supported.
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

    pub fn report(&self) -> String {
        self.verifier.line()
    }

    pub fn examples(&self) -> Vec<String> {
        self.verifier.examples()
    }
}

impl ShadowAccountSource for StateStoreSource {
    fn is_serving(&self) -> bool {
        // Verification only. Serving would mean this store answering reads the
        // runtime executes against, and nothing has earned that yet.
        false
    }

    fn observe(&self, pubkey: &Pubkey, authoritative: Option<(&AccountSharedData, Slot)>) {
        let theirs = authoritative.map(|(account, _slot)| LoadedAccount {
            lamports: account.lamports(),
            owner: account.owner().as_ref(),
            executable: account.executable(),
            data: account.data(),
        });
        self.verifier
            .observe(&self.store, &self.pending, &pubkey.to_bytes(), theirs);

        if self.report_every == 0 {
            return;
        }
        let n = self.observed.fetch_add(1, Ordering::Relaxed) + 1;
        if n % self.report_every == 0 {
            log::info!("state-store source: {}", self.verifier.line());
            for example in self.verifier.examples().iter().take(4) {
                log::info!("state-store source: diverged {example}");
            }
        }
    }
}

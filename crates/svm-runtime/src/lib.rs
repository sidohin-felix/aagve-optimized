//! Serving accounts from [`StateStore`] to the Solana VM.
//!
//! The design note calls this the largest remaining risk: everything else in
//! this repo stores accounts, and nothing yet proves the SVM will *execute*
//! against that storage. This crate is the join. It is small on purpose --
//! the whole account-loading interface the SVM asks for is one method.
//!
//! # The interface
//!
//! [`solana_svm_callback::TransactionProcessingCallback`] is what the SVM
//! pulls accounts through. In the published 4.4.2 crate it is:
//!
//! ```text
//! fn get_account_shared_data(&self, pubkey: &Pubkey) -> Option<AccountSharedData>;
//! fn inspect_account(&self, _: &Pubkey, _: AccountState, _is_writable: bool) {}
//! ```
//!
//! # Version skew, measured not assumed
//!
//! Agave's own tree (5.0.0-alpha.1, the Alpenglow line this follower targets)
//! has **already refactored this trait**. There it is split in two:
//!
//! ```text
//! pub trait AccountLoadCallback {
//!     fn get_account_shared_data(&self, pubkey: &Pubkey) -> Option<AccountSharedData>;
//! }
//! pub trait TransactionProcessingCallback: AccountLoadCallback {
//!     fn get_account_shared_data_if(&self, pubkey: &Pubkey,
//!         load_filter: impl Fn(u64, &Pubkey, usize) -> bool) -> Option<AccountSharedData> { .. }
//! }
//! ```
//!
//! `inspect_account` and `AccountState` are gone; `get_account_shared_data_if`
//! is new and has a default body. Both shapes need the *same single method*
//! from us, so [`StoreAccounts::load`] is the real adapter and the trait impls
//! are two lines each. Moving to the 5.0 line means deleting `inspect_account`
//! and adding an `AccountLoadCallback` impl -- nothing in [`StoreAccounts::load`]
//! changes. That is the point of keeping the adapter separate from the impl.
//!
//! 5.0.0-alpha.1 is not published, so this crate builds against 4.4.2, which is
//! the newest published `solana-svm` and whose `rust-version` is 1.98.1 --
//! exactly this workspace's pinned toolchain.
//!
//! # The error channel the trait does not have
//!
//! `get_account_shared_data` returns `Option`, not `Result`. A failed read from
//! MDBX and an account that genuinely does not exist are therefore
//! **indistinguishable to the SVM**, and the second one is a normal, valid
//! answer -- it is how account creation works. A replayer that swallowed a disk
//! error here would execute against a silently wrong world and diverge from
//! consensus without any error surfacing.
//!
//! So [`StoreAccounts`] counts load failures, and
//! [`StoreAccounts::results_are_trustworthy`] is the check a caller **must**
//! make after every batch. It is not advisory. See the test
//! `a_store_error_is_counted_and_not_mistaken_for_a_missing_account`.

use colored_index::AccountRecord;
use solana_account::{Account, AccountSharedData, ReadableAccount};
use solana_pubkey::Pubkey;
use solana_svm::{
    account_loader::FeesOnlyTransaction,
    transaction_processing_result::{ProcessedTransaction, TransactionProcessingResult},
};
use solana_svm_callback::{AccountState, InvokeContextCallback, TransactionProcessingCallback};
use state_store::{StateStore, StoreError};
use std::sync::atomic::{AtomicU64, Ordering};

/// What can go wrong applying a batch's results.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("store write failed: {0}")]
    Store(#[from] StoreError),
    #[error(
        "refusing to commit: {failed} account load(s) failed and were reported to the \
         SVM as missing accounts, so this batch executed against a world that may not \
         have been the real one"
    )]
    UntrustedLoads { failed: u64 },
}

pub mod sysvars;

/// Turn a stored record into what the SVM wants.
///
/// This copies the account data. `AccountSharedData` owns an `Arc<Vec<u8>>`
/// and [`AccountRecord`] owns a `Box<[u8]>`, so there is no way to hand over
/// the bytes without a copy. Storing `Arc<Vec<u8>>` in the record instead
/// would make this free -- worth doing before anyone cares about throughput,
/// and noted in the docs rather than done here because it changes the on-disk
/// codec's in-memory side and every caller of `AccountRecord`.
pub fn to_shared_data(record: &AccountRecord) -> AccountSharedData {
    AccountSharedData::from(Account {
        lamports: record.lamports,
        data: record.data.to_vec(),
        owner: Pubkey::new_from_array(record.owner),
        executable: record.executable,
        rent_epoch: record.rent_epoch,
    })
}

/// Turn what the SVM produced back into a stored record.
pub fn from_shared_data(key: &Pubkey, account: &AccountSharedData, slot: u64) -> AccountRecord {
    AccountRecord {
        pre_image: colored_index::PreImage::Unknown,
        slot,
        key: key.to_bytes(),
        lamports: account.lamports(),
        owner: account.owner().to_bytes(),
        executable: account.executable(),
        rent_epoch: account.rent_epoch(),
        data: std::sync::Arc::new(account.data().to_vec()),
    }
}

/// What a commit did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitReport {
    /// Transactions that executed successfully; their writes landed.
    pub committed: usize,
    /// Transactions that were processed but failed. Only the fee payer and any
    /// durable nonce are written -- every other change is rolled back.
    pub rolled_back: usize,
    /// Transactions the SVM declined to process at all. Nothing is written.
    pub dropped: usize,
    /// Accounts actually written to the store.
    pub accounts_written: usize,
}

/// [`StateStore`] behind the SVM's account-loading interface.
pub struct StoreAccounts<'a> {
    store: &'a StateStore,
    hits: AtomicU64,
    misses: AtomicU64,
    load_errors: AtomicU64,
}

impl<'a> StoreAccounts<'a> {
    pub fn new(store: &'a StateStore) -> Self {
        Self {
            store,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            load_errors: AtomicU64::new(0),
        }
    }

    pub fn store(&self) -> &'a StateStore {
        self.store
    }

    /// The one operation the SVM needs, with the error kept rather than
    /// flattened into `None`.
    ///
    /// Both the 4.4.2 trait and Agave's 5.0 `AccountLoadCallback` delegate
    /// here, which is why the version skew costs nothing.
    pub fn load(&self, pubkey: &Pubkey) -> Result<Option<AccountSharedData>, StoreError> {
        match self.store.get(&pubkey.to_bytes()) {
            Ok(Some(record)) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Ok(Some(to_shared_data(record)))
            }
            Ok(None) => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
            Err(e) => {
                self.load_errors.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    /// Loads that failed and were reported to the SVM as "no such account".
    pub fn load_errors(&self) -> u64 {
        self.load_errors.load(Ordering::Relaxed)
    }

    /// Whether execution results may be believed.
    ///
    /// False means at least one account load failed and the SVM was told the
    /// account did not exist. Anything computed from that batch is suspect and
    /// must not be committed. Check this after **every** batch.
    pub fn results_are_trustworthy(&self) -> bool {
        self.load_errors() == 0
    }

    /// Apply a batch's results to the store.
    ///
    /// Refuses to write anything if any load failed, because then the
    /// execution that produced these results ran against a world that may not
    /// have been the real one.
    /// `slot` is the slot these transactions executed at, and is recorded on
    /// every account the batch writes. Agave's read path returns the slot an
    /// account was last written at, so a store that intends to serve reads has
    /// to know it.
    pub fn commit(
        &self,
        slot: u64,
        results: &[TransactionProcessingResult],
    ) -> Result<CommitReport, CommitError> {
        if !self.results_are_trustworthy() {
            return Err(CommitError::UntrustedLoads {
                failed: self.load_errors(),
            });
        }

        let mut report = CommitReport::default();
        for result in results {
            let Ok(processed) = result else {
                report.dropped += 1;
                continue;
            };
            match processed {
                ProcessedTransaction::Executed(executed) => {
                    let loaded = &executed.loaded_transaction;
                    if executed.execution_details.status.is_ok() {
                        for (i, (key, account)) in loaded.accounts.iter().enumerate() {
                            // touched_flags is parallel to accounts and says
                            // which ones the runtime actually wrote. Writing
                            // the untouched ones would be correct but would
                            // dirty records for no reason, and the flush cost
                            // is per dirty record.
                            if loaded.touched_flags.get(i).copied().unwrap_or(false) {
                                self.store.put(from_shared_data(key, account, slot))?;
                                report.accounts_written += 1;
                            }
                        }
                        report.committed += 1;
                    } else {
                        report.accounts_written +=
                            self.write_rollback(slot, loaded.rollback_accounts.iter())?;
                        report.rolled_back += 1;
                    }
                }
                ProcessedTransaction::FeesOnly(fees_only) => {
                    let FeesOnlyTransaction {
                        rollback_accounts, ..
                    } = fees_only.as_ref();
                    report.accounts_written +=
                        self.write_rollback(slot, rollback_accounts.iter())?;
                    report.rolled_back += 1;
                }
                // Processed but cannot modify state, so there is nothing to
                // write. Counted separately from a dropped transaction.
                ProcessedTransaction::NoOp(_) => report.dropped += 1,
            }
        }
        Ok(report)
    }

    fn write_rollback<'r>(
        &self,
        slot: u64,
        accounts: impl Iterator<Item = &'r (Pubkey, AccountSharedData)>,
    ) -> Result<usize, CommitError> {
        let mut n = 0;
        for (key, account) in accounts {
            self.store.put(from_shared_data(key, account, slot))?;
            n += 1;
        }
        Ok(n)
    }
}

// Default bodies throughout: epoch stake is only read by the stake/vote
// builtins, and this follower does not execute those. Precompiles
// (ed25519, secp256k1, secp256r1) are verified before execution by the
// caller in Agave, so the default "not a precompile" is right for a store
// adapter and wrong for a full replayer. Noted in docs/svm-integration.md.
impl InvokeContextCallback for StoreAccounts<'_> {}

impl TransactionProcessingCallback for StoreAccounts<'_> {
    fn get_account_shared_data(&self, pubkey: &Pubkey) -> Option<AccountSharedData> {
        // The error is deliberately dropped here: the trait has nowhere to put
        // it. `load` already counted it, and `commit` refuses to write once
        // the count is non-zero.
        self.load(pubkey).unwrap_or(None)
    }

    // Agave uses this to feed accounts-db's inspected-account set, which backs
    // the accounts lattice hash. This store computes no lattice hash yet, so
    // there is nothing to feed. It is also absent from Agave's 5.0 trait.
    fn inspect_account(&self, _address: &Pubkey, _state: AccountState, _is_writable: bool) {}
}

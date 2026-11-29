//! Putting sysvars where the SVM will find them: in the store.
//!
//! The SVM does not read sysvars through the account-loading callback at
//! execution time. It fills a `SysvarCache` once per batch, by calling
//! `TransactionBatchProcessor::fill_missing_sysvar_cache_entries(&callback)`
//! -- which *does* go through the callback. So the sysvar accounts have to be
//! real accounts in the store, like any other.
//!
//! That is a useful property: it means a follower that replays blocks keeps
//! sysvars in exactly the same place as everything else, and the clock the SVM
//! sees is whatever the store says. Nothing special-cases them.
//!
//! This installs the minimum a system-program transfer needs. A full replayer
//! needs more (`SlotHashes` for nonce age checks, `StakeHistory` and
//! `EpochRewards` at epoch boundaries, the deprecated `RecentBlockhashes` for
//! `AdvanceNonceAccount`), and must update them per slot rather than once.

use crate::from_shared_data;
use solana_account::{AccountSharedData, WritableAccount};
use solana_clock::Clock;
use solana_epoch_schedule::EpochSchedule;
use solana_pubkey::Pubkey;
use solana_rent::Rent;
use state_store::{StateStore, StoreError};

/// The sysvars installed by [`install`].
pub const INSTALLED: usize = 3;

fn write(store: &StateStore, id: Pubkey, bytes: Vec<u8>, slot: u64) -> Result<(), StoreError> {
    let mut account = AccountSharedData::default();
    account.set_owner(solana_sdk_ids::sysvar::id());
    // Sysvars are rent-exempt on mainnet. The value does not affect execution
    // of a transfer, but a zero-lamport account is a dead account and the store
    // deletes it on flush, so it must not be zero.
    account.set_lamports(1);
    account.set_data_from_slice(&bytes);
    store.put(from_shared_data(&id, &account, slot))
}

/// Write `Clock`, `Rent` and `EpochSchedule` into the store.
///
/// `Rent` and `EpochSchedule` are mainnet defaults. `Clock` is positioned at
/// the given slot and epoch.
pub fn install(
    store: &StateStore,
    slot: u64,
    epoch: u64,
    unix_timestamp: i64,
) -> Result<(), StoreError> {
    let clock = Clock {
        slot,
        epoch_start_timestamp: unix_timestamp,
        epoch,
        leader_schedule_epoch: epoch,
        unix_timestamp,
    };
    // These are plain structs of integers; bincode cannot fail on them. The
    // expect is the honest encoding of that -- a silent fallback would hide a
    // real upstream change to a sysvar layout.
    let encode = |what: &str, v: &dyn erased::Encode| -> Vec<u8> {
        v.encode()
            .unwrap_or_else(|e| panic!("the {what} sysvar is not serializable: {e}"))
    };

    write(
        store,
        solana_sdk_ids::sysvar::clock::id(),
        encode("clock", &clock),
        slot,
    )?;
    write(
        store,
        solana_sdk_ids::sysvar::rent::id(),
        encode("rent", &Rent::default()),
        slot,
    )?;
    write(
        store,
        solana_sdk_ids::sysvar::epoch_schedule::id(),
        encode("epoch schedule", &EpochSchedule::default()),
        slot,
    )?;
    Ok(())
}

/// A one-method trait so `install` can report *which* sysvar failed to encode
/// instead of a bare bincode error.
mod erased {
    pub trait Encode {
        fn encode(&self) -> Result<Vec<u8>, bincode::Error>;
    }
    impl<T: serde::Serialize> Encode for T {
        fn encode(&self) -> Result<Vec<u8>, bincode::Error> {
            bincode::serialize(self)
        }
    }
}

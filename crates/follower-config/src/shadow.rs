//! The `shadow` section: settings for the `shadow-store` Geyser plugin.
//!
//! The shadow store runs alongside Agave's own `accounts-db`, is fed by the
//! same account notifications, and checks its accounts lattice hash against
//! the one the validator records. It changes nothing about how the validator
//! behaves, which is the point: it is how the new storage layer earns trust
//! before anything depends on it.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

fn default_store_path() -> PathBuf {
    PathBuf::from("/data/solana/shadow-store")
}
fn default_active_accounts() -> usize {
    // A development cluster is tiny; mainnet would want tens of millions. The
    // RAM tier only has to hold what is written between flushes plus what is
    // read back, not the whole state.
    1 << 20
}
fn default_record_capacity() -> usize {
    1 << 21
}
fn default_true() -> bool {
    true
}
fn default_report_every_slots() -> u64 {
    100
}
fn default_evict_above_percent() -> u8 {
    // A percentage of `active_accounts`, which is what the colored index was
    // sized for: it targets 50% load, and inserts start failing somewhere
    // above 60%. So the high-water mark has to leave room for a whole slot's
    // writes to land before the next eviction, which is why this is not 90.
    75
}
fn default_evict_down_to_percent() -> u8 {
    // Far enough below the high-water mark that one O(capacity) CLOCK sweep
    // buys many slots, rather than evicting a handful on every flush.
    50
}
fn default_max_buffered_records() -> usize {
    // Writes wait for their slot to root, which lags processing by ~32 slots.
    // Mainnet writes about 1,086 accounts per slot, so the steady state is
    // tens of thousands; this leaves room for competing forks and a stall
    // without letting a never-rooted bank exhaust the validator's memory.
    2_000_000
}
fn default_flush_every_snapshot_accounts() -> usize {
    // The bootstrap streams every account in the snapshot with no slot
    // boundary to flush on, so it has to flush on count instead. At mainnet
    // scale the RAM tier would otherwise be exhausted long before startup
    // finishes.
    200_000
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowConfig {
    /// Where the MDBX store lives. Created if absent.
    #[serde(default = "default_store_path")]
    pub store_path: PathBuf,

    /// RAM tier sizing, passed straight to `StoreConfig`.
    #[serde(default = "default_active_accounts")]
    pub active_accounts: usize,
    #[serde(default = "default_record_capacity")]
    pub record_capacity: usize,

    /// Take account updates at all. Turning this off leaves the plugin loaded
    /// but inert, which is useful for isolating its cost.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Accept the accounts Agave streams while loading a snapshot. This is how
    /// the shadow store is bootstrapped: Agave reads the snapshot with its own
    /// code and hands over every account, so the shadow store needs no
    /// snapshot parser of its own at runtime.
    #[serde(default = "default_true")]
    pub bootstrap_from_snapshot: bool,

    /// Directory holding `snapshot-<slot>-<hash>.tar.*` archives. When set,
    /// the plugin reads the hash out of the archive's **filename** — which
    /// Agave builds from the bank's recorded accounts-lattice-hash checksum —
    /// and compares its own hash against it at the end of startup. That makes
    /// the plugin self-checking instead of merely reporting numbers.
    #[serde(default)]
    pub snapshot_archives_dir: Option<PathBuf>,

    /// Where to write the hash report. Each flush appends one line. Absent
    /// means log only.
    #[serde(default)]
    pub report_path: Option<PathBuf>,

    /// Log a progress line every this many rooted slots.
    #[serde(default = "default_report_every_slots")]
    pub report_every_slots: u64,

    /// Start evicting once this percentage of `active_accounts` is resident.
    ///
    /// Measured against `active_accounts` rather than `record_capacity`
    /// because that is what the index was built for; the slab is larger on
    /// purpose, to hold retired records until they are reclaimed.
    ///
    /// Without eviction the RAM tier holds every distinct account ever
    /// written, so a run ends once `record_capacity` is reached. Set to 100 to
    /// disable, which is only sensible for a short run on a small cluster.
    #[serde(default = "default_evict_above_percent")]
    pub evict_above_percent: u8,

    /// Evict down to this percentage of `active_accounts`.
    #[serde(default = "default_evict_down_to_percent")]
    pub evict_down_to_percent: u8,

    /// Most records that may wait for their slot to root before the plugin
    /// gives up and declares itself untrustworthy.
    #[serde(default = "default_max_buffered_records")]
    pub max_buffered_records: usize,

    /// Flush this many accounts into the store during snapshot restore.
    #[serde(default = "default_flush_every_snapshot_accounts")]
    pub flush_every_snapshot_accounts: usize,

    /// Stop the validator if the hash disagrees with the validator's own.
    ///
    /// Off by default: a shadow store exists to *observe*, and taking a node
    /// down because the experimental storage layer disagreed would be the
    /// wrong trade. Turn it on when the shadow store is the thing under test.
    #[serde(default)]
    pub abort_on_mismatch: bool,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        Self {
            store_path: default_store_path(),
            active_accounts: default_active_accounts(),
            record_capacity: default_record_capacity(),
            enabled: default_true(),
            bootstrap_from_snapshot: default_true(),
            snapshot_archives_dir: None,
            report_path: None,
            report_every_slots: default_report_every_slots(),
            evict_above_percent: default_evict_above_percent(),
            evict_down_to_percent: default_evict_down_to_percent(),
            max_buffered_records: default_max_buffered_records(),
            flush_every_snapshot_accounts: default_flush_every_snapshot_accounts(),
            abort_on_mismatch: false,
        }
    }
}

impl ShadowConfig {
    /// `record_capacity` must leave room for the index's active set, the same
    /// rule `StoreConfig` enforces — checked here so a bad config fails at
    /// load rather than at the first write.
    pub fn validate(&self) -> Result<(), String> {
        if self.record_capacity < self.active_accounts {
            return Err(format!(
                "shadow.record_capacity ({}) must be at least \
                 shadow.active_accounts ({})",
                self.record_capacity, self.active_accounts
            ));
        }
        if self.evict_above_percent == 0 || self.evict_above_percent > 100 {
            return Err(format!(
                "shadow.evict_above_percent must be 1..=100, got {}",
                self.evict_above_percent
            ));
        }
        if self.evict_down_to_percent >= self.evict_above_percent {
            return Err(format!(
                "shadow.evict_down_to_percent ({}) must be below                  shadow.evict_above_percent ({})",
                self.evict_down_to_percent, self.evict_above_percent
            ));
        }
        if self.max_buffered_records == 0 {
            return Err("shadow.max_buffered_records must not be zero".to_string());
        }
        if self.flush_every_snapshot_accounts == 0 {
            return Err("shadow.flush_every_snapshot_accounts must not be zero".to_string());
        }
        Ok(())
    }
}

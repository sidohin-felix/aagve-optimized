//! The `churn` section: settings for `scripts/measure_account_churn.py` and
//! `scripts/make_fixtures.py`.
//!
//! Typed here as well as read by the scripts, so the document validates as a
//! whole whichever tool loads it.

use crate::ConfigError;
use serde::{Deserialize, Serialize};

fn default_rpc() -> String {
    "https://api.mainnet-beta.solana.com".to_string()
}
fn default_blocks() -> u64 {
    150
}
fn default_out() -> String {
    "measurements/churn-mainnet.json".to_string()
}
fn default_sample_sizes() -> u64 {
    400
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChurnConfig {
    #[serde(default = "default_rpc")]
    pub rpc: String,

    /// Consecutive slots to measure.
    #[serde(default = "default_blocks")]
    pub blocks: u64,

    /// Slot to start from. `null` means a recent finalized slot.
    #[serde(default)]
    pub slot: Option<u64>,

    /// Where to write the measurement.
    #[serde(default = "default_out")]
    pub out: String,

    /// How many touched accounts to size via `getMultipleAccounts`. 0 skips it.
    #[serde(default = "default_sample_sizes")]
    pub sample_sizes: u64,

    /// Blocks to scan when generating test fixtures.
    #[serde(default)]
    pub fixture_blocks: Option<u64>,
}

impl Default for ChurnConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("churn defaults are valid")
    }
}

impl ChurnConfig {
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.rpc.is_empty() {
            return Err(ConfigError::Invalid("churn.rpc must not be empty".into()));
        }
        if self.blocks == 0 {
            return Err(ConfigError::Invalid("churn.blocks must be > 0".into()));
        }
        Ok(())
    }
}

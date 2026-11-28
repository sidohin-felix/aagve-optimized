//! The `mdbx_bench` section.

use crate::ConfigError;
use serde::{Deserialize, Serialize};

fn default_accounts() -> u64 {
    1_000_000
}
/// The measured number of distinct accounts in a 150-slot window on mainnet.
/// See `docs/colored-pointers-measurements.md`.
fn default_flush_batch() -> u64 {
    50_235
}
fn default_page_size() -> usize {
    4096
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MdbxBenchConfig {
    /// Accounts to bulk load.
    #[serde(default = "default_accounts")]
    pub accounts: u64,

    /// Distinct accounts to update in the measured flush. The default is one
    /// flush interval's worth, measured on mainnet.
    #[serde(default = "default_flush_batch")]
    pub flush_batch: u64,

    /// Fixed value size in bytes. Takes precedence over `sizes_from`.
    #[serde(default)]
    pub value_bytes: Option<usize>,

    /// Take the value-size distribution from a churn measurement's
    /// `account_sizes.histogram`.
    #[serde(default)]
    pub sizes_from: Option<String>,

    /// MDBX page size. Larger pages raise write amplification for random keys.
    #[serde(default = "default_page_size")]
    pub page_size: usize,

    /// Where to put the database. `null` uses a temporary directory.
    #[serde(default)]
    pub dir: Option<String>,

    /// Keep the database afterwards instead of deleting it.
    #[serde(default)]
    pub keep: bool,
}

impl Default for MdbxBenchConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("mdbx_bench defaults are valid")
    }
}

impl MdbxBenchConfig {
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.accounts == 0 {
            return Err(ConfigError::Invalid(
                "mdbx_bench.accounts must be > 0".into(),
            ));
        }
        if !self.page_size.is_power_of_two() {
            return Err(ConfigError::Invalid(format!(
                "mdbx_bench.page_size must be a power of two, got {}",
                self.page_size
            )));
        }
        if self.value_bytes.is_some() && self.sizes_from.is_some() {
            return Err(ConfigError::Invalid(
                "set mdbx_bench.value_bytes or mdbx_bench.sizes_from, not both".into(),
            ));
        }
        Ok(())
    }
}

//! Plugin configuration, read from the JSON file named by
//! `--geyser-plugin-config`.

use crate::extract::{ExtractOptions, MintFilter};
use serde::{Deserialize, Serialize};

/// Payload codec.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    /// MessagePack via `rmp-serde`, named fields. The default: compact, and
    /// every language has a reader.
    #[default]
    Msgpack,
    /// JSON. Larger and slower, but readable with `zmq` plus `jq` while
    /// debugging.
    Json,
}

fn default_endpoint() -> String {
    "tcp://127.0.0.1:5556".to_string()
}
fn default_queue_capacity() -> usize {
    65_536
}
fn default_sndhwm() -> i32 {
    100_000
}
fn default_max_pending_banks() -> usize {
    512
}
fn default_max_pending_messages_per_bank() -> usize {
    200_000
}
fn default_true() -> bool {
    true
}

/// The on-disk config. Unknown fields are rejected so a typo in a flag is a
/// startup error rather than a silently ignored setting.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Path to this plugin's shared library. Read by the validator, not by the
    /// plugin, but it must be accepted here because the validator passes the
    /// same file to us.
    pub libpath: String,

    /// ZMQ PUB bind address, e.g. `tcp://0.0.0.0:5556` or
    /// `ipc:///var/run/solana/xfer.sock`.
    #[serde(default = "default_endpoint")]
    pub endpoint: String,

    #[serde(default)]
    pub wire_format: WireFormat,

    /// Mints to publish. Empty means every mint.
    #[serde(default)]
    pub mints: Vec<String>,

    /// Publish native SOL movements on `xfer/sol/`. Off by default: almost
    /// every transaction moves lamports, so this multiplies the stream.
    #[serde(default)]
    pub publish_sol: bool,

    /// Publish failed transactions. Token balances are unchanged on failure,
    /// so these only ever carry a fee.
    #[serde(default)]
    pub publish_failed: bool,

    /// Decode instructions into from/to pairs in addition to balance legs.
    #[serde(default = "default_true")]
    pub decode_instructions: bool,

    #[serde(default = "default_true")]
    pub collect_memos: bool,

    /// Suppress the fee payer's SOL leg when the fee is its only change.
    #[serde(default = "default_true")]
    pub skip_fee_only_sol: bool,

    /// Publish as soon as a bank finishes replay instead of waiting for
    /// finalization. Clients then see slots that may be abandoned and must
    /// handle rollback themselves; messages carry the `UNCONFIRMED` flag.
    #[serde(default)]
    pub publish_unconfirmed: bool,

    /// Capacity of the queue between the validator callback and the sender
    /// thread. Full means messages are dropped, counted, and reported in the
    /// slot marker — the callback never blocks replay.
    #[serde(default = "default_queue_capacity")]
    pub queue_capacity: usize,

    /// `ZMQ_SNDHWM` on the PUB socket. PUB drops when this is reached.
    #[serde(default = "default_sndhwm")]
    pub sndhwm: i32,

    /// Give up on a bank once this many are buffered unfinalized. A healthy
    /// node holds a handful; a large number means finalization notifications
    /// stopped arriving.
    #[serde(default = "default_max_pending_banks")]
    pub max_pending_banks: usize,

    /// Cap on buffered messages for a single bank, to bound memory if one
    /// slot is pathological.
    #[serde(default = "default_max_pending_messages_per_bank")]
    pub max_pending_messages_per_bank: usize,

    /// Log a one-line counter summary every N slots. 0 disables it.
    #[serde(default)]
    pub stats_every_slots: u64,
}

impl Config {
    pub fn from_file(path: &str) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|e| ConfigError::Read {
            path: path.to_string(),
            source: e,
        })?;
        let cfg: Config = serde_json::from_str(&text).map_err(|e| ConfigError::Parse {
            path: path.to_string(),
            source: e,
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.endpoint.is_empty() {
            return Err(ConfigError::Invalid("endpoint must not be empty".into()));
        }
        if self.queue_capacity == 0 {
            return Err(ConfigError::Invalid("queue_capacity must be > 0".into()));
        }
        if self.max_pending_banks == 0 {
            return Err(ConfigError::Invalid("max_pending_banks must be > 0".into()));
        }
        for mint in &self.mints {
            // Catch a mistyped mint at startup rather than silently matching
            // nothing for the life of the process.
            match bs58::decode(mint).into_vec() {
                Ok(bytes) if bytes.len() == 32 => {}
                _ => {
                    return Err(ConfigError::Invalid(format!(
                        "mint {mint:?} is not a base58 32-byte pubkey"
                    )))
                }
            }
        }
        Ok(())
    }

    pub fn extract_options(&self) -> ExtractOptions {
        ExtractOptions {
            mints: if self.mints.is_empty() {
                MintFilter::All
            } else {
                MintFilter::Only(self.mints.clone())
            },
            publish_sol: self.publish_sol,
            publish_failed: self.publish_failed,
            decode_instructions: self.decode_instructions,
            collect_memos: self.collect_memos,
            skip_fee_only_sol: self.skip_fee_only_sol,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read plugin config {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("cannot parse plugin config {path}: {source}")]
    Parse {
        path: String,
        source: serde_json::Error,
    },
    #[error("invalid plugin config: {0}")]
    Invalid(String),
}

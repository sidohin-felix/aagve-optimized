//! The `validator` section: the Tier 1 `agave-validator` invocation, as data.
//!
//! Every flag the follower needs is a field here, and [`ValidatorConfig::to_args`]
//! turns them back into an argument list. The point is that the flags stop
//! being a hand-maintained string in a shell script: they can be validated,
//! tested, and changed in the same file as everything else.
//!
//! Flags were checked against anza-xyz/agave at `27e36ed`. Two traps are
//! encoded here rather than left as comments:
//!
//! * `--limit-ledger-size` was renamed `--limit-blockstore-size`; the old name
//!   survives as a legacy alias with a different minimum, so only the current
//!   one is emitted.
//! * With `--no-incremental-snapshots`, Agave *ignores*
//!   `--full-snapshot-interval-slots` and reads the full-snapshot interval
//!   from `--snapshot-interval-slots`. Only the latter is exposed, so the trap
//!   cannot be fallen into.

use crate::{check_pubkey, ConfigError};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Values Agave accepts for `--accounts-index-limit`. It is an enumerated set,
/// not a byte size.
pub const ACCOUNTS_INDEX_LIMITS: &[&str] = &[
    "minimal",
    "25GB",
    "50GB",
    "100GB",
    "200GB",
    "400GB",
    "800GB",
    "unlimited",
];

fn default_binary() -> String {
    "agave-validator".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValidatorConfig {
    /// The executable to run.
    #[serde(default = "default_binary")]
    pub binary: String,

    pub identity: Option<String>,
    pub ledger: Option<String>,
    pub accounts: Option<String>,
    pub snapshots: Option<String>,
    pub log: Option<String>,

    /// Never vote. On stock Agave this only clears the vote keypairs; every
    /// service is still constructed. Dropping those is what `follower` does,
    /// and that needs the patch series in `patches/tier2-follower`.
    #[serde(default = "default_true")]
    pub no_voting: bool,

    /// Bind RPC to loopback and publish nothing. The plugin, not RPC, is the
    /// interface.
    #[serde(default = "default_true")]
    pub private_rpc: bool,

    pub rpc_bind_address: Option<String>,
    pub rpc_port: Option<u16>,

    /// Spill the accounts index to disk above this threshold instead of
    /// keeping all of it in RAM, which is the default.
    pub accounts_index_limit: Option<String>,

    /// Write cache before flushing more aggressively. Agave's default is 15GB.
    pub accounts_db_write_cache_limit: Option<String>,

    /// Keep one full snapshot and no incrementals, so a restart does not need
    /// a download.
    #[serde(default = "default_true")]
    pub no_incremental_snapshots: bool,

    /// Full-snapshot interval, in slots. Named `snapshot_interval_slots`
    /// because that is the flag Agave reads when incrementals are disabled.
    pub snapshot_interval_slots: Option<u64>,
    pub maximum_full_snapshots_to_retain: Option<u32>,

    /// Blockstore retention, in shreds. Also the re-emit window: to republish
    /// a transfer you roll back to an older snapshot and replay forward.
    pub limit_blockstore_size: Option<u64>,

    /// Cap program log capture. The plugin does not read logs.
    pub log_messages_bytes_limit: Option<u64>,

    pub replay_transactions_threads: Option<usize>,
    pub tpu_sigverify_threads: Option<usize>,

    /// Restrict gossip to these staked identities. Cuts work, but makes the
    /// node depend on them staying reachable. Empty means gossip with all.
    #[serde(default)]
    pub gossip_validators: Vec<String>,

    /// `--follower`: skip constructing the TPU. Needs the patch series in
    /// `patches/tier2-follower`; stock Agave will reject it.
    #[serde(default)]
    pub follower: bool,

    /// `--follower-no-serve-repair`: also stop answering repair requests.
    #[serde(default)]
    pub follower_no_serve_repair: bool,

    /// Anything not modelled above, passed through verbatim. An escape hatch,
    /// so the config never blocks a flag this struct has not caught up with.
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Default for ValidatorConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("validator defaults are valid")
    }
}

impl ValidatorConfig {
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if let Some(limit) = &self.accounts_index_limit {
            if !ACCOUNTS_INDEX_LIMITS.contains(&limit.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "validator.accounts_index_limit must be one of {:?}, got {limit:?}",
                    ACCOUNTS_INDEX_LIMITS
                )));
            }
        }
        for id in &self.gossip_validators {
            check_pubkey("validator.gossip_validators entry", id)?;
        }
        if self.follower_no_serve_repair && !self.follower {
            return Err(ConfigError::Invalid(
                "validator.follower_no_serve_repair requires validator.follower".into(),
            ));
        }
        if self.binary.is_empty() {
            return Err(ConfigError::Invalid(
                "validator.binary must not be empty".into(),
            ));
        }
        Ok(())
    }

    /// The argument list, excluding the program name.
    ///
    /// `config_path` is the document this section came from; it becomes
    /// `--geyser-plugin-config`, so the path is never written down twice.
    pub fn to_args(&self, config_path: &Path) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();

        let mut opt = |flag: &str, value: Option<String>| {
            if let Some(v) = value {
                args.push(flag.to_string());
                args.push(v);
            }
        };
        opt("--identity", self.identity.clone());
        opt("--ledger", self.ledger.clone());
        opt("--accounts", self.accounts.clone());
        opt("--snapshots", self.snapshots.clone());
        opt("--log", self.log.clone());
        opt("--rpc-bind-address", self.rpc_bind_address.clone());
        opt("--rpc-port", self.rpc_port.map(|v| v.to_string()));
        opt("--accounts-index-limit", self.accounts_index_limit.clone());
        opt(
            "--accounts-db-write-cache-limit",
            self.accounts_db_write_cache_limit.clone(),
        );
        opt(
            "--snapshot-interval-slots",
            self.snapshot_interval_slots.map(|v| v.to_string()),
        );
        opt(
            "--maximum-full-snapshots-to-retain",
            self.maximum_full_snapshots_to_retain.map(|v| v.to_string()),
        );
        opt(
            "--limit-blockstore-size",
            self.limit_blockstore_size.map(|v| v.to_string()),
        );
        opt(
            "--log-messages-bytes-limit",
            self.log_messages_bytes_limit.map(|v| v.to_string()),
        );
        opt(
            "--replay-transactions-threads",
            self.replay_transactions_threads.map(|v| v.to_string()),
        );
        opt(
            "--tpu-sigverify-threads",
            self.tpu_sigverify_threads.map(|v| v.to_string()),
        );

        // The plugin config is this very file.
        args.push("--geyser-plugin-config".to_string());
        args.push(config_path.display().to_string());

        for flag in [
            (self.no_voting, "--no-voting"),
            (self.private_rpc, "--private-rpc"),
            (self.no_incremental_snapshots, "--no-incremental-snapshots"),
            (self.follower, "--follower"),
            (self.follower_no_serve_repair, "--follower-no-serve-repair"),
        ]
        .into_iter()
        .filter_map(|(on, flag)| on.then_some(flag))
        {
            args.push(flag.to_string());
        }

        for id in &self.gossip_validators {
            args.push("--gossip-validator".to_string());
            args.push(id.clone());
        }

        args.extend(self.extra_args.iter().cloned());
        args
    }
}

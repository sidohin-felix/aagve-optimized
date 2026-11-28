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

    /// Gossip entrypoints to join the cluster through. **Without at least one
    /// of these the node cannot find mainnet**, so a real config always sets
    /// them; they are left empty by default only because a local test cluster
    /// legitimately has none.
    #[serde(default)]
    pub entrypoints: Vec<String>,

    /// Refuse to start against the wrong cluster. Mainnet's is
    /// `5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d`.
    pub expected_genesis_hash: Option<String>,

    /// Identities to trust for the genesis and snapshot download, and for
    /// gossip sanity. With `only_known_rpc` this is what stops the node
    /// bootstrapping its entire state from a stranger.
    #[serde(default)]
    pub known_validators: Vec<String>,

    /// Only fetch the genesis block and snapshots from `known_validators`.
    #[serde(default)]
    pub only_known_rpc: bool,

    /// e.g. `8000-8020`. Agave needs a contiguous range it can bind.
    pub dynamic_port_range: Option<String>,

    /// e.g. `skip_any_corrupted_record`, which lets the node recover from an
    /// unclean shutdown instead of refusing to open the blockstore.
    pub wal_recovery_mode: Option<String>,

    /// Pass `--no-xdp`. **On by default here**, which is the opposite of
    /// Agave's own default.
    ///
    /// Agave 5.0 enables XDP transmit by default, and that demands
    /// `CAP_NET_ADMIN` and `CAP_NET_RAW` — without them the validator refuses
    /// to start at all. A follower never transmits a transaction, so XDP
    /// buys it nothing and the capabilities are pure privilege it should not
    /// hold.
    #[serde(default = "default_true")]
    pub no_xdp: bool,

    /// Pass `--no-port-check`, skipping the inbound UDP reachability probe.
    ///
    /// Needed behind a firewall that does not forward the dynamic port range.
    /// Be clear about the cost: without inbound UDP the node receives no
    /// Turbine shreds and must repair every block, which is slow and makes it
    /// a poor peer. Use it to observe startup, not to run a real follower.
    #[serde(default)]
    pub no_port_check: bool,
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
        for id in &self.known_validators {
            check_pubkey("validator.known_validators entry", id)?;
        }
        if let Some(hash) = &self.expected_genesis_hash {
            check_pubkey("validator.expected_genesis_hash", hash)?;
        }
        for entrypoint in &self.entrypoints {
            // Agave validates these with `is_host_port`; catch the obvious
            // mistake of omitting the port, which otherwise fails at startup
            // with a less specific message.
            let port_ok = entrypoint
                .rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
            if !port_ok {
                return Err(ConfigError::Invalid(format!(
                    "validator.entrypoints entry {entrypoint:?} must be host:port"
                )));
            }
        }
        if self.only_known_rpc && self.known_validators.is_empty() {
            return Err(ConfigError::Invalid(
                "validator.only_known_rpc requires validator.known_validators; otherwise there                  is nobody to fetch genesis and snapshots from"
                    .into(),
            ));
        }
        if self.follower_no_serve_repair && !self.follower {
            return Err(ConfigError::Invalid(
                "validator.follower_no_serve_repair requires validator.follower".into(),
            ));
        }
        // Agave's minimum, which is *not* the same as the minimum the legacy
        // --limit-ledger-size flag accepted. Converting the design note's
        // 50_000_000 across to the renamed flag produced a value Agave rejects
        // at startup.
        const MIN_BLOCKSTORE_SHREDS: u64 = 100_000_000;
        if let Some(limit) = self.limit_blockstore_size {
            if limit < MIN_BLOCKSTORE_SHREDS {
                return Err(ConfigError::Invalid(format!(
                    "validator.limit_blockstore_size must be at least \
                     {MIN_BLOCKSTORE_SHREDS} shreds, got {limit}"
                )));
            }
        }
        // Agave wants a contiguous range of at least 27 ports.
        const MIN_PORTS: u32 = 27;
        if let Some(range) = &self.dynamic_port_range {
            let parsed = range
                .split_once('-')
                .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)));
            match parsed {
                Some((lo, hi)) if hi > lo && hi - lo + 1 >= MIN_PORTS => {}
                Some((lo, hi)) if hi >= lo => {
                    return Err(ConfigError::Invalid(format!(
                        "validator.dynamic_port_range {range:?} spans {} ports; Agave needs at \
                         least {MIN_PORTS}",
                        hi - lo + 1
                    )))
                }
                _ => {
                    return Err(ConfigError::Invalid(format!(
                        "validator.dynamic_port_range {range:?} must be MIN-MAX"
                    )))
                }
            }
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
        opt(
            "--expected-genesis-hash",
            self.expected_genesis_hash.clone(),
        );
        opt("--dynamic-port-range", self.dynamic_port_range.clone());
        opt("--wal-recovery-mode", self.wal_recovery_mode.clone());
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
            (self.no_xdp, "--no-xdp"),
            (self.no_port_check, "--no-port-check"),
            (self.no_voting, "--no-voting"),
            (self.private_rpc, "--private-rpc"),
            (self.only_known_rpc, "--only-known-rpc"),
            (self.no_incremental_snapshots, "--no-incremental-snapshots"),
            (self.follower, "--follower"),
            (self.follower_no_serve_repair, "--follower-no-serve-repair"),
        ]
        .into_iter()
        .filter_map(|(on, flag)| on.then_some(flag))
        {
            args.push(flag.to_string());
        }

        // Repeated flags.
        for entrypoint in &self.entrypoints {
            args.push("--entrypoint".to_string());
            args.push(entrypoint.clone());
        }
        for id in &self.known_validators {
            args.push("--known-validator".to_string());
            args.push(id.clone());
        }
        for id in &self.gossip_validators {
            args.push("--gossip-validator".to_string());
            args.push(id.clone());
        }

        args.extend(self.extra_args.iter().cloned());
        args
    }
}

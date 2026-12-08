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

    /// `--no-snapshot-fetch`: load the snapshot that is already on disk and
    /// never look for a newer one on the network.
    ///
    /// **Required with the store's authoritative mode**, and this was found the
    /// hard way. On the first authoritative start the node had a store
    /// bootstrapped to slot 475287653 and immediately began downloading a
    /// snapshot for slot 475387677 -- 100,024 slots newer. Authoritative mode
    /// answers Agave's index generation from the store, so the bank would have
    /// been reconstructed at one slot against accounts from another: a
    /// guaranteed verification failure, after 126 GB of download.
    ///
    /// The store's checkpoint decides which snapshot the node may boot from.
    /// Fetching is how that decision gets taken away.
    #[serde(default)]
    pub no_snapshot_fetch: bool,

    /// `--no-snapshots`: disable **all** snapshot generation.
    ///
    /// Required in the store's authoritative mode, where there is no other
    /// honest setting: taking a snapshot reads accounts out of the append-vecs,
    /// and in that mode no append-vec holds current state. The node would
    /// either fail or write a snapshot of nothing, on every interval.
    ///
    /// Agave declares this flag `conflicts_with_all` of
    /// `no_incremental_snapshots`, `snapshot_interval_slots` and
    /// `full_snapshot_interval_slots`, so setting it alongside any of them
    /// makes clap reject the whole command line. That is checked here instead,
    /// where the error can say which field to remove.
    ///
    /// Note what it costs: with generation off, a restart has no local
    /// snapshot to rebuild a bank from, so it falls back to whatever snapshot
    /// is still on disk and replays forward from there.
    #[serde(default)]
    pub no_snapshots: bool,

    /// Write bank snapshots only when asked for over the admin socket, never
    /// on an interval, and no archives at all.
    ///
    /// This is what an authoritative node needs instead of `no_snapshots`.
    /// `no_snapshots` leaves Agave in `SnapshotUsage::LoadOnly`, which gates
    /// *every* snapshot, an explicitly requested one included -- so the store
    /// advances on each flush while the bank's capitalization, lattice hash
    /// and blockhash queue stay at the slot the node started from. From the
    /// first flush onwards the two describe different moments and the node
    /// cannot be restarted: Agave refuses with a bare "capitalization
    /// mismatch". Seen with a store at slot 475287705 and the only archive at
    /// 475287653, recoverable then only by a 74-minute rebuild.
    ///
    /// This keeps the generation path open without putting any snapshot work
    /// on a timer, so `agave-validator fastboot-snapshot` can produce a bank
    /// to restart from. Archive generation stays off, which is the point:
    /// archives need storage files and an authoritative node writes none.
    #[serde(default)]
    pub snapshots_on_request_only: bool,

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
    ///
    /// This used to be refused alongside `rpc_port`, because the RPC service
    /// asked for the node's own TPU QUIC address and `--follower` calls
    /// `node.info.remove_tpu()`. Patch `0013` gives that lookup a fallback, so
    /// the pair is allowed again -- a follower can serve read RPC and forward
    /// transactions to leaders, because forwarding is outbound and needs no
    /// TPU of its own. The guard is gone rather than relaxed: there is no
    /// longer anything to guard against.
    #[serde(default)]
    pub follower: bool,

    /// `--follower-no-serve-repair`: also stop answering repair requests.
    #[serde(default)]
    pub follower_no_serve_repair: bool,

    /// Anything not modelled above, passed through verbatim. An escape hatch,
    /// so the config never blocks a flag this struct has not caught up with.
    ///
    /// Because it is verbatim, it is also the one place where a flag a field
    /// above already emits can be written a second time. Agave's clap setup
    /// rejects some repeats and silently takes the last value for others, so
    /// [`ValidatorConfig::duplicate_flags`] checks for it rather than leaving
    /// it to be noticed by eye.
    #[serde(default)]
    pub extra_args: Vec<String>,
}

/// Flags Agave accepts more than once, where a repeat is the intended way to
/// pass a list rather than a mistake.
const REPEATABLE_FLAGS: &[&str] = &[
    "--entrypoint",
    "--known-validator",
    "--gossip-validator",
    "--account-index",
    "--account-index-include-key",
    "--account-index-exclude-key",
    "--accounts",
    "--accountsdb-repl-bind-address",
    "--authorized-voter",
    "--expected-shred-version",
    "--geyser-plugin-config",
    "--hard-fork",
];

impl Default for ValidatorConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("validator defaults are valid")
    }
}

impl ValidatorConfig {
    /// Flags that [`ValidatorConfig::to_args`] would emit more than once,
    /// excluding the ones Agave means to be repeated.
    ///
    /// This exists because of a real mistake: `--private-rpc` was added to
    /// `extra_args` in a config whose `private_rpc` field already emitted it.
    /// Nothing complained, because nothing was looking.
    pub fn duplicate_flags(&self) -> Vec<String> {
        let args = self.to_args(Path::new("."));
        let mut seen: Vec<(&str, usize)> = Vec::new();
        for arg in args.iter().filter(|a| a.starts_with("--")) {
            // `--flag=value` and `--flag value` are the same flag.
            let name = arg.split('=').next().unwrap_or(arg);
            if REPEATABLE_FLAGS.contains(&name) {
                continue;
            }
            match seen.iter_mut().find(|(n, _)| *n == name) {
                Some((_, count)) => *count += 1,
                None => seen.push((name, 1)),
            }
        }
        seen.into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(name, count)| format!("{name} (x{count})"))
            .collect()
    }

    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.no_snapshots {
            // Only `snapshot_interval_slots` is reported as a contradiction,
            // and the asymmetry is deliberate. It is an Option, so `Some`
            // means somebody wrote it in the config -- asking for both is a
            // real conflict worth refusing. `no_incremental_snapshots`
            // DEFAULTS to true, so its being set says nothing about intent;
            // rejecting that would refuse every config that merely turns
            // snapshots off. It is suppressed in `to_args` instead, which is
            // not hiding a contradiction because there was none to hide.
            let mut conflicting = Vec::new();
            if self.snapshot_interval_slots.is_some() {
                conflicting.push("snapshot_interval_slots");
            }
            if !conflicting.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "no_snapshots disables all snapshot generation, and Agave declares \
                     --no-snapshots as conflicting with {}. Remove {} from the config \
                     rather than leaving a setting that cannot take effect.",
                    conflicting
                        .iter()
                        .map(|c| format!("--{}", c.replace('_', "-")))
                        .collect::<Vec<_>>()
                        .join(" and "),
                    conflicting.join(" and "),
                )));
            }
        }
        if self.no_snapshots && self.snapshots_on_request_only {
            return Err(ConfigError::Invalid(
                "no_snapshots and snapshots_on_request_only both turn interval snapshot \
                 generation off and Agave declares them as conflicting, but they differ on \
                 the thing that matters: no_snapshots also refuses a snapshot asked for \
                 explicitly, so a node whose accounts live in an alternative store can never \
                 write a bank to restart from. Keep snapshots_on_request_only for such a \
                 node and drop no_snapshots."
                    .to_string(),
            ));
        }
        if self.snapshots_on_request_only && self.snapshot_interval_slots.is_some() {
            return Err(ConfigError::Invalid(
                "snapshots_on_request_only means no snapshot is written on an interval, so \
                 snapshot_interval_slots cannot take effect. Remove it rather than leaving a \
                 setting that does nothing."
                    .to_string(),
            ));
        }
        let dupes = self.duplicate_flags();
        if !dupes.is_empty() {
            return Err(ConfigError::Invalid(format!(
                "these flags would be passed to agave-validator more than once: {}. \
                 A field above already emits them, so remove them from extra_args.",
                dupes.join(", ")
            )));
        }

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
            self.snapshot_interval_slots
                .filter(|_| !self.no_snapshots && !self.snapshots_on_request_only)
                .map(|v| v.to_string()),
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
            (self.no_snapshot_fetch, "--no-snapshot-fetch"),
            (self.no_snapshots, "--no-snapshots"),
            (
                self.snapshots_on_request_only,
                "--snapshots-on-request-only",
            ),
            (
                self.no_incremental_snapshots
                    && !self.no_snapshots
                    && !self.snapshots_on_request_only,
                "--no-incremental-snapshots",
            ),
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

#[cfg(test)]
mod duplicate_tests {
    use super::*;

    #[test]
    fn a_clean_config_has_no_duplicates() {
        let c = ValidatorConfig::default();
        assert_eq!(c.duplicate_flags(), Vec::<String>::new());
    }

    #[test]
    fn a_flag_repeated_in_extra_args_is_caught() {
        // The actual mistake: private_rpc already emits --private-rpc.
        let mut c = ValidatorConfig {
            private_rpc: true,
            ..ValidatorConfig::default()
        };
        c.extra_args = vec!["--private-rpc".to_string()];
        assert_eq!(c.duplicate_flags(), vec!["--private-rpc (x2)".to_string()]);
        assert!(c.validate().is_err(), "validate should reject it");
    }

    #[test]
    fn the_equals_form_is_the_same_flag() {
        let mut c = ValidatorConfig {
            private_rpc: true,
            ..ValidatorConfig::default()
        };
        c.extra_args = vec!["--private-rpc=true".to_string()];
        assert_eq!(c.duplicate_flags(), vec!["--private-rpc (x2)".to_string()]);
    }

    #[test]
    fn repeatable_flags_are_not_duplicates() {
        // Three entrypoints is how a mainnet config is meant to look.
        let c = ValidatorConfig {
            entrypoints: vec![
                "a:8001".to_string(),
                "b:8001".to_string(),
                "c:8001".to_string(),
            ],
            ..ValidatorConfig::default()
        };
        assert_eq!(c.duplicate_flags(), Vec::<String>::new());
    }

    #[test]
    fn the_shipped_lowmem_config_is_clean() {
        // Reads the file that actually gets deployed, so a flag added there by
        // hand cannot pass review unnoticed.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../dist/config.lowmem.json");
        // This reaches outside the crate, so it only works where `dist/` is a
        // sibling -- true in the repo, false in a detached build tree (the
        // build host keeps the same files under `dist-staging/`). Skip rather
        // than fail there: a missing file means "not this checkout", not "the
        // shipped config is broken". It still runs, and still guards, wherever
        // the repo is -- which is the only place the config can be changed.
        let Ok(raw) = std::fs::read_to_string(path) else {
            eprintln!("skipped: no dist/config.lowmem.json beside this crate ({path})");
            return;
        };
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        let c: ValidatorConfig =
            serde_json::from_value(parsed["validator"].clone()).expect("valid validator section");
        assert_eq!(c.duplicate_flags(), Vec::<String>::new());
        assert!(
            !c.to_args(Path::new(".")).contains(&"--full-rpc-api".to_string()),
            "--full-rpc-api also registers rpc_bank and rpc_full: block and \
             transaction history on a pruned ledger with no Bigtable, and \
             simulateTransaction on a node with no spare replay CPU. NOT, as \
             this message used to say, because of getProgramAccounts -- that \
             method no longer exists in the pinned Agave's RPC at all. See \
             docs/token-account-balance-rpc.md"
        );
        // run.sh execs argv[0] directly and only resolves a `./`-prefixed
        // path against the bundle. The default is the bare name
        // "agave-validator", which is neither -- a config that leaves this
        // field out ships a bundle whose systemd unit dies on
        // "validator binary not found". That is exactly what happened.
        assert!(
            c.binary.starts_with('/') || c.binary.starts_with("./"),
            "binary must be absolute or ./-relative for run.sh to exec it, got {:?}",
            c.binary
        );
    }
}

#[cfg(test)]
mod no_snapshots_tests {
    use super::*;

    #[test]
    fn it_emits_the_flag_and_suppresses_nothing_else_when_alone() {
        let c = ValidatorConfig {
            no_snapshots: true,
            ..ValidatorConfig::default()
        };
        c.validate().expect("valid on its own");
        let args = c.to_args(Path::new("."));
        assert!(args.contains(&"--no-snapshots".to_string()));
        assert!(!args.contains(&"--snapshot-interval-slots".to_string()));
    }

    #[test]
    fn an_explicit_interval_alongside_no_snapshots_is_refused() {
        // Agave's clap declares --no-snapshots conflicts_with_all of these, so
        // the whole command line would be refused at startup. Catching it here
        // means the error can name the field to remove.
        let c = ValidatorConfig {
            no_snapshots: true,
            snapshot_interval_slots: Some(50_000),
            ..ValidatorConfig::default()
        };
        let err = c.validate().expect_err("must be rejected");
        assert!(
            format!("{err}").contains("snapshot_interval_slots"),
            "the error should name the offending field, got: {err}"
        );
    }

    #[test]
    fn the_defaulted_flag_is_suppressed_rather_than_refused() {
        // no_incremental_snapshots defaults to true, so its value says nothing
        // about what anyone asked for. Refusing it would refuse every config
        // that merely turns snapshots off.
        let c = ValidatorConfig {
            no_snapshots: true,
            no_incremental_snapshots: true,
            ..ValidatorConfig::default()
        };
        c.validate().expect("a defaulted flag is not a contradiction");
        let args = c.to_args(Path::new("."));
        assert!(args.contains(&"--no-snapshots".to_string()));
        assert!(
            !args.contains(&"--no-incremental-snapshots".to_string()),
            "it must not be emitted: Agave would reject the pair"
        );
    }

    #[test]
    fn without_it_the_interval_flags_still_work() {
        let c = ValidatorConfig {
            no_snapshots: false,
            no_incremental_snapshots: true,
            snapshot_interval_slots: Some(50_000),
            ..ValidatorConfig::default()
        };
        c.validate().expect("valid");
        let args = c.to_args(Path::new("."));
        assert!(args.contains(&"--no-incremental-snapshots".to_string()));
        assert!(args.contains(&"50000".to_string()));
        assert!(!args.contains(&"--no-snapshots".to_string()));
    }
    #[test]
    fn the_two_snapshot_switches_cannot_both_be_set() {
        let v = ValidatorConfig {
            no_snapshots: true,
            snapshots_on_request_only: true,
            ..ValidatorConfig::default()
        };
        let err = v.validate().expect_err("both set must be refused");
        let msg = format!("{err}");
        assert!(
            msg.contains("snapshots_on_request_only"),
            "the error has to name the one to keep, got: {msg}"
        );
    }

    /// The flag exists so an authoritative node can still write a bank to
    /// restart from, so it has to actually reach the command line -- and it
    /// must not drag along the two flags Agave declares as conflicting with it.
    #[test]
    fn on_request_only_reaches_the_command_line_alone() {
        let v = ValidatorConfig {
            snapshots_on_request_only: true,
            no_incremental_snapshots: true,
            ..ValidatorConfig::default()
        };
        v.validate().expect("valid on its own");
        let args = v.to_args(Path::new("."));
        assert!(
            args.iter().any(|a| a == "--snapshots-on-request-only"),
            "the flag must be emitted: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--no-snapshots"),
            "must not also pass --no-snapshots: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--no-incremental-snapshots"),
            "Agave declares that one as conflicting: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--snapshot-interval-slots"),
            "no interval under on-request-only: {args:?}"
        );
    }

    #[test]
    fn an_interval_alongside_on_request_only_is_refused() {
        let v = ValidatorConfig {
            snapshots_on_request_only: true,
            snapshot_interval_slots: Some(100),
            ..ValidatorConfig::default()
        };
        v.validate().expect_err("an interval that cannot take effect is refused");
    }

}

#[cfg(test)]
mod snapshot_fetch_tests {
    use super::*;

    #[test]
    fn no_snapshot_fetch_reaches_the_command_line() {
        let c = ValidatorConfig {
            no_snapshot_fetch: true,
            ..ValidatorConfig::default()
        };
        assert!(
            c.to_args(Path::new(".")).contains(&"--no-snapshot-fetch".to_string()),
            "the flag must actually be emitted"
        );
    }

    #[test]
    fn the_shipped_blockchain3_config_sets_it() {
        // Authoritative mode fixes which snapshot the node may boot from: the
        // store's checkpoint. Without this flag the first real start began
        // downloading a snapshot 100,024 slots newer than the store, which
        // would have reconstructed the bank at a slot the store knows nothing
        // about. A config with authoritative mode and snapshot fetching is not
        // a slow node, it is a node that cannot start.
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../dist/config.blockchain3.json"
        );
        let Ok(raw) = std::fs::read_to_string(path) else {
            eprintln!("skipped: no dist/config.blockchain3.json beside this crate");
            return;
        };
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        let c: ValidatorConfig =
            serde_json::from_value(parsed["validator"].clone()).expect("valid validator section");
        let args = c.to_args(Path::new("."));
        assert!(
            args.contains(&"--no-snapshot-fetch".to_string()),
            "the authoritative-mode config must pin the node to its local snapshot"
        );
        // Not --no-snapshots: that one leaves Agave in SnapshotUsage::LoadOnly,
        // which refuses even an explicitly requested snapshot, so the store
        // advances on every flush while the bank stays at the slot the node
        // started from and the node becomes unrestartable. The authoritative
        // config has to keep the generation path open without putting any
        // snapshot on a timer.
        assert!(
            args.contains(&"--snapshots-on-request-only".to_string()),
            "an authoritative node needs a bank it can restart from: {args:?}"
        );
        assert!(
            !args.contains(&"--no-snapshots".to_string()),
            "--no-snapshots would make the node unrestartable: {args:?}"
        );
        assert_eq!(c.duplicate_flags(), Vec::<String>::new());
    }
}

#[cfg(test)]
mod follower_rpc_tests {
    use super::*;

    #[test]
    fn follower_mode_may_now_serve_rpc() {
        // It could not, until the RPC service's TPU-address lookup was given a
        // fallback. The failure was not subtle -- "Invalid QUIC socket address
        // for TPU", after a 181 GB storage rebuild, five times -- so the pair
        // being accepted is worth asserting rather than assuming.
        ValidatorConfig {
            follower: true,
            rpc_port: Some(8899),
            private_rpc: true,
            ..ValidatorConfig::default()
        }
        .validate()
        .expect("a follower serving read RPC is the intended shape now");
    }

    #[test]
    fn the_shipped_blockchain3_config_starts_and_serves_rpc() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../dist/config.blockchain3.json"
        );
        let Ok(raw) = std::fs::read_to_string(path) else {
            eprintln!("skipped: no dist/config.blockchain3.json beside this crate");
            return;
        };
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        let c: ValidatorConfig =
            serde_json::from_value(parsed["validator"].clone()).expect("valid section");
        c.validate().expect("the shipped config must start");
        let args = c.to_args(Path::new("."));
        assert!(
            args.contains(&"--rpc-port".to_string()),
            "balances are point lookups and the store can answer them; the \
             config should expose RPC so something can ask"
        );
        assert!(
            args.contains(&"--private-rpc".to_string()),
            "bound to localhost: this is for the operator, not the public"
        );
        assert!(
            args.contains(&"--full-rpc-api".to_string()),
            "getTokenAccountBalance lives in rpc_accounts::AccountsData, which \
             rpc_service.rs registers only behind full_api. Without this flag \
             a caller has to derive the associated token account itself and \
             decode the amount at data offset 64. Note the deliberate \
             difference from dist/config.lowmem.json, which is asserted NOT to \
             carry it -- see docs/token-account-balance-rpc.md"
        );
    }
}

//! Config tests.
//!
//! Every tool in this repo reads one `config.json` and takes no flags, so a
//! bad config must fail loudly at startup rather than quietly do the wrong
//! thing for as long as the node runs.

use follower_config::{validator::ACCOUNTS_INDEX_LIMITS, Document, WireFormat};
use std::path::PathBuf;

const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const WSOL: &str = "So11111111111111111111111111111111111111112";

/// Write a config to a per-test temp file and load it.
fn load(json: &str) -> Result<Document, follower_config::ConfigError> {
    let dir = std::env::temp_dir().join(format!(
        "follower-cfg-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, json).unwrap();
    Document::load(&path)
}

#[test]
fn a_minimal_config_gets_sane_defaults() {
    // libpath is the only required field: Agave needs it to dlopen the plugin.
    let doc = load(r#"{ "libpath": "/opt/solana/lib/libzmq_transfers.so" }"#).expect("parses");

    assert_eq!(
        doc.plugin.endpoint, "tcp://127.0.0.1:5556",
        "loopback by default"
    );
    assert_eq!(doc.plugin.wire_format, WireFormat::Msgpack);
    assert!(doc.plugin.mints.is_empty(), "every mint by default");
    assert!(
        !doc.plugin.publish_sol,
        "SOL off: it would multiply the stream"
    );
    assert!(!doc.plugin.publish_unconfirmed, "finalized only by default");
    assert!(doc.plugin.decode_instructions);
    assert!(doc.plugin.collect_memos);
    assert!(doc.plugin.skip_fee_only_sol);

    // A follower by default: never vote, publish no RPC.
    assert!(doc.validator.no_voting);
    assert!(doc.validator.private_rpc);
    assert!(doc.validator.no_incremental_snapshots);
    assert!(!doc.validator.follower, "the Tier 2 patch is opt-in");
    assert_eq!(doc.validator.binary, "agave-validator");

    assert_eq!(doc.churn.blocks, 150);
    assert_eq!(doc.mdbx_bench.page_size, 4096);
}

#[test]
fn the_subscriber_defaults_to_the_plugins_endpoint_and_codec() {
    // These two have to agree or the subscriber decodes nothing, so rather
    // than repeat them the subscriber inherits them.
    let doc = load(
        r#"{
            "libpath": "x.so",
            "plugin": { "endpoint": "ipc:///tmp/xfer.sock", "wire_format": "json" }
        }"#,
    )
    .expect("parses");
    assert_eq!(doc.subscriber_endpoint(), "ipc:///tmp/xfer.sock");
    assert_eq!(doc.subscriber_wire_format(), WireFormat::Json);

    // And an explicit subscriber setting still wins.
    let doc = load(
        r#"{
            "libpath": "x.so",
            "plugin": { "endpoint": "tcp://0.0.0.0:5556", "wire_format": "json" },
            "subscriber": { "endpoint": "tcp://10.0.0.1:5556", "wire_format": "msgpack" }
        }"#,
    )
    .expect("parses");
    assert_eq!(doc.subscriber_endpoint(), "tcp://10.0.0.1:5556");
    assert_eq!(doc.subscriber_wire_format(), WireFormat::Msgpack);
}

#[test]
fn subscriber_topics_come_from_the_config_not_flags() {
    let doc = load(&format!(
        r#"{{
            "libpath": "x.so",
            "subscriber": {{ "mints": ["{USDC}", "{WSOL}"], "sol": true, "slots": true }}
        }}"#
    ))
    .expect("parses");
    assert_eq!(
        doc.subscriber.topics(),
        vec![
            format!("xfer/spl/{USDC}/"),
            format!("xfer/spl/{WSOL}/"),
            "xfer/sol/".to_string(),
            "slot/".to_string(),
        ]
    );
    assert!(
        !doc.subscriber.tracks_seq(),
        "with a topic filter the publisher's seq legitimately skips numbers"
    );

    // Nothing selected means everything, which is the useful default for a
    // tool whose job is to look at the stream.
    let doc = load(r#"{ "libpath": "x.so" }"#).expect("parses");
    assert_eq!(doc.subscriber.topics(), vec![String::new()]);
    assert!(doc.subscriber.tracks_seq(), "and then a gap is a real gap");
}

#[test]
fn a_typo_in_a_field_name_is_an_error() {
    let err = load(r#"{ "libpath": "x.so", "plugin": { "publish_sol_": true } }"#)
        .expect_err("must reject");
    assert!(
        err.to_string().contains("publish_sol_"),
        "the error should name the offending field: {err}"
    );
}

#[test]
fn a_typo_in_a_section_name_is_an_error() {
    // Worth catching separately: a mistyped section silently takes every
    // default, which looks like the tool ignoring the whole config.
    let err = load(r#"{ "libpath": "x.so", "plugn": {} }"#).expect_err("must reject");
    assert!(
        err.to_string().contains("plugn"),
        "the error should name the offending section: {err}"
    );
}

#[test]
fn a_mistyped_mint_is_an_error_in_either_section() {
    for json in [
        r#"{ "libpath": "x.so", "plugin": { "mints": ["not-a-pubkey"] } }"#,
        r#"{ "libpath": "x.so", "subscriber": { "mints": ["not-a-pubkey"] } }"#,
        r#"{ "libpath": "x.so", "plugin": { "mints": ["abc"] } }"#,
    ] {
        let err = load(json).expect_err("must reject");
        assert!(
            err.to_string().contains("base58"),
            "should explain what a mint must look like: {err}"
        );
    }
}

#[test]
fn an_impossible_limit_is_an_error() {
    for json in [
        r#"{ "libpath": "x.so", "plugin": { "queue_capacity": 0 } }"#,
        r#"{ "libpath": "x.so", "plugin": { "max_pending_banks": 0 } }"#,
        r#"{ "libpath": "x.so", "plugin": { "endpoint": "" } }"#,
        r#"{ "libpath": "", "plugin": {} }"#,
        r#"{ "libpath": "x.so", "churn": { "blocks": 0 } }"#,
        r#"{ "libpath": "x.so", "mdbx_bench": { "accounts": 0 } }"#,
        r#"{ "libpath": "x.so", "mdbx_bench": { "page_size": 5000 } }"#,
        r#"{ "libpath": "x.so", "validator": { "binary": "" } }"#,
    ] {
        assert!(load(json).is_err(), "should reject {json}");
    }
}

#[test]
fn only_the_values_agave_accepts_are_allowed_for_the_index_limit() {
    // Agave takes an enumerated set here, not a byte size, so a plausible
    // value like "32GB" would be rejected by clap at startup. Catch it here
    // instead, where the error can say what is allowed.
    let err = load(r#"{ "libpath": "x.so", "validator": { "accounts_index_limit": "32GB" } }"#)
        .expect_err("must reject");
    assert!(
        err.to_string().contains("25GB"),
        "should list the allowed values: {err}"
    );

    for ok in ACCOUNTS_INDEX_LIMITS {
        let json = format!(
            r#"{{ "libpath": "x.so", "validator": {{ "accounts_index_limit": "{ok}" }} }}"#
        );
        assert!(load(&json).is_ok(), "{ok} should be accepted");
    }
}

#[test]
fn no_serve_repair_requires_follower_mode() {
    // --follower-no-serve-repair is declared with clap's .requires("follower"),
    // so this would fail at startup anyway; failing here says why.
    let err = load(r#"{ "libpath": "x.so", "validator": { "follower_no_serve_repair": true } }"#)
        .expect_err("must reject");
    assert!(err.to_string().contains("follower"), "{err}");

    assert!(load(
        r#"{ "libpath": "x.so",
             "validator": { "follower": true, "follower_no_serve_repair": true } }"#
    )
    .is_ok());
}

#[test]
fn a_missing_file_is_a_clear_error() {
    let err = Document::load("/nonexistent/config.json").expect_err("must fail");
    assert!(err.to_string().contains("/nonexistent/config.json"));
}

// ---------------------------------------------------------------------------
// The validator argument list
// ---------------------------------------------------------------------------

#[test]
fn the_validator_args_are_generated_from_the_config() {
    let doc = load(
        r#"{
            "libpath": "x.so",
            "validator": {
                "identity": "/k/id.json",
                "ledger": "/mnt/ledger",
                "accounts_index_limit": "50GB",
                "snapshot_interval_slots": 50000,
                "limit_blockstore_size": 100000000,
                "replay_transactions_threads": 8,
                "no_voting": true,
                "private_rpc": true,
                "no_incremental_snapshots": true,
                "gossip_validators": ["EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"],
                "extra_args": ["--expected-shred-version", "1234"]
            }
        }"#,
    )
    .expect("parses");

    let args = doc.validator_args();
    let joined = args.join(" ");

    for expected in [
        "--identity /k/id.json",
        "--ledger /mnt/ledger",
        "--accounts-index-limit 50GB",
        "--snapshot-interval-slots 50000",
        "--limit-blockstore-size 100000000",
        "--replay-transactions-threads 8",
        "--no-voting",
        "--private-rpc",
        "--no-incremental-snapshots",
        "--gossip-validator EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        "--expected-shred-version 1234",
    ] {
        assert!(
            joined.contains(expected),
            "missing {expected:?} in: {joined}"
        );
    }

    // The plugin config is this very file, so the path is never written twice.
    let i = args
        .iter()
        .position(|a| a == "--geyser-plugin-config")
        .unwrap();
    assert!(
        args[i + 1].ends_with("config.json"),
        "--geyser-plugin-config should point back at the document, got {:?}",
        args[i + 1]
    );

    // --limit-ledger-size was renamed; only the current name may be emitted.
    assert!(
        !joined.contains("--limit-ledger-size"),
        "the legacy flag name must not be used"
    );
    // --full-snapshot-interval-slots is ignored by Agave when incrementals are
    // off, so it is not exposed at all and must never appear.
    assert!(
        !joined.contains("--full-snapshot-interval-slots"),
        "Agave ignores this when --no-incremental-snapshots is set"
    );
}

#[test]
fn a_flag_left_unset_is_not_passed() {
    let doc = load(r#"{ "libpath": "x.so", "validator": { "no_voting": false, "private_rpc": false, "no_incremental_snapshots": false } }"#)
        .expect("parses");
    let joined = doc.validator_args().join(" ");
    for absent in [
        "--identity",
        "--ledger",
        "--accounts-index-limit",
        "--rpc-port",
        "--no-voting",
        "--private-rpc",
        "--no-incremental-snapshots",
        "--follower",
    ] {
        assert!(
            !joined.contains(absent),
            "{absent} should be absent when unset, got: {joined}"
        );
    }
    // The plugin config is always passed: the plugin is the point of the node.
    assert!(joined.contains("--geyser-plugin-config"));
}

#[test]
fn the_shipped_config_is_valid_and_produces_a_runnable_command() {
    // config.json is what an operator starts from, so it has to parse with
    // this build and generate a command that at least names the binary and
    // the plugin config.
    let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let path = root.join("config.json");
    let doc = Document::load(&path)
        .unwrap_or_else(|e| panic!("shipped {} is invalid: {e}", path.display()));

    assert!(!doc.validator.binary.is_empty());
    let args = doc.validator_args();
    assert!(args.iter().any(|a| a == "--geyser-plugin-config"));
    assert!(
        args.iter().any(|a| a == "--no-voting"),
        "a follower never votes"
    );
}

// ---------------------------------------------------------------------------
// Joining the cluster
// ---------------------------------------------------------------------------

/// Mainnet's genesis hash, which doubles as a convenient valid base58 pubkey.
const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";

#[test]
fn the_cluster_flags_a_node_needs_to_join_are_emitted() {
    let doc = load(&format!(
        r#"{{
            "libpath": "x.so",
            "validator": {{
                "entrypoints": [
                    "entrypoint.mainnet-beta.solana.com:8001",
                    "entrypoint2.mainnet-beta.solana.com:8001"
                ],
                "expected_genesis_hash": "{MAINNET_GENESIS}",
                "known_validators": ["{USDC}"],
                "only_known_rpc": true,
                "dynamic_port_range": "8000-8030",
                "wal_recovery_mode": "skip_any_corrupted_record"
            }}
        }}"#
    ))
    .expect("parses");

    let args = doc.validator_args();
    let joined = args.join(" ");
    for expected in [
        "--entrypoint entrypoint.mainnet-beta.solana.com:8001",
        "--entrypoint entrypoint2.mainnet-beta.solana.com:8001",
        &format!("--expected-genesis-hash {MAINNET_GENESIS}"),
        &format!("--known-validator {USDC}"),
        "--only-known-rpc",
        "--dynamic-port-range 8000-8030",
        "--wal-recovery-mode skip_any_corrupted_record",
    ] {
        assert!(
            joined.contains(expected),
            "missing {expected:?} in: {joined}"
        );
    }
    // Both entrypoints, as separate repeated flags.
    assert_eq!(
        args.iter().filter(|a| *a == "--entrypoint").count(),
        2,
        "each entrypoint needs its own flag"
    );
}

#[test]
fn an_entrypoint_without_a_port_is_an_error() {
    // Agave validates these with is_host_port and fails at startup with a
    // vaguer message; catch the common mistake here instead.
    let err = load(
        r#"{ "libpath": "x.so",
             "validator": { "entrypoints": ["entrypoint.mainnet-beta.solana.com"] } }"#,
    )
    .expect_err("must reject");
    assert!(err.to_string().contains("host:port"), "{err}");

    assert!(load(
        r#"{ "libpath": "x.so",
             "validator": { "entrypoints": ["entrypoint.mainnet-beta.solana.com:8001"] } }"#
    )
    .is_ok());
}

#[test]
fn only_known_rpc_without_known_validators_is_an_error() {
    // Otherwise there is nobody to fetch genesis and snapshots from, and the
    // node bootstraps from nowhere.
    let err = load(r#"{ "libpath": "x.so", "validator": { "only_known_rpc": true } }"#)
        .expect_err("must reject");
    assert!(err.to_string().contains("known_validators"), "{err}");
}

#[test]
fn a_mistyped_genesis_hash_is_an_error() {
    // Getting this wrong means refusing to start against the right cluster, or
    // worse, not refusing against the wrong one.
    let err = load(r#"{ "libpath": "x.so", "validator": { "expected_genesis_hash": "mainnet" } }"#)
        .expect_err("must reject");
    assert!(err.to_string().contains("base58"), "{err}");
}

#[test]
fn the_shipped_config_can_actually_join_mainnet() {
    // The whole point of a sample config: it has to be runnable. A config with
    // no entrypoint cannot find the cluster at all.
    let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let doc = Document::load(root.join("config.json")).expect("shipped config is valid");
    assert!(
        !doc.validator.entrypoints.is_empty(),
        "the shipped config must name at least one gossip entrypoint"
    );
    assert_eq!(
        doc.validator.expected_genesis_hash.as_deref(),
        Some(MAINNET_GENESIS),
        "and pin the cluster it expects"
    );
}

// ---------------------------------------------------------------------------
// Minimums and defaults learned from actually starting a node
// ---------------------------------------------------------------------------

#[test]
fn a_blockstore_limit_below_agaves_minimum_is_an_error() {
    // The design note's 50_000_000 was for the legacy --limit-ledger-size,
    // which had a lower floor than the --limit-blockstore-size that replaced
    // it. Carrying the number across produced a config Agave rejects at
    // startup, found only by running it.
    let err = load(r#"{ "libpath": "x.so", "validator": { "limit_blockstore_size": 50000000 } }"#)
        .expect_err("must reject");
    assert!(
        err.to_string().contains("100000000"),
        "should name the minimum: {err}"
    );

    assert!(
        load(r#"{ "libpath": "x.so", "validator": { "limit_blockstore_size": 100000000 } }"#)
            .is_ok()
    );
}

#[test]
fn a_port_range_too_small_for_agave_is_an_error() {
    let err = load(r#"{ "libpath": "x.so", "validator": { "dynamic_port_range": "8000-8020" } }"#)
        .expect_err("must reject");
    assert!(
        err.to_string().contains("27"),
        "should name the requirement: {err}"
    );

    assert!(
        load(r#"{ "libpath": "x.so", "validator": { "dynamic_port_range": "8000-8030" } }"#)
            .is_ok()
    );
    assert!(
        load(r#"{ "libpath": "x.so", "validator": { "dynamic_port_range": "garbage" } }"#).is_err()
    );
}

#[test]
fn xdp_is_off_by_default_so_the_node_needs_no_capabilities() {
    // Agave 5.0 enables XDP transmit by default and then refuses to start
    // without CAP_NET_ADMIN and CAP_NET_RAW. A follower never transmits, so
    // this default is inverted deliberately.
    let doc = load(r#"{ "libpath": "x.so" }"#).expect("parses");
    assert!(doc.validator.no_xdp, "--no-xdp should be the default here");
    assert!(!doc.validator.no_port_check, "but the port check stays on");

    let joined = doc.validator_args().join(" ");
    assert!(joined.contains("--no-xdp"));
    assert!(!joined.contains("--no-port-check"));
}

#[test]
fn the_shipped_config_passes_the_checks_that_a_real_startup_enforces() {
    // Every one of these was a bug in the shipped config, each of which
    // stopped a real node dead.
    let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let doc = Document::load(root.join("config.json")).expect("shipped config is valid");
    let v = &doc.validator;
    assert!(v.limit_blockstore_size.is_none_or(|l| l >= 100_000_000));
    assert_eq!(v.dynamic_port_range.as_deref(), Some("8000-8030"));
    assert!(
        v.no_xdp,
        "otherwise the node needs CAP_NET_ADMIN/CAP_NET_RAW"
    );
    assert!(
        !v.only_known_rpc || !v.known_validators.is_empty(),
        "only_known_rpc with no known validators blocks every snapshot source"
    );
}

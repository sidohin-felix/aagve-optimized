//! Config parsing. A validator loads this plugin in-process at startup, so a
//! bad config must fail loudly at `on_load` rather than quietly publish
//! nothing for days.

use zmq_transfers::{
    config::{Config, WireFormat},
    extract::MintFilter,
};

const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

fn write(json: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "zmq-xfer-cfg-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, json).unwrap();
    path
}

#[test]
fn a_minimal_config_gets_sane_defaults() {
    let path = write(r#"{ "libpath": "/opt/solana/libzmq_transfers.so" }"#);
    let cfg = Config::from_file(path.to_str().unwrap()).expect("parses");

    assert_eq!(cfg.endpoint, "tcp://127.0.0.1:5556", "loopback by default");
    assert_eq!(cfg.wire_format, WireFormat::Msgpack);
    assert!(cfg.mints.is_empty(), "every mint by default");
    assert!(!cfg.publish_sol, "SOL off: it would multiply the stream");
    assert!(!cfg.publish_failed);
    assert!(!cfg.publish_unconfirmed, "finalized only by default");
    assert!(cfg.decode_instructions);
    assert!(cfg.collect_memos);
    assert!(cfg.skip_fee_only_sol);
    assert!(cfg.queue_capacity > 0);
    assert!(cfg.max_pending_banks > 0);
    assert!(matches!(cfg.extract_options().mints, MintFilter::All));
}

#[test]
fn every_field_can_be_set() {
    let path = write(&format!(
        r#"{{
            "libpath": "x.so",
            "endpoint": "tcp://0.0.0.0:5556",
            "wire_format": "json",
            "mints": ["{USDC}"],
            "publish_sol": true,
            "publish_failed": true,
            "decode_instructions": false,
            "collect_memos": false,
            "skip_fee_only_sol": false,
            "publish_unconfirmed": true,
            "queue_capacity": 1024,
            "sndhwm": 50000,
            "max_pending_banks": 64,
            "max_pending_messages_per_bank": 1000,
            "stats_every_slots": 500
        }}"#
    ));
    let cfg = Config::from_file(path.to_str().unwrap()).expect("parses");

    assert_eq!(cfg.endpoint, "tcp://0.0.0.0:5556");
    assert_eq!(cfg.wire_format, WireFormat::Json);
    assert_eq!(cfg.mints, vec![USDC.to_string()]);
    assert!(cfg.publish_sol && cfg.publish_failed && cfg.publish_unconfirmed);
    assert!(!cfg.decode_instructions && !cfg.collect_memos && !cfg.skip_fee_only_sol);
    assert_eq!(cfg.queue_capacity, 1024);
    assert_eq!(cfg.sndhwm, 50_000);
    assert_eq!(cfg.max_pending_banks, 64);
    assert_eq!(cfg.stats_every_slots, 500);

    match cfg.extract_options().mints {
        MintFilter::Only(mints) => assert_eq!(mints, vec![USDC.to_string()]),
        MintFilter::All => panic!("a mint list should narrow the filter"),
    }
}

#[test]
fn a_typo_in_a_field_name_is_an_error() {
    // The cost of ignoring an unknown field is a plugin that silently does
    // the wrong thing for as long as the node runs.
    let path = write(r#"{ "libpath": "x.so", "publish_sol_": true }"#);
    let err = Config::from_file(path.to_str().unwrap()).expect_err("must reject");
    assert!(
        err.to_string().contains("publish_sol_"),
        "the error should name the offending field: {err}"
    );
}

#[test]
fn a_mistyped_mint_is_an_error() {
    let path = write(r#"{ "libpath": "x.so", "mints": ["not-a-pubkey"] }"#);
    let err = Config::from_file(path.to_str().unwrap()).expect_err("must reject");
    assert!(
        err.to_string().contains("base58"),
        "the error should explain what a mint must look like: {err}"
    );

    // A pubkey that decodes but is the wrong length is caught too.
    let path = write(r#"{ "libpath": "x.so", "mints": ["abc"] }"#);
    assert!(Config::from_file(path.to_str().unwrap()).is_err());
}

#[test]
fn an_impossible_limit_is_an_error() {
    for json in [
        r#"{ "libpath": "x.so", "queue_capacity": 0 }"#,
        r#"{ "libpath": "x.so", "max_pending_banks": 0 }"#,
        r#"{ "libpath": "x.so", "endpoint": "" }"#,
    ] {
        let path = write(json);
        assert!(
            Config::from_file(path.to_str().unwrap()).is_err(),
            "should reject {json}"
        );
    }
}

#[test]
fn a_missing_file_is_a_clear_error() {
    let err = Config::from_file("/nonexistent/zmq-transfers.json").expect_err("must fail");
    assert!(err.to_string().contains("/nonexistent/zmq-transfers.json"));
}

#[test]
fn the_shipped_config_files_are_valid() {
    // The examples in `config/` are what an operator starts from, so they
    // have to parse with this build of the plugin.
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config");
    let mut checked = 0;
    for entry in std::fs::read_dir(root).expect("config dir exists") {
        let path = entry.expect("readable").path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        Config::from_file(path.to_str().unwrap())
            .unwrap_or_else(|e| panic!("shipped config {} is invalid: {e}", path.display()));
        checked += 1;
    }
    assert!(checked > 0, "no example configs found in {root}");
}

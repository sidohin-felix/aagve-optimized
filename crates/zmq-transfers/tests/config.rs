//! The plugin's mapping from `config.json` onto extractor options.
//!
//! The config document itself is tested in the `follower-config` crate; this
//! covers only the part that belongs to the plugin — that the `plugin` section
//! turns into the right `ExtractOptions`.

use zmq_transfers::{
    config::{Document, PluginConfig},
    extract::{ExtractOptions, MintFilter},
};

const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

fn plugin_section(json: &str) -> PluginConfig {
    let dir = std::env::temp_dir().join(format!(
        "zmq-cfg-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, json).unwrap();
    Document::load(&path).expect("parses").plugin
}

#[test]
fn an_empty_mint_list_means_every_mint() {
    let cfg = plugin_section(r#"{ "libpath": "x.so" }"#);
    let opts = ExtractOptions::from(&cfg);
    assert!(matches!(opts.mints, MintFilter::All));
    assert!(!opts.publish_sol);
    assert!(!opts.publish_failed);
    assert!(opts.decode_instructions);
    assert!(opts.collect_memos);
    assert!(opts.skip_fee_only_sol);
}

#[test]
fn a_mint_list_narrows_the_filter() {
    let cfg = plugin_section(&format!(
        r#"{{ "libpath": "x.so", "plugin": {{ "mints": ["{USDC}"] }} }}"#
    ));
    match ExtractOptions::from(&cfg).mints {
        MintFilter::Only(mints) => assert_eq!(mints, vec![USDC.to_string()]),
        MintFilter::All => panic!("a mint list should narrow the filter"),
    }
}

#[test]
fn every_extractor_option_is_reachable_from_the_config() {
    let cfg = plugin_section(
        r#"{
            "libpath": "x.so",
            "plugin": {
                "publish_sol": true,
                "publish_failed": true,
                "decode_instructions": false,
                "collect_memos": false,
                "skip_fee_only_sol": false
            }
        }"#,
    );
    let opts = ExtractOptions::from(&cfg);
    assert!(opts.publish_sol && opts.publish_failed);
    assert!(!opts.decode_instructions && !opts.collect_memos && !opts.skip_fee_only_sol);
}

//! Runs the real `zmq-xfer-sub` binary against a real publisher.
//!
//! The unit tests cover the encoding; this covers the thing an operator
//! actually types, including that its output is parseable JSON.

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Command, Stdio},
};
use zmq_transfers::{
    config::{Document, PluginConfig},
    event::{DecodedOp, Leg, OpKind, SlotMarker, TxTransfers},
    publisher::{Outbound, Publisher},
};

const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const USDT: &str = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";

fn sample(mint: &str, slot: u64) -> TxTransfers {
    TxTransfers {
        signature: "5CXQj7dpe5knr2cDqkTBXBTfuRX5tKGgGPRGBYsWf3nK".to_string(),
        slot,
        index: 7,
        success: true,
        err: None,
        fee: 5000,
        fee_payer: "2wKupLR9q6wXYppw8Gr2NvWxKBUqm4PPJKkQfoxHDBg4".to_string(),
        mint: Some(mint.to_string()),
        legs: vec![Leg {
            account: "3876j2JGAFTerbRPx1SX8ifp7GBU6pfaKSjtBEXRkZAm".to_string(),
            owner: Some("22CdX2YyLMNb3XJ4cV2VtxbJ7ivQbf59HSpXEyfCSeBb".to_string()),
            mint: Some(mint.to_string()),
            program: Some("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_string()),
            pre: "1000000".to_string(),
            post: "999000".to_string(),
            delta: "-1000".to_string(),
            decimals: 6,
            created: false,
            closed: false,
            wrapped_sol: false,
        }],
        decoded: vec![DecodedOp {
            kind: OpKind::TransferChecked,
            program: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_string(),
            mint: Some(mint.to_string()),
            from: Some("3876j2JGAFTerbRPx1SX8ifp7GBU6pfaKSjtBEXRkZAm".to_string()),
            from_owner: Some("22CdX2YyLMNb3XJ4cV2VtxbJ7ivQbf59HSpXEyfCSeBb".to_string()),
            to: Some("AQqnMFBwGZEoti85aTVRy8XYpKrho7GaMDx9ZB3CEeKA".to_string()),
            to_owner: None,
            authority: Some("22CdX2YyLMNb3XJ4cV2VtxbJ7ivQbf59HSpXEyfCSeBb".to_string()),
            amount: Some("1000".to_string()),
            decimals: Some(6),
            ix_path: vec![0],
            stack_height: Some(1),
        }],
        memos: Vec::new(),
    }
}

/// Write a config document and return its path.
///
/// The subscriber binary takes no flags, so a test has to hand it a real
/// config file — which is the point of what this tests.
fn write_config(dir: &std::path::Path, endpoint: &str, mint: &str, limit: u64) -> PathBuf {
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        serde_json::json!({
            "libpath": "unused",
            "plugin": { "endpoint": endpoint },
            "subscriber": { "mints": [mint], "limit": limit },
        })
        .to_string(),
    )
    .unwrap();
    path
}

fn plugin_config(path: &std::path::Path) -> PluginConfig {
    Document::load(path).expect("config parses").plugin
}

/// Publish USDC and USDT while the subscriber filters USDC, and read its
/// stdout. The subscriber exits on `--limit`, so the test cannot hang on it.
#[test]
fn the_cli_prints_the_mint_it_subscribed_to() {
    let dir = std::env::temp_dir().join(format!("zmq-xfer-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let endpoint = format!("ipc://{}/pub.sock", dir.display());

    let cfg_path = write_config(&dir, &endpoint, USDC, 1);
    let publisher = Publisher::start(&plugin_config(&cfg_path)).expect("publisher binds");

    // One positional argument, the config path. No flags.
    let mut child = Command::new(env!("CARGO_BIN_EXE_zmq-xfer-sub"))
        .arg(&cfg_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the subscriber binary runs");

    let stdout = child.stdout.take().expect("piped stdout");
    // Publish from this thread until the child has printed a line. PUB drops
    // whatever is sent before the subscriber finishes connecting, so a single
    // send would be a race.
    let pump = std::thread::spawn(move || {
        for slot in 0..2000u64 {
            for mint in [USDT, USDC] {
                let tx = sample(mint, slot);
                let _ = publisher.try_send(Outbound::Tx {
                    mint: Some(mint.to_string()),
                    block_time: Some(1_795_887_541),
                    unconfirmed: false,
                    tx: Box::new(tx),
                });
            }
            let _ = publisher.try_send(Outbound::Marker(Box::new(SlotMarker {
                slot,
                block_time: Some(1_795_887_541),
                published: 2,
                skipped: 0,
                dropped: 0,
                seq_first: 1,
                seq_last: 2,
            })));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // Keep the publisher alive until the pump finishes.
        drop(publisher);
    });

    let line = BufReader::new(stdout)
        .lines()
        .next()
        .expect("the subscriber printed a line")
        .expect("readable");
    let _ = child.wait();
    let _ = pump.join();

    let value: serde_json::Value =
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("output is not JSON: {e}\n{line}"));
    assert_eq!(
        value["topic"].as_str(),
        Some(format!("xfer/spl/{USDC}/").as_str()),
        "only the subscribed mint should arrive: {line}"
    );
    assert!(value["seq"].as_u64().is_some(), "seq is reported: {line}");
    assert_eq!(value["payload"]["mint"].as_str(), Some(USDC));
    assert_eq!(value["payload"]["legs"][0]["delta"].as_str(), Some("-1000"));
    assert_eq!(
        value["payload"]["decoded"][0]["kind"].as_str(),
        Some("transfer_checked")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_config_is_a_usage_error() {
    // There are no flags left to get wrong; the one way to invoke this
    // wrongly is to point it at a config that is not there.
    let out = Command::new(env!("CARGO_BIN_EXE_zmq-xfer-sub"))
        .arg("/nonexistent/config.json")
        .output()
        .expect("runs");
    assert_eq!(out.status.code(), Some(2), "usage error exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("/nonexistent/config.json"),
        "names the config it could not read: {stderr}"
    );
}

#[test]
fn a_bad_config_is_reported_not_ignored() {
    let dir = std::env::temp_dir().join(format!("zmq-cli-badcfg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, r#"{ "libpath": "x.so", "subscribr": {} }"#).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_zmq-xfer-sub"))
        .arg(&path)
        .output()
        .expect("runs");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("subscribr"),
        "a mistyped section must be named, not silently defaulted: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_cli_prints_usage() {
    let out = Command::new(env!("CARGO_BIN_EXE_zmq-xfer-sub"))
        .arg("--help")
        .output()
        .expect("runs");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("CONFIG") && stdout.contains("no flags"),
        "usage should say it is config-driven: {stdout}"
    );
}

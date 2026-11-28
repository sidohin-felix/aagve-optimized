//! Wire-format and publisher tests.
//!
//! The header is the part a subscriber in another language has to parse by
//! hand, so its layout is pinned byte for byte here: a change that breaks a
//! client should break this test first.

use zmq_transfers::{
    config::{Document, PluginConfig, WireFormat},
    event::{self, DecodedOp, Header, Leg, OpKind, SlotMarker, TxTransfers, HEADER_LEN},
    publisher::{decode_payload, Outbound, Publisher},
};

fn sample_tx() -> TxTransfers {
    TxTransfers {
        signature: "5CXQj7dpe5knr2cDqkTBXBTfuRX5tKGgGPRGBYsWf3nK".to_string(),
        slot: 475_040_468,
        index: 35,
        success: true,
        err: None,
        fee: 10_001,
        fee_payer: "2wKupLR9q6wXYppw8Gr2NvWxKBUqm4PPJKkQfoxHDBg4".to_string(),
        mint: Some("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string()),
        legs: vec![Leg {
            account: "3876j2JGAFTerbRPx1SX8ifp7GBU6pfaKSjtBEXRkZAm".to_string(),
            owner: Some("22CdX2YyLMNb3XJ4cV2VtxbJ7ivQbf59HSpXEyfCSeBb".to_string()),
            mint: Some("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string()),
            program: Some("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_string()),
            // Deliberately past 2^53, where a JSON double would lose precision.
            pre: "18446744073709551615".to_string(),
            post: "18446744073709550615".to_string(),
            delta: "-1000".to_string(),
            decimals: 6,
            created: false,
            closed: false,
            wrapped_sol: false,
        }],
        decoded: vec![DecodedOp {
            kind: OpKind::TransferChecked,
            program: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_string(),
            mint: Some("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string()),
            from: Some("3876j2JGAFTerbRPx1SX8ifp7GBU6pfaKSjtBEXRkZAm".to_string()),
            from_owner: Some("22CdX2YyLMNb3XJ4cV2VtxbJ7ivQbf59HSpXEyfCSeBb".to_string()),
            to: Some("AQqnMFBwGZEoti85aTVRy8XYpKrho7GaMDx9ZB3CEeKA".to_string()),
            to_owner: None,
            authority: Some("22CdX2YyLMNb3XJ4cV2VtxbJ7ivQbf59HSpXEyfCSeBb".to_string()),
            amount: Some("1000".to_string()),
            decimals: Some(6),
            ix_path: vec![2],
            stack_height: Some(1),
        }],
        memos: vec!["deposit-12345".to_string()],
    }
}

#[test]
fn header_layout_is_fixed() {
    let header = Header::new(
        0x0102_0304_0506_0708,
        475_040_468,
        Some(1_795_887_541),
        0b101,
    );
    let bytes = header.encode();

    assert_eq!(bytes.len(), HEADER_LEN);
    assert_eq!(&bytes[0..4], b"ZXF1", "magic");
    assert_eq!(
        u16::from_le_bytes([bytes[4], bytes[5]]),
        event::SCHEMA_VERSION
    );
    assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]), 0b101);
    assert_eq!(
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        0x0102_0304_0506_0708
    );
    assert_eq!(
        u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        475_040_468
    );
    assert_eq!(
        i64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        1_795_887_541
    );

    assert_eq!(Header::decode(&bytes), Some(header), "round trip");
}

#[test]
fn an_unknown_block_time_round_trips_as_none() {
    let header = Header::new(1, 7, None, 0);
    let decoded = Header::decode(&header.encode()).expect("decodes");
    assert_eq!(decoded.block_time, None);
}

#[test]
fn a_foreign_frame_is_rejected() {
    assert_eq!(Header::decode(b"not a header at all, 32 bytes...."), None);
    assert_eq!(Header::decode(&[]), None);
    // Right magic, too short.
    assert_eq!(Header::decode(b"ZXF1short"), None);
}

#[test]
fn payloads_round_trip_in_both_codecs() {
    let tx = sample_tx();
    for format in [WireFormat::Msgpack, WireFormat::Json] {
        let bytes = match format {
            WireFormat::Msgpack => rmp_serde::to_vec_named(&tx).unwrap(),
            WireFormat::Json => serde_json::to_vec(&tx).unwrap(),
        };
        let back: TxTransfers = decode_payload(&bytes, format).expect("decodes");
        assert_eq!(back, tx, "{format:?} round trip");
    }
}

#[test]
fn large_amounts_survive_json() {
    // Amounts are strings precisely so that a client reading the JSON payload
    // with a double-based parser does not quietly round them.
    let tx = sample_tx();
    let json = serde_json::to_string(&tx).unwrap();
    assert!(
        json.contains("\"18446744073709551615\""),
        "raw amounts must be quoted, got {json}"
    );
    let back: TxTransfers = serde_json::from_str(&json).unwrap();
    assert_eq!(back.legs[0].pre, "18446744073709551615");
}

#[test]
fn absent_fields_are_omitted() {
    let mut tx = sample_tx();
    tx.err = None;
    tx.memos.clear();
    tx.decoded[0].to_owner = None;
    let json = serde_json::to_string(&tx).unwrap();
    assert!(!json.contains("\"err\""), "null err is omitted: {json}");
    assert!(!json.contains("\"memos\""), "empty memos are omitted");
    assert!(!json.contains("\"to_owner\""), "null to_owner is omitted");
    assert!(!json.contains("\"created\""), "false created is omitted");
}

#[test]
fn slot_markers_round_trip() {
    let marker = SlotMarker {
        slot: 475_040_468,
        block_time: Some(1_795_887_541),
        published: 12,
        skipped: 800,
        dropped: 0,
        seq_first: 101,
        seq_last: 112,
    };
    let bytes = rmp_serde::to_vec_named(&marker).unwrap();
    let back: SlotMarker = decode_payload(&bytes, WireFormat::Msgpack).unwrap();
    assert_eq!(back, marker);
}

// ---------------------------------------------------------------------------
// End to end over a real socket
// ---------------------------------------------------------------------------

/// A plugin section for tests, via a real config document so the tests
/// exercise the same loading path the plugin does.
fn test_config(endpoint: &str) -> PluginConfig {
    let dir = std::env::temp_dir().join(format!(
        "zmq-wire-cfg-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        serde_json::json!({
            "libpath": "unused-in-tests",
            "plugin": { "endpoint": endpoint, "wire_format": "msgpack" },
        })
        .to_string(),
    )
    .unwrap();
    Document::load(&path).expect("test config parses").plugin
}

/// Publish through a real PUB socket and read it back through a SUB socket.
///
/// PUB/SUB drops anything sent before a subscriber has finished connecting, so
/// the test connects first and then retries the send until something arrives
/// rather than sleeping a fixed amount and hoping.
#[test]
fn messages_reach_a_subscriber() {
    let dir = std::env::temp_dir().join(format!("zmq-xfer-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let endpoint = format!("ipc://{}/pub.sock", dir.display());
    let cfg = test_config(&endpoint);

    let publisher = Publisher::start(&cfg).expect("publisher binds");

    let ctx = zmq::Context::new();
    let sub = ctx.socket(zmq::SUB).expect("sub socket");
    let topic = format!(
        "{}{}/",
        event::TOPIC_SPL_PREFIX,
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
    );
    sub.set_subscribe(topic.as_bytes()).unwrap();
    sub.set_rcvtimeo(200).unwrap();
    sub.connect(&endpoint).expect("sub connects");

    let tx = sample_tx();
    let mut received = None;
    // 50 attempts at 200 ms is 10 s worst case; it normally lands on the first
    // or second.
    for _ in 0..50 {
        assert!(publisher.try_send(Outbound::Tx {
            mint: tx.mint.clone(),
            block_time: Some(1_795_887_541),
            unconfirmed: false,
            tx: Box::new(tx.clone()),
        }));
        if let Ok(parts) = sub.recv_multipart(0) {
            received = Some(parts);
            break;
        }
    }

    let parts = received.expect("a message arrived within 10s");
    assert_eq!(parts.len(), 3, "topic, header, payload");
    assert_eq!(String::from_utf8_lossy(&parts[0]), topic);

    let header = Header::decode(&parts[1]).expect("header decodes");
    assert_eq!(header.slot, tx.slot);
    assert_eq!(header.block_time, Some(1_795_887_541));
    assert!(header.seq >= 1, "seq starts at 1");
    assert_eq!(header.flags & event::flags::SLOT_MARKER, 0);
    assert_eq!(header.flags & event::flags::UNCONFIRMED, 0);

    let payload: TxTransfers =
        decode_payload(&parts[2], WireFormat::Msgpack).expect("payload decodes");
    assert_eq!(payload, tx);

    drop(publisher);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A subscriber filtering one mint must not receive another mint's messages,
/// which is the whole reason the mint is in the topic.
#[test]
fn topic_filtering_excludes_other_mints() {
    let dir = std::env::temp_dir().join(format!("zmq-xfer-filter-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let endpoint = format!("ipc://{}/pub.sock", dir.display());
    let publisher = Publisher::start(&test_config(&endpoint)).expect("binds");

    let ctx = zmq::Context::new();
    let sub = ctx.socket(zmq::SUB).unwrap();
    let wanted = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
    let other = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";
    sub.set_subscribe(format!("{}{wanted}/", event::TOPIC_SPL_PREFIX).as_bytes())
        .unwrap();
    sub.set_rcvtimeo(200).unwrap();
    sub.connect(&endpoint).unwrap();

    let mut wanted_seen = 0;
    let mut other_seen = 0;
    for _ in 0..50 {
        for mint in [wanted, other] {
            let mut tx = sample_tx();
            tx.mint = Some(mint.to_string());
            assert!(publisher.try_send(Outbound::Tx {
                mint: Some(mint.to_string()),
                block_time: None,
                unconfirmed: false,
                tx: Box::new(tx),
            }));
        }
        while let Ok(parts) = sub.recv_multipart(0) {
            let topic = String::from_utf8_lossy(&parts[0]).to_string();
            if topic.contains(wanted) {
                wanted_seen += 1;
            } else {
                other_seen += 1;
            }
        }
        if wanted_seen > 0 {
            break;
        }
    }

    assert!(wanted_seen > 0, "the subscribed mint arrives");
    assert_eq!(other_seen, 0, "an unsubscribed mint never arrives");

    drop(publisher);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slot_markers_reach_a_mint_filtered_subscriber() {
    // A client watching one mint still needs every marker, so it can tell an
    // empty slot from a lost message.
    let dir = std::env::temp_dir().join(format!("zmq-xfer-marker-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let endpoint = format!("ipc://{}/pub.sock", dir.display());
    let publisher = Publisher::start(&test_config(&endpoint)).expect("binds");

    let ctx = zmq::Context::new();
    let sub = ctx.socket(zmq::SUB).unwrap();
    sub.set_subscribe(event::TOPIC_SLOT.as_bytes()).unwrap();
    sub.set_rcvtimeo(200).unwrap();
    sub.connect(&endpoint).unwrap();

    let marker = SlotMarker {
        slot: 475_040_468,
        block_time: None,
        published: 0,
        skipped: 835,
        dropped: 0,
        seq_first: 1,
        seq_last: 1,
    };
    let mut got = None;
    for _ in 0..50 {
        assert!(publisher.try_send(Outbound::Marker(Box::new(marker.clone()))));
        if let Ok(parts) = sub.recv_multipart(0) {
            got = Some(parts);
            break;
        }
    }

    let parts = got.expect("a marker arrived");
    assert_eq!(String::from_utf8_lossy(&parts[0]), event::TOPIC_SLOT);
    let header = Header::decode(&parts[1]).unwrap();
    assert_ne!(
        header.flags & event::flags::SLOT_MARKER,
        0,
        "the marker flag tells a client which payload type to decode"
    );
    let payload: SlotMarker = decode_payload(&parts[2], WireFormat::Msgpack).unwrap();
    assert_eq!(payload, marker);

    drop(publisher);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bad_endpoint_fails_at_startup() {
    let cfg = test_config("not-a-zmq-endpoint");
    let err = Publisher::start(&cfg).expect_err("an invalid endpoint must fail");
    assert!(
        err.to_string().contains("bind"),
        "error should name the bind: {err}"
    );
}

#[test]
fn a_full_queue_drops_rather_than_blocks() {
    let dir = std::env::temp_dir().join(format!("zmq-xfer-full-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let endpoint = format!("ipc://{}/pub.sock", dir.display());
    let mut cfg = test_config(&endpoint);
    cfg.queue_capacity = 1;
    cfg.sndhwm = 1;
    let publisher = Publisher::start(&cfg).expect("binds");

    // With no subscriber and a capacity of one, pushing hard must start
    // failing rather than blocking replay. The sender thread drains into the
    // socket, which also drops, so the exact counts are not deterministic;
    // what matters is that `try_send` returns and that drops are counted.
    let tx = sample_tx();
    let mut refused = 0;
    for _ in 0..10_000 {
        if !publisher.try_send(Outbound::Tx {
            mint: tx.mint.clone(),
            block_time: None,
            unconfirmed: false,
            tx: Box::new(tx.clone()),
        }) {
            refused += 1;
        }
    }
    assert!(refused > 0, "a capacity-1 queue must refuse under load");
    assert!(
        publisher
            .counters()
            .dropped_queue
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0,
        "refusals are counted"
    );

    drop(publisher);
    let _ = std::fs::remove_dir_all(&dir);
}

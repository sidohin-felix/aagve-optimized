//! `zmq-xfer-sub` — a subscriber for the `zmq-transfers` stream.
//!
//! Reads everything from `config.json`'s `subscriber` section: there are no
//! flags. The one thing it cannot read from the config is which config to
//! read, so that is an optional positional argument, falling back to
//! `$FOLLOWER_CONFIG` and then to `./config.json`.
//!
//! ```bash
//! zmq-xfer-sub                 # ./config.json
//! zmq-xfer-sub path/to/cfg.json
//! ```
//!
//! Prints each message as one JSON line and reports `seq` gaps. Meant for
//! seeing that the plugin works and for eyeballing real mainnet traffic; not a
//! production client.

use follower_config::Document;
use std::process::ExitCode;
use zmq_transfers::{
    event::{self, Header},
    publisher::decode_payload,
};

fn main() -> ExitCode {
    let explicit = std::env::args().nth(1);
    if matches!(explicit.as_deref(), Some("-h") | Some("--help")) {
        println!(
            "zmq-xfer-sub [CONFIG]\n\n\
             Reads the `subscriber` section of CONFIG (default: ${}, else {}).\n\
             All settings live there; this tool takes no flags.\n",
            follower_config::PATH_ENV,
            follower_config::DEFAULT_PATH
        );
        return ExitCode::SUCCESS;
    }

    let doc = match Document::load_default(explicit.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };

    let endpoint = doc.subscriber_endpoint().to_string();
    let format = doc.subscriber_wire_format();
    let topics = doc.subscriber.topics();
    let tracking_seq = doc.subscriber.tracks_seq();
    let quiet = doc.subscriber.quiet;
    let limit = doc.subscriber.limit;

    let ctx = zmq::Context::new();
    let socket = match ctx.socket(zmq::SUB) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot create SUB socket: {e}");
            return ExitCode::FAILURE;
        }
    };
    for topic in &topics {
        if let Err(e) = socket.set_subscribe(topic.as_bytes()) {
            eprintln!("error: cannot subscribe to {topic:?}: {e}");
            return ExitCode::FAILURE;
        }
    }
    if let Err(e) = socket.connect(&endpoint) {
        eprintln!("error: cannot connect to {endpoint}: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!(
        "subscribed to {:?} on {endpoint} ({format:?})",
        topics
            .iter()
            .map(|t| if t.is_empty() { "<all>" } else { t.as_str() })
            .collect::<Vec<_>>(),
    );
    if !tracking_seq {
        eprintln!(
            "note: a topic filter is set, so the publisher's seq legitimately \
             skips numbers; gap detection is off. Set subscriber.all to track it."
        );
    }

    let mut seen = 0u64;
    let mut gaps = 0u64;
    let mut last_seq: Option<u64> = None;

    loop {
        let parts = match socket.recv_multipart(0) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("error: recv failed: {e}");
                break;
            }
        };
        let [topic, header_bytes, payload] = match parts.as_slice() {
            [t, h, p] => [t, h, p],
            other => {
                eprintln!("warning: expected 3 frames, got {}", other.len());
                continue;
            }
        };
        let header = match Header::decode(header_bytes) {
            Some(h) => h,
            None => {
                eprintln!("warning: unrecognized header, not a zmq-transfers frame");
                continue;
            }
        };
        if header.schema_version != event::SCHEMA_VERSION {
            eprintln!(
                "warning: schema version {} (this build understands {})",
                header.schema_version,
                event::SCHEMA_VERSION
            );
        }
        if tracking_seq {
            if let Some(prev) = last_seq {
                if header.seq != prev.saturating_add(1) {
                    gaps = gaps.saturating_add(1);
                    eprintln!(
                        "GAP: seq jumped {prev} -> {} ({} missing) at slot {}",
                        header.seq,
                        header.seq.saturating_sub(prev).saturating_sub(1),
                        header.slot
                    );
                }
            }
            last_seq = Some(header.seq);
        }
        if header.flags & event::flags::AFTER_DROP != 0 {
            eprintln!("note: publisher dropped messages before seq {}", header.seq);
        }

        if !quiet {
            let topic = String::from_utf8_lossy(topic);
            let rendered = render(payload, &header, format);
            println!(
                "{{\"topic\":\"{topic}\",\"seq\":{},\"slot\":{},\"payload\":{rendered}}}",
                header.seq, header.slot
            );
        }

        seen = seen.saturating_add(1);
        if limit.is_some_and(|n| seen >= n) {
            break;
        }
    }

    eprintln!("received {seen} messages, {gaps} gaps");
    ExitCode::SUCCESS
}

fn render(payload: &[u8], header: &Header, format: follower_config::WireFormat) -> String {
    // Both payload types go through serde_json::Value so the output is one
    // JSON line regardless of the wire codec.
    let value: Result<serde_json::Value, String> = if header.flags & event::flags::SLOT_MARKER != 0
    {
        decode_payload::<event::SlotMarker>(payload, format)
            .and_then(|m| serde_json::to_value(m).map_err(|e| e.to_string()))
    } else {
        decode_payload::<event::TxTransfers>(payload, format)
            .and_then(|t| serde_json::to_value(t).map_err(|e| e.to_string()))
    };
    match value {
        Ok(v) => v.to_string(),
        Err(e) => format!("{{\"decode_error\":{}}}", serde_json::Value::String(e)),
    }
}

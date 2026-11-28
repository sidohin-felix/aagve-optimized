//! `zmq-xfer-sub` — a subscriber for the `zmq-transfers` stream.
//!
//! Subscribes to one or more topics, checks the `seq` for gaps, and prints
//! each message as one JSON line. Meant for seeing that the plugin works and
//! for eyeballing real mainnet traffic; not a production client.
//!
//! ```text
//! zmq-xfer-sub --endpoint tcp://127.0.0.1:5556 \
//!              --mint EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v
//! ```

use std::process::ExitCode;
use zmq_transfers::{
    config::WireFormat,
    event::{self, Header},
    publisher::decode_payload,
};

struct Args {
    endpoint: String,
    topics: Vec<String>,
    format: WireFormat,
    quiet: bool,
    limit: Option<u64>,
}

fn usage() -> &'static str {
    "\
zmq-xfer-sub — subscribe to a zmq-transfers stream

  --endpoint <addr>   PUB socket to connect to (default tcp://127.0.0.1:5556)
  --mint <base58>     subscribe to one mint; repeatable
  --sol               subscribe to native SOL transfers
  --slots             subscribe to slot markers
  --all               subscribe to everything (the default if no filter given)
  --json              payloads are JSON rather than msgpack
  --limit <n>         exit after n messages
  --quiet             only report gaps and a final summary
"
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        endpoint: "tcp://127.0.0.1:5556".to_string(),
        topics: Vec::new(),
        format: WireFormat::Msgpack,
        quiet: false,
        limit: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--endpoint" => {
                args.endpoint = it.next().ok_or("--endpoint needs a value")?;
            }
            "--mint" => {
                let mint = it.next().ok_or("--mint needs a value")?;
                args.topics
                    .push(format!("{}{mint}/", event::TOPIC_SPL_PREFIX));
            }
            "--sol" => args.topics.push(event::TOPIC_SOL.to_string()),
            "--slots" => args.topics.push(event::TOPIC_SLOT.to_string()),
            "--all" => args.topics.push(String::new()),
            "--json" => args.format = WireFormat::Json,
            "--quiet" => args.quiet = true,
            "--limit" => {
                args.limit = Some(
                    it.next()
                        .ok_or("--limit needs a value")?
                        .parse()
                        .map_err(|_| "--limit needs a number")?,
                );
            }
            "-h" | "--help" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if args.topics.is_empty() {
        // Empty prefix matches every topic.
        args.topics.push(String::new());
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };

    let ctx = zmq::Context::new();
    let socket = match ctx.socket(zmq::SUB) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot create SUB socket: {e}");
            return ExitCode::FAILURE;
        }
    };
    for topic in &args.topics {
        if let Err(e) = socket.set_subscribe(topic.as_bytes()) {
            eprintln!("error: cannot subscribe to {topic:?}: {e}");
            return ExitCode::FAILURE;
        }
    }
    if let Err(e) = socket.connect(&args.endpoint) {
        eprintln!("error: cannot connect to {}: {e}", args.endpoint);
        return ExitCode::FAILURE;
    }
    eprintln!(
        "subscribed to {:?} on {}",
        args.topics
            .iter()
            .map(|t| if t.is_empty() { "<all>" } else { t.as_str() })
            .collect::<Vec<_>>(),
        args.endpoint
    );

    let mut seen = 0u64;
    let mut gaps = 0u64;
    // A SUB socket with a topic filter legitimately skips sequence numbers, so
    // a gap is only meaningful when subscribed to everything.
    let tracking_seq = args.topics.iter().any(String::is_empty);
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

        if !args.quiet {
            let topic = String::from_utf8_lossy(topic);
            let rendered = render(payload, &header, args.format);
            println!(
                "{{\"topic\":\"{topic}\",\"seq\":{},\"slot\":{},\"payload\":{rendered}}}",
                header.seq, header.slot
            );
        }

        seen = seen.saturating_add(1);
        if args.limit.is_some_and(|n| seen >= n) {
            break;
        }
    }

    eprintln!("received {seen} messages, {gaps} gaps");
    ExitCode::SUCCESS
}

fn render(payload: &[u8], header: &Header, format: WireFormat) -> String {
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

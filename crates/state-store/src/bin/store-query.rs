//! Ask the store what it holds for a list of accounts.
//!
//! This exists because a bank hash mismatch is a statement about the state the
//! runtime was served, and the only way to check that claim is to ask the store
//! the same question the read seam asks it. It reads through
//! [`StateStore::get_uncached`] for exactly that reason: it is the call
//! `ShadowAccountSource::serve` makes, so a disagreement here is a
//! disagreement the validator would have seen.
//!
//! The record's `slot` is the point of the whole tool. An account the bootstrap
//! loaded carries the snapshot's slot; one written during replay carries the
//! slot it was written at. So the slot column says, per account, whether the
//! write path reached it at all.
//!
//! Keys arrive on stdin, one base58 pubkey per line, `#` comments and blank
//! lines ignored. Nothing is written: the store is opened read-write because
//! that is the only open there is, so run it with the validator stopped.

use state_store::{StateStore, StoreConfig};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
    process::ExitCode,
};

fn usage() -> ! {
    eprintln!(
        "usage: store-query --store <path> [--active-accounts N] < keys.txt\n\
         \n\
         Reads base58 account keys from stdin and prints what the store holds\n\
         for each: the slot the record was written at, its lamports, owner and\n\
         data length -- or MISS, which is the answer the runtime would act on.\n"
    );
    std::process::exit(2)
}

fn main() -> ExitCode {
    let mut store_path: Option<String> = None;
    // Small by default: this tool reads a few thousand keys, and the RAM tier
    // is sized for a replaying validator. Sizing it for that here would cost
    // hundreds of megabytes to answer a question about a few accounts.
    let mut active_accounts = 1usize << 20;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--store" => store_path = args.next(),
            "--active-accounts" => {
                active_accounts = match args.next().and_then(|v| v.parse().ok()) {
                    Some(n) => n,
                    None => usage(),
                }
            }
            "-h" | "--help" => usage(),
            other => {
                eprintln!("store-query: unknown argument {other}");
                usage()
            }
        }
    }
    let Some(store_path) = store_path else { usage() };

    let config = StoreConfig {
        active_accounts,
        record_capacity: active_accounts * 2,
        ..Default::default()
    };
    let store = match StateStore::open(&store_path, config) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("store-query: cannot open {store_path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    match store.checkpoint() {
        Ok(Some(cp)) => println!("# checkpoint slot {}", cp.slot),
        Ok(None) => println!("# no checkpoint: this store has never been flushed"),
        Err(e) => println!("# checkpoint unreadable: {e}"),
    }

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    // Keyed by slot so the summary answers the question the tool was written
    // for: which slots did the records we hold come from?
    let mut by_slot: BTreeMap<u64, usize> = BTreeMap::new();
    let mut misses = 0usize;
    let mut bad_keys = 0usize;
    let mut total = 0usize;

    for line in io::stdin().lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                eprintln!("store-query: stdin: {e}");
                return ExitCode::FAILURE;
            }
        };
        let key_text = line.trim();
        if key_text.is_empty() || key_text.starts_with('#') {
            continue;
        }
        let mut key = [0u8; 32];
        match bs58::decode(key_text).onto(&mut key) {
            Ok(32) => {}
            _ => {
                bad_keys += 1;
                let _ = writeln!(out, "{key_text} BADKEY");
                continue;
            }
        }
        total += 1;
        match store.get_uncached(&key) {
            Ok(Some(record)) => {
                *by_slot.entry(record.slot).or_default() += 1;
                let _ = writeln!(
                    out,
                    "{key_text} HIT slot={} lamports={} owner={} data_len={} executable={}",
                    record.slot,
                    record.lamports,
                    bs58::encode(record.owner).into_string(),
                    record.data.len(),
                    record.executable
                );
            }
            Ok(None) => {
                misses += 1;
                let _ = writeln!(out, "{key_text} MISS");
            }
            Err(e) => {
                let _ = writeln!(out, "{key_text} ERROR {e}");
            }
        }
    }

    let _ = writeln!(out, "# queried {total}, hits {}, misses {misses}, unparseable {bad_keys}",
                     total - misses);
    let _ = writeln!(out, "# records by slot:");
    for (slot, count) in &by_slot {
        let _ = writeln!(out, "#   slot {slot}: {count}");
    }
    let _ = out.flush();
    ExitCode::SUCCESS
}

//! Scan every record and report the totals, to check the ones in `meta`.
//!
//! This exists because the startup check that decides whether a store is
//! bootable compares the bank snapshot's capitalization against the store's
//! **incrementally maintained** total, not against the records. The fast path
//! answers from four meta keys in 11 seconds; a scan of 1.23 billion records
//! takes about 37 minutes, so nothing on the startup path ever looks.
//!
//! On 2026-12-04 a node refused to start on an 0.78 SOL mismatch:
//!
//! ```text
//! capitalization mismatch: expected: 638649914516596004,
//!                          calculated: 638649913731801001
//! ```
//!
//! The `calculated` side came from `meta`. Whether the records agree with it
//! is the whole question: if they do, the store's contents really are from a
//! different moment than its checkpoint and it has to be re-bootstrapped; if
//! they do not, the records are fine and only the running totals drifted,
//! which is repairable without discarding 196 GB. There was no way to ask.
//!
//! Read-only, like `store-meta`, so it is safe to run against a store a
//! validator still holds. It writes nothing.

use libmdbx::{Database, DatabaseOptions, Mode, NoWriteMap, PageSize};
use state_store::codec;
use std::path::PathBuf;

const TABLE_META: &str = "meta";
const TABLE_ACCOUNTS: &str = "accounts";

const META_CAPITALIZATION: &[u8] = b"capitalization";
const META_ACCOUNTS_DATA_LEN: &[u8] = b"accounts_data_len";
const META_LIVE_ACCOUNTS: &[u8] = b"live_accounts";
const META_CHECKPOINT_SLOT: &[u8] = b"checkpoint_slot";

fn main() {
    let mut args = std::env::args().skip(1);
    let mut path: Option<PathBuf> = None;
    let mut every = 50_000_000u64;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--store" => path = args.next().map(PathBuf::from),
            "--progress-every" => {
                every = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(50_000_000)
            }
            "-h" | "--help" => {
                eprintln!("usage: store-scan --store <dir> [--progress-every N]");
                eprintln!();
                eprintln!("Scans every record and compares the totals against meta.");
                eprintln!("Read-only: safe against a store a validator has open.");
                eprintln!("Takes ~37 minutes on a 1.2-billion-record store.");
                return;
            }
            other => {
                eprintln!("unexpected argument {other}");
                std::process::exit(2);
            }
        }
    }
    let Some(path) = path else {
        eprintln!("--store is required");
        std::process::exit(2);
    };

    let options = DatabaseOptions {
        page_size: Some(PageSize::Set(4096)),
        max_tables: Some(8),
        mode: Mode::ReadOnly,
        ..Default::default()
    };
    let db: Database<NoWriteMap> = match Database::open_with_options(&path, options) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("cannot open {}: {e}", path.display());
            std::process::exit(1);
        }
    };

    let txn = db.begin_ro_txn().expect("read transaction");
    let meta = txn.open_table(Some(TABLE_META)).expect("meta table");
    let u64_of = |k: &[u8]| -> Option<u64> {
        txn.get::<Vec<u8>>(&meta, k)
            .ok()
            .flatten()
            .and_then(|v| v.try_into().ok())
            .map(u64::from_le_bytes)
    };
    let stored_cap = u64_of(META_CAPITALIZATION);
    let stored_len = u64_of(META_ACCOUNTS_DATA_LEN);
    let stored_live = u64_of(META_LIVE_ACCOUNTS);

    println!("store:      {}", path.display());
    println!("checkpoint: {:?}", u64_of(META_CHECKPOINT_SLOT));
    println!("scanning; this is a full pass over every record");

    let accounts = txn
        .open_table(Some(TABLE_ACCOUNTS))
        .expect("accounts table");
    let mut cursor = txn.cursor(&accounts).expect("cursor");

    let started = std::time::Instant::now();
    let mut rows = 0u64;
    let mut live = 0u64;
    let mut zero_lamport = 0u64;
    let mut cap = 0u128;
    let mut data_len = 0u128;
    let mut undecodable = 0u64;

    for row in cursor.iter_start::<Vec<u8>, Vec<u8>>() {
        let (key, value) = match row {
            Ok(r) => r,
            Err(e) => {
                eprintln!("cursor failed after {rows} rows: {e}");
                std::process::exit(1);
            }
        };
        rows += 1;
        let Ok(k): Result<[u8; 32], _> = key.as_slice().try_into() else {
            undecodable += 1;
            continue;
        };
        match codec::decode(k, &value) {
            Ok(rec) => {
                // The same predicate the store's own scan uses: lamports
                // decide liveness, and a zero-lamport row should not exist at
                // all because the write path deletes instead of storing one.
                if rec.lamports == 0 {
                    zero_lamport += 1;
                } else {
                    live += 1;
                    cap += u128::from(rec.lamports);
                    data_len += rec.data.len() as u128;
                }
            }
            Err(_) => undecodable += 1,
        }
        if every > 0 && rows % every == 0 {
            println!(
                "  {rows} rows, {:.0}s elapsed, cap so far {cap}",
                started.elapsed().as_secs_f64()
            );
        }
    }

    println!();
    println!(
        "scanned {rows} rows in {:.0}s",
        started.elapsed().as_secs_f64()
    );
    println!("  undecodable        {undecodable}");
    println!("  zero-lamport rows  {zero_lamport}");
    println!();

    let report = |label: &str, scanned: u128, stored: Option<u64>| {
        print!("  {label:<18} scanned {scanned}");
        match stored {
            Some(s) => {
                let d = scanned as i128 - i128::from(s);
                if d == 0 {
                    println!("   meta {s}   AGREE");
                } else {
                    println!("   meta {s}   DRIFT {d:+}");
                }
            }
            None => println!("   meta ABSENT"),
        }
    };
    report("capitalization", cap, stored_cap);
    report("accounts_data_len", data_len, stored_len);
    report("live_accounts", u128::from(live), stored_live);

    println!();
    match stored_cap {
        Some(s) if u128::from(s) == cap => println!(
            "The records agree with meta. If a bank refused this store, the \
             store's contents really are from a different moment than its \
             checkpoint."
        ),
        Some(_) => println!(
            "The records DISAGREE with meta. The running totals drifted; the \
             records themselves may be sound, and repairing the totals is \
             cheaper than re-bootstrapping."
        ),
        None => {}
    }
}

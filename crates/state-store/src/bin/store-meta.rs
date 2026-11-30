//! Dump a store's meta table, read-only, while the validator still holds it.
//!
//! This exists because the fast path in `bootstrap_info` has exactly four
//! preconditions -- the owner claim and three running totals -- and when it
//! declines, the node silently pays a full scan instead: 2,226 s on a 188 GB
//! store, 6,269 s on a 387 GB one. Which precondition failed is a four-key
//! question, and until now there was no way to ask it: `StateStore::open` is
//! read-write only, so no tool could look while the node was running, and
//! stopping the node to look changes the thing being measured.
//!
//! Opened with `Mode::ReadOnly`, so MDBX allows it alongside the writer. It
//! writes nothing and takes no lock a reader would not take.
//!
//! The owner claim is the interesting one. `narrow_owner_claim` deletes it
//! when a write maintained no owner's index, and the claim is what the fast
//! path checks *first* -- so a store can hold all three totals, correct to the
//! byte, and still rescan because the claim went missing.

use libmdbx::{Database, DatabaseOptions, Mode, NoWriteMap, PageSize};
use std::path::PathBuf;

const TABLE_META: &str = "meta";
const TABLE_OWNER_INDEX: &str = "owner_index";
const TABLE_ACCOUNTS: &str = "accounts";

fn main() {
    let mut args = std::env::args().skip(1);
    let mut path: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--store" => path = args.next().map(PathBuf::from),
            "-h" | "--help" => {
                eprintln!("usage: store-meta --store <dir>");
                eprintln!();
                eprintln!("Prints the meta keys the startup fast path depends on.");
                eprintln!("Read-only: safe to run against a store a validator has open.");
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

    let get = |k: &[u8]| -> Option<Vec<u8>> { txn.get::<Vec<u8>>(&meta, k).ok().flatten() };
    let u64_of = |k: &[u8]| -> Option<u64> {
        get(k).and_then(|v| v.try_into().ok()).map(u64::from_le_bytes)
    };

    println!("store: {}", path.display());
    println!();

    // The three running totals. Absent means unknown, not zero -- that
    // distinction is the whole reason `read_total` returns an Option.
    let mut missing: Vec<&str> = Vec::new();
    for (label, key) in [
        ("capitalization", &b"capitalization"[..]),
        ("accounts_data_len", &b"accounts_data_len"[..]),
        ("live_accounts", &b"live_accounts"[..]),
    ] {
        match u64_of(key) {
            Some(v) => println!("  {label:<20} {v}"),
            None => {
                println!("  {label:<20} ABSENT");
                missing.push(label);
            }
        }
    }

    // The owner claim: what the store says its owner index actually covers,
    // for every record in it.
    let owners = get(b"indexed_owners");
    match &owners {
        Some(bytes) if !bytes.is_empty() => {
            println!("  {:<20} {} owner(s)", "indexed_owners", bytes.len() / 32);
            for c in bytes.chunks_exact(32) {
                println!("  {:<20} {}", "", bs58::encode(c).into_string());
            }
        }
        _ => {
            println!("  {:<20} ABSENT", "indexed_owners");
            missing.push("indexed_owners");
        }
    }

    println!();
    match u64_of(b"checkpoint_slot") {
        Some(v) => println!("  {:<20} {v}", "checkpoint_slot"),
        None => println!("  {:<20} ABSENT", "checkpoint_slot"),
    }
    match u64_of(b"schema_version") {
        Some(v) => println!("  {:<20} {v}", "schema_version"),
        None => println!("  {:<20} ABSENT", "schema_version"),
    }
    match get(b"accounts_lt_hash") {
        Some(v) => println!("  {:<20} {} bytes", "accounts_lt_hash", v.len()),
        None => println!("  {:<20} ABSENT", "accounts_lt_hash"),
    }

    // Counting the owner index matters independently of the claim: a claim
    // that survived while the index was never populated would let the fast
    // path answer with empty owner lists, and Agave builds the stakes cache
    // from those.
    if let Ok(oi) = txn.open_table(Some(TABLE_OWNER_INDEX)) {
        if let Ok(stat) = txn.table_stat(&oi) {
            println!("  {:<20} {} entries", "owner_index", stat.entries());
        }
    }
    if let Ok(acc) = txn.open_table(Some(TABLE_ACCOUNTS)) {
        if let Ok(stat) = txn.table_stat(&acc) {
            println!("  {:<20} {} records", "accounts", stat.entries());
        }
    }

    println!();
    if missing.is_empty() {
        println!("fast path: SATISFIED -- startup answers from metadata");
    } else {
        println!(
            "fast path: DECLINES -- missing {}. Startup will pay a full scan.",
            missing.join(", ")
        );
    }
}

//! Does the store's own lattice hash agree with what a validator computed?
//!
//! This exists for one question. A bank hash mismatch has four possible
//! causes -- the parent bank hash, the signature count, the last blockhash,
//! and the accounts lattice hash -- and the first three can be checked against
//! the cluster directly from `getBlock`. The fourth cannot: no RPC serves a
//! bank hash or a lattice hash, so the only way to attribute a divergence to
//! the store or away from it is to recompute the delta from the store's own
//! records.
//!
//! The method relies on an invariant the store already has a test for
//! (`the_incremental_hash_equals_a_full_rescan`): `put` maintains the lattice
//! hash incrementally, subtracting the record it replaces and adding the new
//! one. So applying a slot's writes to a store positioned at that slot's
//! parent reproduces exactly the delta a validator would have computed *if it
//! read the same previous versions*. Agreement therefore clears the store and
//! points at the parent hash; disagreement means the validator read previous
//! versions the store does not hold, and the per-account output says which.
//!
//! ```bash
//! lt-hash-check --store <dir> --writes <file> --slot <n>
//! ```
//!
//! `--writes` is the slot's post-state, one account per line:
//!
//! ```text
//! <pubkey-base58> <lamports> <owner-base58> <0|1 executable> <data-hex>
//! ```
//!
//! which is what Agave's own `bank_hash_details` JSON holds, with its base64
//! decoded. Decoding happens outside: this tool is run against a store, and a
//! base64 decoder is not worth a dependency in the crate that holds the store.
//!
//! **Run it against a copy.** It writes. On ZFS a snapshot and clone of the
//! dataset is instant and costs only what diverges, which for one slot is
//! nothing:
//!
//! ```bash
//! zfs snapshot data/solana@before && zfs clone data/solana@before data/solana-probe
//! ```

use {
    state_store::{StateStore, StoreConfig},
    std::{path::PathBuf, process::ExitCode},
};

struct Args {
    store: PathBuf,
    writes: PathBuf,
    slot: u64,
    active_accounts: usize,
    record_capacity: Option<usize>,
    verbose: bool,
}

fn usage() -> &'static str {
    "\
lt-hash-check --store <dir> --writes <file> --slot <n> [options]

  --store <dir>             The store to apply the writes to. WRITTEN TO:
                            use a copy, or a ZFS clone.
  --writes <file>           The slot's post-state, one account per line:
                            <pubkey> <lamports> <owner> <0|1> <data-hex>
  --slot <n>                The slot being applied; the store is flushed
                            through it, which is what moves the checkpoint.
  --active-accounts <n>     RAM tier size. Default 8388608.
  --record-capacity <n>     Record slab size. Default 2x active-accounts.
  --verbose                 Print each account whose previous version the
                            store did not hold, which is the interesting set
                            when the hashes disagree.
"
}

fn parse() -> Result<Args, String> {
    let mut store = None;
    let mut writes = None;
    let mut slot = None;
    let mut active_accounts = 8_388_608usize;
    let mut record_capacity = None;
    let mut verbose = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--store" => store = Some(PathBuf::from(value("--store")?)),
            "--writes" => writes = Some(PathBuf::from(value("--writes")?)),
            "--slot" => {
                slot = Some(
                    value("--slot")?
                        .parse()
                        .map_err(|e| format!("--slot: {e}"))?,
                )
            }
            "--active-accounts" => {
                active_accounts = value("--active-accounts")?
                    .parse()
                    .map_err(|e| format!("--active-accounts: {e}"))?
            }
            "--record-capacity" => {
                record_capacity = Some(
                    value("--record-capacity")?
                        .parse()
                        .map_err(|e| format!("--record-capacity: {e}"))?,
                )
            }
            "--verbose" => verbose = true,
            "-h" | "--help" => return Err("help".to_string()),
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    Ok(Args {
        store: store.ok_or("--store is required")?,
        writes: writes.ok_or("--writes is required")?,
        slot: slot.ok_or("--slot is required")?,
        active_accounts,
        record_capacity,
        verbose,
    })
}

fn key32(s: &str, what: &str) -> Result<[u8; 32], String> {
    let mut out = [0u8; 32];
    match bs58::decode(s).onto(&mut out) {
        Ok(32) => Ok(out),
        _ => Err(format!("{what} {s} is not a 32-byte base58 key")),
    }
}

fn unhex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("data hex has an odd length".to_string());
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in b.chunks(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| format!("bad hex digit {:?}", pair[0] as char))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| format!("bad hex digit {:?}", pair[1] as char))?;
        out.push((hi * 16 + lo) as u8);
    }
    Ok(out)
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(e) if e == "help" => {
            print!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };

    let text = match std::fs::read_to_string(&args.writes) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: cannot read {:?}: {e}", args.writes);
            return ExitCode::from(2);
        }
    };

    let mut store = match StateStore::open(
        &args.store,
        StoreConfig {
            active_accounts: args.active_accounts,
            record_capacity: args
                .record_capacity
                .unwrap_or(args.active_accounts.saturating_mul(2)),
            ..StoreConfig::default()
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot open the store at {:?}: {e}", args.store);
            return ExitCode::FAILURE;
        }
    };

    let before_checkpoint = match store.checkpoint() {
        Ok(c) => c.map(|c| c.slot),
        Err(e) => {
            eprintln!("error: cannot read the checkpoint: {e}");
            return ExitCode::FAILURE;
        }
    };
    let before = store.lt_hash_checksum().to_string();
    println!("checkpoint before   {before_checkpoint:?}");
    println!("lt_hash before      {before}");

    // Each line is one account's post-state. The store's own `put` does the
    // delta: it subtracts the record it replaces and adds this one, so the
    // previous versions used are the store's, which is the whole point.
    let mut applied = 0usize;
    let mut closed = 0usize;
    let mut no_previous = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            eprintln!("error: line {}: expected at least 4 fields", n + 1);
            return ExitCode::from(2);
        }
        let key = match key32(f[0], "pubkey") {
            Ok(k) => k,
            Err(e) => {
                eprintln!("error: line {}: {e}", n + 1);
                return ExitCode::from(2);
            }
        };
        let lamports: u64 = match f[1].parse() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("error: line {}: lamports: {e}", n + 1);
                return ExitCode::from(2);
            }
        };
        let owner = match key32(f[2], "owner") {
            Ok(k) => k,
            Err(e) => {
                eprintln!("error: line {}: {e}", n + 1);
                return ExitCode::from(2);
            }
        };
        let executable = f[3] == "1";
        let data = match f.get(4) {
            None => Vec::new(),
            Some(h) => match unhex(h) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("error: line {}: {e}", n + 1);
                    return ExitCode::from(2);
                }
            },
        };

        // Whether the store held a previous version is the diagnostic that
        // matters when the hashes disagree: an account the store thinks is new
        // but which was live on chain is a previous version the validator
        // subtracted and the store did not.
        if args.verbose {
            match store.get_uncached(&key) {
                Ok(None) => no_previous.push(f[0].to_string()),
                Ok(Some(_)) => {}
                Err(e) => {
                    eprintln!("error: line {}: reading the previous version: {e}", n + 1);
                    return ExitCode::FAILURE;
                }
            }
        }

        if lamports == 0 {
            closed += 1;
        }
        let record = colored_index::AccountRecord {
            pre_image: colored_index::PreImage::Unknown,
            key,
            lamports,
            owner,
            executable,
            // Not hashed by the lattice hash, so it cannot affect the result.
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(data),
            slot: args.slot,
        };
        if let Err(e) = store.put(record) {
            eprintln!("error: line {}: put failed: {e}", n + 1);
            return ExitCode::FAILURE;
        }
        applied += 1;
    }

    if let Err(e) = store.flush(args.slot) {
        eprintln!("error: flush failed: {e}");
        return ExitCode::FAILURE;
    }

    let after = store.lt_hash_checksum().to_string();
    println!("applied             {applied} accounts ({closed} closed)");
    println!("lt_hash after       {after}");
    if args.verbose {
        println!(
            "no previous version {} accounts the store did not hold",
            no_previous.len()
        );
        for k in no_previous.iter().take(40) {
            println!("   {k}");
        }
    }
    println!();
    println!("Compare `lt_hash after` with the validator's");
    println!("accounts_lt_hash_checksum for the same slot:");
    println!("  equal     -> the validator's delta matches the store's records, so the");
    println!("               lattice hash is not where the bank hash diverged.");
    println!("  different -> the validator read previous versions the store does not");
    println!("               hold; --verbose lists the accounts with no previous version.");
    ExitCode::SUCCESS
}

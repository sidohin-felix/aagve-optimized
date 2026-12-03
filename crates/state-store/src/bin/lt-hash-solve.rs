//! Search for the single-account mistake that explains a bank hash mismatch.
//!
//! A bank hash is `sha256(sha256(parent || signature_count || blockhash) ||
//! lt_hash_bytes)`, and three of those four inputs can be checked against the
//! cluster from `getBlock`. The fourth cannot: no RPC serves a lattice hash.
//!
//! But the lattice hash is a *group*. Accounts mix in and out by addition, so
//! a wrong total that is wrong by exactly one account can be corrected by
//! mixing that account back in or out -- and the corrected total can be
//! checked, because the cluster's bank hash is known from the finalization
//! certificate in the panic message. That turns "which account did we get
//! wrong" from an unanswerable question into a search over a few thousand
//! candidates.
//!
//! This emits the candidates. It does not hash them: the bank hash needs
//! SHA-256 and this crate holds a store, not a hasher, so the caller scores
//! the output. Each line is `<label>\t<lt_hash_hex>`, and the `ours` line is
//! the uncorrected total -- its bank hash must equal the one the validator
//! logged, or the model is wrong and no other line means anything.
//!
//! ```bash
//! lt-hash-solve --store <clone> --writes <post-state> --slot <n> --out cands.txt
//! ```
//!
//! **Run it against a copy.** It writes to the store. A ZFS clone is instant.
//!
//! The hypotheses, per account written in the slot:
//!
//! * `unwritten`   -- the slot should not have touched this account at all.
//! * `no_subtract` -- its previous version should not have been mixed out
//!                    (the store had one; the cluster's didn't, or differed).
//! * `no_add`      -- its new version should not have been mixed in.
//!
//! and, for keys passed via `--also-remove`, accounts the cluster changed but
//! this slot never wrote:
//!
//! * `remove`      -- we kept a version the cluster had removed.
//!
//! A hit names the account and the nature of the error together. No hit is
//! also a result: the error is then not a single-account one, and spending
//! more time on single-account theories is wasted.

use {
    accounts_lt_hash::{LtHash, encode, record_lt_hash},
    colored_index::AccountRecord,
    state_store::{StateStore, StoreConfig},
    std::{
        io::Write,
        path::PathBuf,
        process::ExitCode,
    },
};

struct Args {
    store: PathBuf,
    writes: PathBuf,
    slot: u64,
    out: PathBuf,
    also_remove: Option<PathBuf>,
    active_accounts: usize,
    record_capacity: Option<usize>,
}

fn usage() -> &'static str {
    "\
lt-hash-solve --store <dir> --writes <file> --slot <n> --out <file> [options]

  --store <dir>             Store positioned at the slot's PARENT. WRITTEN TO:
                            use a copy or a ZFS clone.
  --writes <file>           The slot's post-state, one account per line:
                            <pubkey> <lamports> <owner> <0|1> <data-hex>
  --slot <n>                The slot being applied.
  --out <file>              Candidate lattice hashes, <label>\\t<hex> per line.
  --also-remove <file>      Base58 pubkeys, one per line: accounts the cluster
                            changed that this slot did not write. Each gets a
                            `remove` candidate.
  --active-accounts <n>     RAM tier size. Default 8388608.
  --record-capacity <n>     Record slab size. Default 2x active-accounts.
"
}

fn parse() -> Result<Args, String> {
    let mut store = None;
    let mut writes = None;
    let mut slot = None;
    let mut out = None;
    let mut also_remove = None;
    let mut active_accounts = 8_388_608usize;
    let mut record_capacity = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--store" => store = Some(PathBuf::from(value("--store")?)),
            "--writes" => writes = Some(PathBuf::from(value("--writes")?)),
            "--out" => out = Some(PathBuf::from(value("--out")?)),
            "--also-remove" => also_remove = Some(PathBuf::from(value("--also-remove")?)),
            "--slot" => {
                slot = Some(value("--slot")?.parse().map_err(|e| format!("--slot: {e}"))?)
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
            "-h" | "--help" => return Err("help".to_string()),
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    Ok(Args {
        store: store.ok_or("--store is required")?,
        writes: writes.ok_or("--writes is required")?,
        slot: slot.ok_or("--slot is required")?,
        out: out.ok_or("--out is required")?,
        also_remove,
        active_accounts,
        record_capacity,
    })
}

fn key32(s: &str) -> Result<[u8; 32], String> {
    let mut out = [0u8; 32];
    match bs58::decode(s).onto(&mut out) {
        Ok(32) => Ok(out),
        _ => Err(format!("{s} is not a 32-byte base58 key")),
    }
}

fn unhex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("data hex has an odd length".to_string());
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in b.chunks(2) {
        let hi = (pair[0] as char).to_digit(16).ok_or("bad hex digit")?;
        let lo = (pair[1] as char).to_digit(16).ok_or("bad hex digit")?;
        out.push((hi * 16 + lo) as u8);
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// One account's before and after, as the slot left it.
struct Written {
    key: [u8; 32],
    base58: String,
    old: LtHash,
    new: LtHash,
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

    println!("lt_hash at the parent  {}", store.lt_hash_checksum());

    // Pass one: read every previous version BEFORE writing anything, because
    // a put would replace the version the next line needs.
    let mut written: Vec<Written> = Vec::new();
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
        let key = match key32(f[0]) {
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
        let owner = match key32(f[2]) {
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

        let old = match store.get_uncached(&key) {
            Ok(Some(rec)) => record_lt_hash(&rec),
            Ok(None) => LtHash::identity(),
            Err(e) => {
                eprintln!("error: line {}: reading the previous version: {e}", n + 1);
                return ExitCode::FAILURE;
            }
        };
        let record = AccountRecord {
            pre_image: colored_index::PreImage::Unknown,
            key,
            lamports,
            owner,
            executable,
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(data),
            slot: args.slot,
        };
        let new = record_lt_hash(&record);
        written.push(Written {
            key,
            base58: f[0].to_string(),
            old,
            new,
        });
        if let Err(e) = store.put(record) {
            eprintln!("error: line {}: put failed: {e}", n + 1);
            return ExitCode::FAILURE;
        }
    }

    if let Err(e) = store.flush(args.slot) {
        eprintln!("error: flush failed: {e}");
        return ExitCode::FAILURE;
    }
    let total = store.lt_hash().clone();
    println!("lt_hash after the slot {}", store.lt_hash_checksum());
    println!("accounts written       {}", written.len());

    let mut f = match std::fs::File::create(&args.out) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: cannot create {:?}: {e}", args.out);
            return ExitCode::FAILURE;
        }
    };
    let mut emit = |label: &str, h: &LtHash| -> std::io::Result<()> {
        writeln!(f, "{label}\t{}", hex(&encode(h)))
    };

    // The uncorrected total. Its bank hash must match the validator's, or
    // nothing below is meaningful.
    let mut count = 0usize;
    if let Err(e) = emit("ours", &total) {
        eprintln!("error: writing candidates: {e}");
        return ExitCode::FAILURE;
    }
    count += 1;

    for w in &written {
        // "this account should not have been touched": put its previous
        // version back and take the new one away.
        let mut c = total.clone();
        c.mix_in(&w.old);
        c.mix_out(&w.new);
        let _ = emit(&format!("unwritten:{}", w.base58), &c);

        // "its previous version should not have been mixed out".
        let mut c = total.clone();
        c.mix_in(&w.old);
        let _ = emit(&format!("no_subtract:{}", w.base58), &c);

        // "its new version should not have been mixed in".
        let mut c = total.clone();
        c.mix_out(&w.new);
        let _ = emit(&format!("no_add:{}", w.base58), &c);
        count += 3;
    }

    // Accounts the cluster changed that this slot never wrote: we may have
    // kept a version the cluster removed.
    if let Some(path) = &args.also_remove {
        let extra = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("error: cannot read {path:?}: {e}");
                return ExitCode::FAILURE;
            }
        };
        let mut tried = 0usize;
        for line in extra.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Ok(key) = key32(line) else { continue };
            if written.iter().any(|w| w.key == key) {
                continue;
            }
            // Read through the store as it now stands; this slot did not
            // touch these, so the value is the parent's.
            let Ok(Some(rec)) = store.get_uncached(&key) else {
                continue;
            };
            let mut c = total.clone();
            c.mix_out(&record_lt_hash(&rec));
            let _ = emit(&format!("remove:{line}"), &c);
            tried += 1;
            count += 1;
        }
        println!("also-remove candidates {tried}");
    }

    if let Err(e) = f.flush() {
        eprintln!("error: flushing {:?}: {e}", args.out);
        return ExitCode::FAILURE;
    }
    println!("candidates written     {count} -> {:?}", args.out);
    println!();
    println!("Score them with the slot's parent hash, signature count and");
    println!("blockhash: bank_hash = sha256(sha256(parent || sigcount_le ||");
    println!("blockhash) || lt_hash_bytes). The `ours` line must reproduce the");
    println!("validator's bank hash; any other line that reproduces the");
    println!("CLUSTER's names the account and the mistake together.");
    ExitCode::SUCCESS
}

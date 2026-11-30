//! Load an extracted snapshot into a state-store, so a node can run
//! authoritative.
//!
//! This is a **prerequisite**, not a diagnostic. In authoritative mode the
//! append-vecs are not the truth: Agave's startup index generation is answered
//! from the store, so a store that has never been bootstrapped answers with an
//! identity hash and a capitalization of zero. The source refuses to serve or
//! be authoritative from such a store, and this is the tool that fixes that.
//!
//! ```bash
//! store-bootstrap --snapshot <extracted-snapshot> --store /data/solana/state-store
//! ```
//!
//! `--snapshot` is a directory containing `accounts/`, or an `accounts/`
//! directory itself — i.e. an *extracted* archive, not the `.tar.zst`.
//!
//! Do not confuse this with the `scan` example, which measures a snapshot
//! **without loading it** and leaves no store behind. Every earlier
//! instruction in this repository pointed at `scan` for bootstrapping; that
//! was wrong, and this binary is what those instructions meant.

use {
    snapshot_reader::Loader,
    state_store::{StateStore, StoreConfig},
    std::{path::PathBuf, process::ExitCode, time::Instant},
};

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

struct Args {
    snapshot: PathBuf,
    incremental: Option<PathBuf>,
    store: PathBuf,
    active_accounts: usize,
    record_capacity: usize,
    streaming: bool,
    bucketed: bool,
    buckets: usize,
    work: Option<PathBuf>,
    expect_hash: Option<String>,
    flush_every: usize,
    indexed_owners: Vec<[u8; 32]>,
}

/// Agave's `INDEX_OWNERS_OF_INTEREST`, re-exported from the store crate.
///
/// It was defined here, in this binary, which is precisely why `follower-up`
/// bootstrapped every production store without an owner index: the list was
/// not reachable from there. The definition now lives beside the claim it has
/// to agree with, and this is a pointer to it.
use state_store::INDEX_OWNERS_OF_INTEREST as DEFAULT_INDEXED_OWNERS;

fn parse_owners(spec: &str) -> Result<Vec<[u8; 32]>, String> {
    let mut out = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let mut key = [0u8; 32];
        match bs58::decode(part).onto(&mut key) {
            Ok(32) => out.push(key),
            _ => return Err(format!("--indexed-owners: {part} is not a 32-byte base58 key")),
        }
    }
    Ok(out)
}

fn usage() -> &'static str {
    "\
store-bootstrap --snapshot <dir> --store <dir> [options]

  --snapshot <dir>          An EXTRACTED snapshot (containing accounts/), or an
                            accounts/ directory. Not a .tar.zst.
  --incremental <dir>       An EXTRACTED incremental snapshot based on the one
                            given to --snapshot. Its storages cover
                            (base_slot, incremental_slot], so loading both
                            leaves the store at the incremental's slot and
                            saves replaying the difference. Pass the
                            INCREMENTAL archive's checksum to --expect-hash:
                            both kinds of archive carry the whole-state
                            accounts lattice hash at their own slot, so it is
                            the pair that gets verified, not the base.
  --store <dir>             Where the MDBX store lives. Created if absent.
  --active-accounts <n>     RAM tier size. Default 8388608.
  --record-capacity <n>     Record slab size. Default 2x active-accounts.
  --flush-every <n>         Records between flushes. Each flush also ages,
                            evicts and reclaims the RAM tier, and those are
                            full table sweeps -- so a larger batch means far
                            fewer sweeps over a long load. Must stay inside
                            --record-capacity. Default 1000000.
  --bucketed                RECOMMENDED for mainnet. Two passes: scatter
                            records into bucket files by the leading bits of
                            the pubkey, then sort each bucket and append. Keeps
                            MDBX appending into filling pages, so the rate does
                            not decay -- measured falling 3.6x in an hour on
                            --streaming. Peak RAM is about total/buckets.
  --buckets <n>             Power of two, default 256. Peak memory is roughly
                            the account data divided by this.
  --work <dir>              Where bucket files go. Default: alongside the store.
  --streaming               Load in slot order without sorting in memory.
                            Bounded RAM, but the insert rate DECAYS as the
                            B-tree grows. Prefer --bucketed.
  --indexed-owners <csv>    Base58 owner ids whose accounts the store keeps an
                            index for. Default: the stake and vote programs,
                            which is what Agave's index generation asks for.
                            A store bootstrapped without them establishes its
                            totals but builds no index, and the first validator
                            start then rescans every record -- 37 minutes on a
                            mainnet store, measured.
  --expect-hash <checksum>  Fail unless the resulting lattice hash equals this.
                            A snapshot archive's filename carries it:
                            snapshot-<slot>-<CHECKSUM>.tar.zst
"
}

fn parse() -> Result<Args, String> {
    let mut snapshot = None;
    let mut incremental = None;
    let mut store = None;
    let mut active_accounts = 8_388_608usize;
    let mut record_capacity = None;
    let mut streaming = false;
    let mut bucketed = false;
    let mut buckets = snapshot_reader::bucketed::DEFAULT_BUCKETS;
    let mut work = None;
    let mut indexed_owners: Option<Vec<[u8; 32]>> = None;
    let mut expect_hash = None;
    let mut flush_every = 1_000_000usize;

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--snapshot" => snapshot = Some(PathBuf::from(value("--snapshot")?)),
            "--incremental" => incremental = Some(PathBuf::from(value("--incremental")?)),
            "--store" => store = Some(PathBuf::from(value("--store")?)),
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
            "--flush-every" => {
                flush_every = value("--flush-every")?
                    .parse()
                    .map_err(|e| format!("--flush-every: {e}"))?
            }
            "--bucketed" => bucketed = true,
            "--buckets" => {
                buckets = value("--buckets")?
                    .parse()
                    .map_err(|e| format!("--buckets: {e}"))?
            }
            "--work" => work = Some(PathBuf::from(value("--work")?)),
            "--streaming" => streaming = true,
            "--expect-hash" => expect_hash = Some(value("--expect-hash")?),
            "--indexed-owners" => {
                indexed_owners = Some(parse_owners(&value("--indexed-owners")?)?)
            }
            "-h" | "--help" => return Err("help".to_string()),
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    Ok(Args {
        snapshot: snapshot.ok_or("--snapshot is required")?,
        incremental,
        store: store.ok_or("--store is required")?,
        record_capacity: record_capacity.unwrap_or(active_accounts.saturating_mul(2)),
        indexed_owners: match indexed_owners {
            Some(owners) => owners,
            None => parse_owners(&DEFAULT_INDEXED_OWNERS.join(","))
                .expect("the built-in owner ids are valid base58"),
        },
        active_accounts,
        streaming,
        bucketed,
        buckets,
        work,
        expect_hash,
        flush_every,
    })
}


/// Remove a store's files, leaving the directory itself.
///
/// Only called on a store this run created, and only when leaving it would be
/// worse than removing it.
/// The name of the in-progress marker. A store carrying this is mid-load.
pub const IN_PROGRESS: &str = ".bootstrap-in-progress";

fn wipe(dir: &std::path::Path) -> std::io::Result<()> {
    for name in ["mdbx.dat", "mdbx.lck", IN_PROGRESS] {
        let p = dir.join(name);
        if p.exists() {
            std::fs::remove_file(&p)?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            if e == "help" {
                print!("{}", usage());
                return ExitCode::SUCCESS;
            }
            eprintln!("error: {e}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };

    if !args.snapshot.exists() {
        eprintln!("error: no such snapshot directory: {:?}", args.snapshot);
        eprintln!("note: this takes an EXTRACTED snapshot, not a .tar.zst archive.");
        return ExitCode::from(2);
    }
    if let Some(inc) = &args.incremental
        && !inc.exists()
    {
        eprintln!("error: no such incremental snapshot directory: {inc:?}");
        eprintln!("note: this takes an EXTRACTED snapshot, not a .tar.zst archive.");
        return ExitCode::from(2);
    }
    // One list, in the order the directories were given. `storage_files_across`
    // sorts by slot, so the order here only decides which directory a refused
    // overlap is reported against.
    let dirs: Vec<PathBuf> = std::iter::once(args.snapshot.clone())
        .chain(args.incremental.clone())
        .collect();
    if let Err(e) = std::fs::create_dir_all(&args.store) {
        eprintln!("error: cannot create {:?}: {e}", args.store);
        return ExitCode::from(2);
    }

    // Refuse to load into a store that already holds state. Loading twice
    // would overwrite records whose newer versions came from replay, which is
    // silent corruption rather than a visible failure.
    let mut store = match StateStore::open(
        &args.store,
        StoreConfig {
            active_accounts: args.active_accounts,
            record_capacity: args.record_capacity,
            // Not `default()`. With no owners configured, `bulk_load`
            // establishes the store's totals and builds no owner index, and
            // the store then looks bootstrapped while being unable to answer
            // the one question startup asks it. The first validator start
            // after such a bootstrap scanned all 1.24 billion records --
            // 37 minutes, measured, on every single bootstrap -- to rebuild
            // what this load could have built as it went.
            //
            // These are Agave's INDEX_OWNERS_OF_INTEREST, which is what
            // `generate_index` asks for, so they are what the store has to
            // cover.
            indexed_owners: args.indexed_owners.clone(),
            ..StoreConfig::default()
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot open the store at {:?}: {e}", args.store);
            return ExitCode::FAILURE;
        }
    };
    match store.checkpoint() {
        Ok(Some(c)) => {
            eprintln!(
                "error: this store already has a checkpoint at slot {}. Bootstrapping \
                 again would overwrite records that replay may have advanced past, \
                 which corrupts silently. Delete {:?} first if that is what you want.",
                c.slot, args.store
            );
            return ExitCode::FAILURE;
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("error: cannot read the store's checkpoint: {e}");
            return ExitCode::FAILURE;
        }
    }

    if let Some(inc) = &args.incremental {
        println!("  with the incremental at {inc:?}");
    }
    println!(
        "bootstrapping {:?}\n  from {:?}\n  RAM tier {} accounts, slab {}, {} load",
        args.store,
        args.snapshot,
        args.active_accounts,
        args.record_capacity,
        if args.bucketed {
            "bucketed"
        } else if args.streaming {
            "streaming"
        } else {
            "sorted"
        },
    );
    println!("  flushing every {} records", args.flush_every);

    // A flush cannot hold more records than the slab, or the load fails with
    // SlabFull before the first flush ever runs -- which is the shape of the
    // bug this flag exists because of.
    if args.flush_every >= args.record_capacity {
        eprintln!(
            "error: --flush-every ({}) must be smaller than --record-capacity ({}), \
             or the RAM tier fills before the first flush.",
            args.flush_every, args.record_capacity
        );
        return ExitCode::from(2);
    }

    // A load flushes periodically, and every flush persists the checkpoint.
    // So a store is checkpointed -- and therefore looks bootstrapped -- from
    // the first flush onwards, long before it is complete. The failure paths
    // below delete it, but that does nothing for the window while a load is
    // still running: anything opening the store during it sees a valid
    // checkpoint at a partial slot. Observed for real at slot 327066037 of
    // 475287653.
    //
    // This marker closes that window. The source refuses a store carrying it.
    if let Err(e) = std::fs::write(args.store.join(IN_PROGRESS), "loading\n") {
        eprintln!("error: cannot write the in-progress marker: {e}");
        return ExitCode::FAILURE;
    }

    let loader = Loader::new().flush_every(args.flush_every);
    let start = Instant::now();
    let report = if args.bucketed {
        if !args.buckets.is_power_of_two() || !(2..=65536).contains(&args.buckets) {
            eprintln!("error: --buckets must be a power of two in 2..=65536");
            return ExitCode::from(2);
        }
        let work = args
            .work
            .clone()
            .unwrap_or_else(|| args.store.join("bootstrap-buckets"));
        println!("  bucketing into {:?} across {} buckets", work, args.buckets);
        snapshot_reader::bucketed::load_bucketed_across(
            &mut store,
            &dirs,
            &work,
            args.buckets,
        )
        .map(|r| {
            println!(
                "  buckets used {}, largest {} records, {} older duplicates dropped",
                r.buckets_used, r.largest_bucket, r.duplicates
            );
            let _ = std::fs::remove_dir_all(&work);
            r.load
        })
    } else if args.streaming {
        loader.load_across(&mut store, &dirs)
    } else {
        loader.load_sorted_in_memory_across(&mut store, &dirs)
    };
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: loading failed: {e}");
            // A partial load is the dangerous outcome, not the visible one.
            // The loader flushes periodically, and a flush persists the
            // checkpoint -- so a load that dies halfway leaves a store that
            // HAS a checkpoint while holding only part of the state. The
            // source accepts any checkpointed store as bootstrapped, so that
            // store would be served from, and be authoritative, over state
            // that was never complete. Nothing downstream could tell.
            //
            // We know we created this store, because the run refused to start
            // against one that already had a checkpoint. So removing it is
            // sound, and leaving it is not.
            drop(store);
            match wipe(&args.store) {
                Ok(()) => eprintln!(
                    "note: removed the partially loaded store at {:?}. A half-loaded \
                     store still carries a checkpoint from the last flush, which would \
                     have been accepted as bootstrapped and served as complete state.",
                    args.store
                ),
                Err(err) => eprintln!(
                    "WARNING: could not remove the partially loaded store at {:?} \
                     ({err}). DELETE IT BY HAND before starting a validator against \
                     it: it carries a checkpoint and would be treated as complete.",
                    args.store
                ),
            }
            // Worth naming, because the bare OS error sends you looking for a
            // permissions or path problem. A running validator creates and
            // deletes storage files continuously as it flushes, shrinks and
            // cleans, so the file list goes stale while it is being read.
            let text = e.to_string();
            if text.contains("No such file or directory") {
                eprintln!(
                    "\nnote: a storage file disappeared while being read. That is what \
                     a RUNNING validator does to its own accounts directory -- it \
                     creates and removes append-vecs as it flushes and cleans. Stop \
                     the validator before bootstrapping from its accounts directory, \
                     or point --snapshot at an extracted archive, which does not change \
                     under you."
                );
            }
            return ExitCode::FAILURE;
        }
    };
    let secs = start.elapsed().as_secs_f64();

    let checksum = store.lt_hash_checksum().to_string();
    println!(
        "loaded {} records from {} files in {:.1}s ({:.0} records/s)\n  \
         {} of account data, {} dead, {} flushes, highest slot {}\n  \
         lattice hash {}",
        report.records,
        report.files,
        secs,
        report.records as f64 / secs.max(1e-9),
        human(report.data_bytes as u64),
        report.dead,
        report.flushes,
        report.highest_slot,
        checksum,
    );

    match store.checkpoint() {
        Ok(Some(c)) => println!("  checkpoint slot {}", c.slot),
        Ok(None) => {
            eprintln!(
                "error: the load left no checkpoint, so the source would still refuse \
                 to serve. This is a bug, not a configuration problem."
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("error: cannot read the checkpoint back: {e}");
            return ExitCode::FAILURE;
        }
    }

    if let Some(expected) = &args.expect_hash {
        if &checksum != expected {
            eprintln!(
                "error: lattice hash mismatch.\n  expected {expected}\n  got      {checksum}\n\
                 The store does not hold the state that snapshot describes."
            );
            // Same reasoning as a failed load: it has a checkpoint, so it
            // would be accepted as complete. "Do not run authoritative
            // against it" was advice; removing it is enforcement.
            drop(store);
            match wipe(&args.store) {
                Ok(()) => eprintln!("note: removed the store, since its contents are wrong."),
                Err(err) => eprintln!(
                    "WARNING: could not remove {:?} ({err}). DELETE IT BY HAND.",
                    args.store
                ),
            }
            return ExitCode::FAILURE;
        }
        println!("  hash matches --expect-hash");
    } else {
        println!(
            "note: pass --expect-hash <checksum from the archive filename> to have this \
             verified rather than merely reported."
        );
    }

    // Only now is the store complete, so only now does the marker come off.
    if let Err(e) = std::fs::remove_file(args.store.join(IN_PROGRESS)) {
        eprintln!(
            "error: the load succeeded but the in-progress marker could not be \
             removed ({e}). The source will keep refusing this store until \
             {:?} is deleted.",
            args.store.join(IN_PROGRESS)
        );
        return ExitCode::FAILURE;
    }
    println!("\ndone. The source will now accept SERVE and AUTHORITATIVE for this store.");
    ExitCode::SUCCESS
}

//! Measure a snapshot's accounts without loading them into a store.
//!
//! ```bash
//! cargo run --release --example scan -p snapshot-reader -- <snapshot-dir> [--hash]
//! ```
//!
//! `<snapshot-dir>` is an extracted snapshot (containing `accounts/`) or an
//! `accounts/` directory itself. Loading mainnet into MDBX needs room for the
//! state; measuring it needs none, which is what makes this the first thing to
//! run against a real snapshot.
//!
//! What it answers: how many accounts there really are, how large their data
//! really is, and therefore what the store would cost -- the numbers the
//! design has so far been extrapolating from a churn script.

use {
    snapshot_reader::scan::{BUCKETS, ScanReport, scan},
    std::time::Instant,
};

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.2} {}", UNITS[u])
}

fn report(r: &ScanReport, elapsed: f64) {
    println!("\nfiles                {:>16}", r.files);
    println!("records              {:>16}", r.records);
    println!(
        "  closed (0 lamports){:>16}  ({:.2}%)",
        r.dead,
        100.0 * r.dead as f64 / r.records.max(1) as f64
    );
    println!(
        "  executable         {:>16}  ({:.4}%)",
        r.executable,
        100.0 * r.executable as f64 / r.records.max(1) as f64
    );
    println!("account data         {:>16}", human(r.data_bytes));
    println!("on disk in appendvecs{:>16}", human(r.stored_bytes));
    println!(
        "  overhead           {:>16}  ({:.1}% of the files)",
        human(r.stored_bytes.saturating_sub(r.data_bytes)),
        100.0 * (r.stored_bytes.saturating_sub(r.data_bytes)) as f64 / r.stored_bytes.max(1) as f64
    );
    println!("mean data length     {:>16.1} B", r.mean_data_len());
    println!("largest account      {:>16}", human(r.largest_data as u64));
    println!("highest slot         {:>16}", r.highest_slot);
    println!("total lamports       {:>16}", r.lamports);
    println!(
        "\nstore value bytes    {:>16}  (data + 50 B header, key held by the index)",
        human(r.store_value_bytes())
    );

    println!("\ndata size distribution:");
    for (i, low) in BUCKETS.iter().enumerate() {
        let high = BUCKETS.get(i + 1);
        let label = match high {
            Some(h) if *low == 0 => format!("0 (lamports only) ..<{h}"),
            Some(h) => format!("{low} ..<{h}"),
            None => format!("{low} +"),
        };
        let n = r.histogram[i];
        if n == 0 {
            continue;
        }
        println!(
            "  {label:<24} {n:>14}  ({:>6.2}%)",
            100.0 * n as f64 / r.records.max(1) as f64
        );
    }

    println!(
        "\nscanned in {elapsed:.1} s ({:.0} accounts/s)",
        r.records as f64 / elapsed.max(1e-9)
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next() else {
        eprintln!("usage: scan <snapshot-dir> [--hash]");
        std::process::exit(2);
    };
    let with_hash = args.any(|a| a == "--hash");

    let started = Instant::now();
    let result = scan(&dir, with_hash, |partial| {
        eprintln!(
            "  .. {} records, {} of data, {:.0}/s",
            partial.records,
            human(partial.data_bytes),
            partial.records as f64 / started.elapsed().as_secs_f64().max(1e-9)
        );
    });

    match result {
        Ok((r, hash)) => {
            report(&r, started.elapsed().as_secs_f64());
            if let Some(hash) = hash {
                println!("\naccounts lattice hash checksum: {}", hash.checksum());
                println!(
                    "  (this is the hash of every record read, so it equals the state's\n   \
                     hash only if each pubkey appeared once -- load into a store to be sure)"
                );
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

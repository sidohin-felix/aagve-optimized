//! What the shadow store costs in RAM, so "will it run on N GB" has an answer.
//!
//! ```bash
//! cargo run --release --example budget -p shadow-store -- [accounts] [mean_data_bytes]
//! ```
//!
//! # The thing this makes visible
//!
//! The plugin never evicts. It calls `StateStore::maintain`, which reclaims
//! records displaced by an overwrite and grows the index, but a clean flushed
//! record stays resident. So the RAM tier holds **every distinct account
//! written since the plugin started**, not a working set, and it grows until
//! `record_capacity` is exhausted — at which point the store reports
//! `RamFull`, the plugin declares itself untrustworthy and stops.
//!
//! That is fine for a development cluster and wrong for a long mainnet run.
//! The numbers below are what decides when it becomes wrong.

use {
    colored_index::{AccountRecord, ColoredIndex, RecordSlab},
    std::mem::size_of,
};

fn human(bytes: usize) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.2} {}", UNITS[u])
}

/// Measured, not assumed: ask the real types.
fn index_bytes(active: usize) -> usize {
    ColoredIndex::with_capacity(active).memory_bytes()
}

fn slab_bytes(capacity: usize) -> usize {
    RecordSlab::<AccountRecord>::with_capacity(capacity).memory_bytes()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let accounts: usize = args
        .next()
        .and_then(|a| a.parse().ok())
        .unwrap_or(2_000_000);
    let mean_data: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(165);

    println!(
        "size_of::<AccountRecord>() = {} B",
        size_of::<AccountRecord>()
    );
    println!("one index entry            = 8 B");
    println!(
        "  (the record carries the slot it was last written at, which is what \n            lets the store answer Agave's (account, slot) read)"
    );
    println!(
        "assumed mean account data  = {mean_data} B  \
         (NOT measured on mainnet -- see docs/snapshot-bootstrap.md)\n"
    );

    println!(
        "{:>14}  {:>12}  {:>12}  {:>12}  {:>12}",
        "accounts", "index", "slab", "account data", "total"
    );
    for n in [100_000usize, 1_000_000, 5_000_000, 10_000_000, 50_000_000] {
        let idx = index_bytes(n);
        let slab = slab_bytes(n);
        let data = n * mean_data;
        println!(
            "{:>14}  {:>12}  {:>12}  {:>12}  {:>12}",
            n,
            human(idx),
            human(slab),
            human(data),
            human(idx + slab + data)
        );
    }

    println!("\nfor the requested {accounts} accounts:");
    let idx = index_bytes(accounts);
    let slab = slab_bytes(accounts);
    let data = accounts * mean_data;
    println!("  index         {}", human(idx));
    println!("  record slab   {}", human(slab));
    println!("  account data  {}", human(data));
    println!("  subtotal      {}", human(idx + slab + data));

    for limit in [2_000_000usize, 200_000] {
        let pending = limit * (size_of::<AccountRecord>() + mean_data);
        println!(
            "  pending buffer at max_buffered_records={limit:<9} {}",
            human(pending)
        );
    }

    println!(
        "\nMDBX is opened NoWriteMap, so the store on disk costs page cache\n\
         rather than anonymous memory -- reclaimable, and not in this budget.\n"
    );
    println!(
        "The ceiling is record_capacity: RecordSlab's capacity is fixed at\n\
         construction and cannot grow, so a run ends -- as an UNTRUSTED verdict,\n\
         not a crash -- once that many distinct accounts have been written. At\n\
         mainnet's measured churn of ~50,000 distinct accounts per 150 slots\n\
         (docs/colored-pointers-measurements.md), a 2,097,152-record slab is on\n\
         the order of an hour of wall time."
    );
}

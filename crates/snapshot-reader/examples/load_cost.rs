//! What it costs to put a snapshot's worth of accounts into the store.
//!
//! ```bash
//! cargo run --release --example load_cost -p snapshot-reader -- [accounts]
//! ```
//!
//! # What is measured and what is assumed
//!
//! **Measured:** the bytes MDBX ends up occupying per account, and the rate at
//! which accounts can be written, for the two paths a bootstrap can take.
//!
//! **Assumed:** the population. The size mix below is a guess at mainnet's
//! shape, not a measurement of it — nothing here has yet read a real mainnet
//! snapshot, and `examples/scan.rs` is the thing to run when one is available.
//! So treat the bytes-per-account figure as a function of this mix, and
//! recompute it from a real scan's histogram before trusting it.
//!
//! # The two paths, and why they differ
//!
//! * **`bulk_load`** appends in key order. MDBX fills leaf pages instead of
//!   splitting them, which is the cheapest way to build the tree — but it
//!   requires the input sorted by key, and a snapshot's accounts arrive sorted
//!   by *slot*. A real bootstrap would have to sort externally first.
//! * **`put` + `flush`**, which is what [`Loader`](snapshot_reader::Loader)
//!   does, takes accounts in slot order so that later slots overwrite earlier
//!   ones. Correct without a pre-sort, but every flush is a batch of random
//!   inserts into the tree.

use {
    colored_index::{AccountRecord, Pubkey},
    state_store::{StateStore, StoreConfig},
    std::time::Instant,
};

/// (data length, share of accounts). Assumed, not measured — see the module docs.
const MIX: [(usize, f64); 6] = [
    (0, 0.45),   // lamport-only system accounts
    (128, 0.10), // small program state
    (165, 0.35), // SPL token account
    (256, 0.05),
    (1_024, 0.04),
    (4_096, 0.01),
];

fn key(n: u64) -> Pubkey {
    // Spread keys the way real pubkeys are spread: uniformly, so the tree is
    // built from random insertions unless the caller sorts.
    let mut k = [0u8; 32];
    let mut h = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 29;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 32;
    k[0..8].copy_from_slice(&h.to_le_bytes());
    k[8..16].copy_from_slice(&h.rotate_left(23).to_le_bytes());
    k[16..24].copy_from_slice(&h.rotate_left(41).to_le_bytes());
    k[24..32].copy_from_slice(&n.to_le_bytes());
    k
}

fn data_len(n: u64) -> usize {
    // Deterministic draw from MIX.
    let x = (n.wrapping_mul(2_654_435_761) % 10_000) as f64 / 10_000.0;
    let mut acc = 0.0;
    for (len, share) in MIX {
        acc += share;
        if x < acc {
            return len;
        }
    }
    MIX[0].0
}

fn record(n: u64) -> AccountRecord {
    let len = data_len(n);
    AccountRecord {
        pre_image: colored_index::PreImage::Unknown,
        slot: 0,
        key: key(n),
        lamports: 1_000_000 + n,
        owner: [0x11; 32],
        executable: false,
        rent_epoch: u64::MAX,
        data: std::sync::Arc::new(vec![(n & 0xff) as u8; len]),
    }
}

fn store_bytes(path: &std::path::Path) -> u64 {
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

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

/// The RAM tier only has to hold a flush batch, not the whole load.
fn config() -> StoreConfig {
    StoreConfig {
        active_accounts: 1 << 20,
        record_capacity: 1 << 21,
        ..StoreConfig::default()
    }
}

fn main() {
    let n: u64 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(2_000_000);

    println!("population: {n} accounts, assumed size mix:");
    for (len, share) in MIX {
        println!("  {len:>5} B  {:>5.1}%", share * 100.0);
    }
    let data_total: u64 = (0..n).map(|i| data_len(i) as u64).sum();
    println!(
        "  account data in total: {}  (mean {:.1} B)",
        human(data_total),
        data_total as f64 / n as f64
    );

    // ---- sorted bulk_load -------------------------------------------------
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = StateStore::open(dir.path(), config()).expect("open");
        let mut records: Vec<AccountRecord> = (0..n).map(record).collect();
        records.sort_by_key(|r| r.key);

        let t = Instant::now();
        let report = store.bulk_load(n, records).expect("bulk load");
        let secs = t.elapsed().as_secs_f64();
        let bytes = store_bytes(dir.path());
        assert_eq!(report.out_of_order, 0, "the input was sorted");
        println!(
            "\nbulk_load, key-sorted\n  \
             {:.1} s  ({:.0} accounts/s)\n  \
             store on disk {}  =>  {:.0} B/account\n  \
             value bytes {}  =>  MDBX overhead {:.0} B/account",
            secs,
            n as f64 / secs,
            human(bytes),
            bytes as f64 / n as f64,
            human(report.value_bytes as u64),
            (bytes as f64 - report.value_bytes as f64) / n as f64,
        );
    }

    // ---- put + flush, the Loader's path -----------------------------------
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = StateStore::open(dir.path(), config()).expect("open");

        let flush_every = 100_000u64;
        let t = Instant::now();
        let mut value_bytes = 0u64;
        for i in 0..n {
            store.put(record(i)).expect("put");
            if (i + 1) % flush_every == 0 {
                value_bytes += store.flush(i).expect("flush").value_bytes as u64;
                store.maintain();
            }
        }
        value_bytes += store.flush(n).expect("flush").value_bytes as u64;
        store.maintain();
        let secs = t.elapsed().as_secs_f64();
        let bytes = store_bytes(dir.path());
        println!(
            "\nput + flush every {flush_every}, slot order (what Loader does)\n  \
             {:.1} s  ({:.0} accounts/s)\n  \
             store on disk {}  =>  {:.0} B/account\n  \
             value bytes {}  =>  MDBX overhead {:.0} B/account",
            secs,
            n as f64 / secs,
            human(bytes),
            bytes as f64 / n as f64,
            human(value_bytes),
            (bytes as f64 - value_bytes as f64) / n as f64,
        );
        println!("  lattice hash checksum {}", store.lt_hash_checksum());
    }

    println!(
        "\nextrapolating the sorted figure to a mainnet-sized population is only\n\
         meaningful once examples/scan.rs has measured the real size histogram."
    );
}

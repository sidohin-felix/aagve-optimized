//! What the accounts lattice hash costs, so the per-slot claim can be checked
//! rather than asserted.
//!
//! ```bash
//! cargo run --release --example cost -p accounts-lt-hash
//! ```
//!
//! Release only: the 2 KiB BLAKE3 XOF is the whole cost and a debug build does
//! not reflect it.

use accounts_lt_hash::{Delta, LtHash, account_lt_hash};
use std::time::Instant;

/// Distinct accounts written per slot on mainnet, measured over 150 slots.
/// See `docs/colored-pointers-measurements.md`.
const WRITES_PER_SLOT: f64 = 1_086.0;
/// Agave's slot time.
const SLOT_SECS: f64 = 0.4;

fn rate(data_len: usize, iters: u32) -> f64 {
    let owner = [7u8; 32];
    let mut key = [0u8; 32];
    let data = vec![0xABu8; data_len];
    let t = Instant::now();
    let mut sink = 0u16;
    for i in 0..iters {
        key[0..4].copy_from_slice(&i.to_le_bytes());
        let h = account_lt_hash(&key, 1_000, &data, false, &owner);
        sink = sink.wrapping_add(h.0[0]);
    }
    let secs = t.elapsed().as_secs_f64();
    std::hint::black_box(sink);
    f64::from(iters) / secs
}

fn main() {
    println!("per-account hash, by data size:\n");
    println!(
        "  {:>10}  {:>12}  {:>10}",
        "data bytes", "hashes/s", "µs each"
    );

    let mut at_zero = 0.0f64;
    let mut token_per_sec = 0.0f64;
    for data_len in [0usize, 32, 165, 1_024, 10_240] {
        let iters: u32 = if data_len > 4_096 { 20_000 } else { 200_000 };
        let per_sec = rate(data_len, iters);
        println!("  {data_len:>10}  {per_sec:>12.0}  {:>10.3}", 1e6 / per_sec);
        if data_len == 0 {
            at_zero = per_sec;
        }
        // 165 bytes is an SPL token account, the most common non-trivial one.
        if data_len == 165 {
            token_per_sec = per_sec;
        }
    }

    // A flush hashes each changed account twice: its previous state, read back
    // from MDBX, and its new state.
    let per_slot = WRITES_PER_SLOT * 2.0;
    let slot_secs = per_slot / token_per_sec;
    println!(
        "\nper slot: {per_slot:.0} hashes (old + new for {WRITES_PER_SLOT:.0} writes)\n  \
         {:.2} ms, {:.2}% of a {:.0} ms slot",
        slot_secs * 1e3,
        100.0 * slot_secs / SLOT_SECS,
        SLOT_SECS * 1e3
    );

    // The mix itself: 1024 wrapping adds over a 2 KiB value.
    let owner = [7u8; 32];
    let key = [3u8; 32];
    let data = vec![0xABu8; 165];
    let a = account_lt_hash(&key, 1, &data, false, &owner);
    let mut total = LtHash::identity();
    let iters: u32 = 2_000_000;
    let t = Instant::now();
    for _ in 0..iters {
        total.mix_in(&a);
    }
    let mix_per_sec = f64::from(iters) / t.elapsed().as_secs_f64();
    std::hint::black_box(&total);
    println!(
        "\nmix_in:        {mix_per_sec:>12.0}/s ({:.3} µs each), {:.1}x cheaper than a hash",
        1e6 / mix_per_sec,
        mix_per_sec / token_per_sec
    );

    let mut delta = Delta::new();
    let b = account_lt_hash(&key, 2, &data, false, &owner);
    let iters: u32 = 1_000_000;
    let t = Instant::now();
    for _ in 0..iters {
        delta.change(&a, &b);
    }
    println!(
        "Delta::change: {:>12.0}/s ({:.3} µs each)",
        f64::from(iters) / t.elapsed().as_secs_f64(),
        t.elapsed().as_secs_f64() * 1e6 / f64::from(iters)
    );

    // A full rescan, which is what adopting a hash on an unhashed store costs.
    for accounts in [50_000_000f64, 1_000_000_000f64] {
        let secs = accounts / token_per_sec;
        println!(
            "\nfull rescan of {:>5.0}M accounts: {:>6.0} s single-threaded ({:.1} min)",
            accounts / 1e6,
            secs,
            secs / 60.0
        );
    }

    println!(
        "\n(the empty-data rate {at_zero:.0}/s is the floor: the 2 KiB XOF dominates,\n\
         so data size barely matters until it is large)"
    );
}

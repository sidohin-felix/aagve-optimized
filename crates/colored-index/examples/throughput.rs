//! Measures what the index actually costs, so the design's claims can be
//! checked rather than asserted.
//!
//! ```bash
//! cargo run --release --example throughput -p colored-index
//! ```
//!
//! Build in release: a debug build is dominated by bounds checks and atomics
//! that do not reflect anything real.
//!
//! # Reading the concurrency numbers
//!
//! Work is split equally across threads and wall time is measured, so on a
//! machine with asymmetric cores the slowest thread bounds the result and
//! aggregate throughput appears to *fall* as threads are added. On an Apple M1
//! (4 performance + 4 efficiency cores) the 8-thread figure is roughly a third
//! of the 1-thread figure for that reason alone, with no contention involved.
//! Run it on homogeneous cores before concluding anything about scaling.

use colored_index::{AccountRecord, ColoredIndex, Lookup, Pubkey, RecordSlab, SlabStore};
use std::{
    sync::{Arc, Barrier},
    time::Instant,
};

fn key(n: u64) -> Pubkey {
    let mut k = [0u8; 32];
    let mut h = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 29;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 32;
    k[0..8].copy_from_slice(&h.to_le_bytes());
    k[8..16].copy_from_slice(&h.rotate_left(17).to_le_bytes());
    k[16..24].copy_from_slice(&n.to_le_bytes());
    k
}

fn rate(label: &str, ops: u64, secs: f64) {
    let per_sec = ops as f64 / secs;
    let ns = secs * 1e9 / ops as f64;
    println!("  {label:<34} {per_sec:>12.0} op/s   {ns:>7.1} ns/op");
}

fn main() {
    // Large enough that the table does not fit in L2 and the measurement means
    // something, small enough to run in seconds.
    const N: u64 = 2_000_000;

    let idx = ColoredIndex::with_capacity(N as usize);
    let store = SlabStore::new();

    println!(
        "index: {} slots, {:.1} MB ({} bytes/slot)",
        idx.capacity(),
        idx.memory_bytes() as f64 / 1e6,
        idx.memory_bytes() / idx.capacity()
    );
    println!("records: {N} accounts\n");

    // ---- insert -----------------------------------------------------------
    let keys: Vec<Pubkey> = (0..N).map(key).collect();
    let slots: Vec<u64> = keys.iter().map(|k| store.alloc(*k)).collect();

    let t = Instant::now();
    for (k, s) in keys.iter().zip(&slots) {
        idx.insert_resident(k, *s, &store).expect("inserts");
    }
    let insert_secs = t.elapsed().as_secs_f64();
    rate("insert_resident", N, insert_secs);

    // ---- lookup, all hits -------------------------------------------------
    let t = Instant::now();
    let mut hits = 0u64;
    for k in &keys {
        if matches!(idx.lookup(k, &store), Lookup::Resident { .. }) {
            hits += 1;
        }
    }
    rate("lookup (hit)", N, t.elapsed().as_secs_f64());
    assert_eq!(hits, N, "every key should be found");

    // ---- lookup, all misses ----------------------------------------------
    // The cheaper path: a probe that reaches an empty slot stops without
    // touching the record store at all.
    let t = Instant::now();
    for n in N..N * 2 {
        let _ = idx.lookup(&key(n), &store);
    }
    rate("lookup (miss)", N, t.elapsed().as_secs_f64());

    // ---- concurrent lookups ----------------------------------------------
    // The claim worth testing: lookups take no locks, so they should scale
    // with cores. SlabStore does take a read lock per record fetch, so this
    // measures the index plus that -- a production store would not.
    for threads in [1usize, 4, 8] {
        let idx = Arc::new(&idx);
        let store = Arc::new(&store);
        let keys = Arc::new(&keys);
        let barrier = Arc::new(Barrier::new(threads));
        let per = N / threads as u64;

        let t = Instant::now();
        std::thread::scope(|scope| {
            for tid in 0..threads {
                let idx = Arc::clone(&idx);
                let store = Arc::clone(&store);
                let keys = Arc::clone(&keys);
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let lo = tid as u64 * per;
                    for i in lo..lo + per {
                        let _ = idx.lookup(&keys[i as usize], *store);
                    }
                });
            }
        });
        rate(
            &format!("lookup (hit), {threads} threads"),
            per * threads as u64,
            t.elapsed().as_secs_f64(),
        );
    }

    // ---- concurrent lookups, lock-free store ------------------------------
    // Same index, same keys, a store that cannot contend. If this scales and
    // the SlabStore run did not, the lock was the ceiling, not the index.
    // The production store: reads take no locks at all.
    let real = RecordSlab::<AccountRecord>::with_capacity(N as usize + 16);
    let real_idx = ColoredIndex::with_capacity(N as usize);
    for (n, k) in keys.iter().enumerate() {
        let slot = real
            .insert(AccountRecord::empty(*k, n as u64))
            .expect("slab sized for N");
        real_idx
            .insert_resident(k, u64::from(slot), &real)
            .expect("index sized for N");
    }
    // Warm the referenced bits so lookups take the no-write path.
    for k in keys.iter() {
        let _ = real_idx.lookup(k, &real);
    }
    let frozen = real;
    let idx_lf = real_idx;
    for threads in [1usize, 4, 8] {
        let idx = Arc::new(&idx_lf);
        let frozen = Arc::new(&frozen);
        let keys = Arc::new(&keys);
        let barrier = Arc::new(Barrier::new(threads));
        let per = N / threads as u64;

        let t = Instant::now();
        std::thread::scope(|scope| {
            for tid in 0..threads {
                let idx = Arc::clone(&idx);
                let frozen = Arc::clone(&frozen);
                let keys = Arc::clone(&keys);
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let lo = tid as u64 * per;
                    for i in lo..lo + per {
                        let _ = idx.lookup(&keys[i as usize], *frozen);
                    }
                });
            }
        });
        rate(
            &format!("lookup (hit), {threads} threads, RecordSlab"),
            per * threads as u64,
            t.elapsed().as_secs_f64(),
        );
    }

    // ---- flush path -------------------------------------------------------
    // take_dirty scans the whole table, so its cost is set by capacity rather
    // than by how much is dirty. This is the number that decides whether a
    // per-slot flush is affordable.
    for dirty_frac in [0.01f64, 0.25] {
        let want = (N as f64 * dirty_frac) as usize;
        for k in keys.iter().take(want) {
            idx.set_dirty(k, &store);
        }
        let t = Instant::now();
        let taken = idx.take_dirty();
        let secs = t.elapsed().as_secs_f64();
        println!(
            "  take_dirty {:>7} dirty of {N:<9}    {:>8.1} ms   ({:.0} slots/s scanned)",
            taken.len(),
            secs * 1e3,
            idx.capacity() as f64 / secs
        );
    }
    let t = Instant::now();
    let empty = idx.take_dirty();
    println!(
        "  take_dirty, nothing dirty              {:>8.3} ms   (early return)",
        t.elapsed().as_secs_f64() * 1e3
    );
    assert!(empty.is_empty());

    // ---- eviction ---------------------------------------------------------
    let t = Instant::now();
    let cleared = idx.sweep_clear_referenced();
    println!(
        "  sweep_clear_referenced {cleared:>9}       {:>8.1} ms",
        t.elapsed().as_secs_f64() * 1e3
    );

    let t = Instant::now();
    let freed = idx.evict(N as usize / 10);
    let secs = t.elapsed().as_secs_f64();
    rate("evict", freed.len() as u64, secs);
    for s in &freed {
        store.free(*s);
    }

    // ---- compaction -------------------------------------------------------
    println!(
        "\n  tombstones after evicting {}: {}",
        freed.len(),
        idx.tombstone_len()
    );
    println!("  needs_compaction: {}", idx.needs_compaction());
    let mut idx = idx;
    let t = Instant::now();
    let report = idx.compact(&store);
    println!(
        "  compact: {} reinserted, {} tombstones dropped, {:.1} ms",
        report.reinserted,
        report.tombstones_dropped,
        t.elapsed().as_secs_f64() * 1e3
    );
    assert_eq!(report.failed, 0);

    println!(
        "\nRecordSlab: {} records, {:.1} MB of slot array, {} pending",
        frozen.len(),
        frozen.memory_bytes() as f64 / 1e6,
        frozen.pending_len()
    );

    let s = idx.stats.snapshot();
    println!(
        "\nstats: probes={} full_key_compares={} fp_false_positives={} \
         ({:.4}% of compares) probe_limit_hit={}",
        s.probes,
        s.full_key_compares,
        s.fingerprint_false_positives,
        100.0 * s.fingerprint_false_positives as f64 / s.full_key_compares.max(1) as f64,
        s.probe_limit_hit,
    );

    // Extrapolate the design's headline figure, the way with_capacity actually
    // sizes: active x 2 for the 50% target, rounded up to a power of two
    // because the probe arithmetic uses a mask. Reporting the un-rounded
    // number would understate it by the rounding, which is exactly the error
    // the design note made in the other direction.
    let active = 50_000_000usize;
    let slots = (active * 2).next_power_of_two();
    println!(
        "index memory at {}M active accounts: {} slots x 8 B = {:.2} GB",
        active / 1_000_000,
        slots,
        (slots * 8) as f64 / 1e9
    );
}

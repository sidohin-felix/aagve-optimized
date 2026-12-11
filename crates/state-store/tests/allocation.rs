//! What the store asks the allocator for, per settled record and per cold read.
//!
//! The settle moves 900,000 to 1,400,000 records per cycle on a mainnet
//! follower, and the read path takes 300,000 to 400,000 store reads a minute
//! when the RAM tier is not absorbing. Both used to allocate a throwaway
//! buffer per operation, so the numbers here are the ones
//! `docs/what-is-left-open.md`'s investigation 2 is about: not how much memory
//! is held, but how many separate variable-sized requests are made to get it.
//!
//! This is a measurement rather than a benchmark. It runs in its own test
//! binary because a counting global allocator is process-wide, and it reports
//! per-operation figures so a regression shows up as a number rather than a
//! timing wobble.

use colored_index::{AccountRecord, Pubkey};
use state_store::{StateStore, StoreConfig};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// --- counting allocator ----------------------------------------------------

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Allocations and bytes requested while `f` ran, on every thread.
fn measure<T>(f: impl FnOnce() -> T) -> (u64, u64, T) {
    ALLOCS.store(0, Ordering::SeqCst);
    BYTES.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let out = f();
    COUNTING.store(false, Ordering::SeqCst);
    (
        ALLOCS.load(Ordering::SeqCst),
        BYTES.load(Ordering::SeqCst),
        out,
    )
}

// --- fixtures --------------------------------------------------------------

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

/// Sizes spread across the allocator's size classes, as mainnet accounts are:
/// most hold only lamports, a minority hold a token account, a few are large.
fn record(n: u64) -> AccountRecord {
    let len = match n % 10 {
        0..=3 => 0,
        4..=7 => 165,
        8 => 1024,
        _ => 8192,
    };
    let mut r = AccountRecord::empty_at(key(n), 1_000 + n, 1);
    r.data = std::sync::Arc::new(vec![(n & 0xff) as u8; len]);
    r
}

/// The same account at a later slot, with different content, as replay
/// produces. Same length, so the measurement is about the number of requests
/// rather than their size.
fn rewritten(n: u64) -> AccountRecord {
    let mut r = record(n);
    r.slot = 2;
    r.lamports += 1;
    r
}

struct TempStore(std::path::PathBuf);

impl TempStore {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("state-store-alloc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Above `MIN_BATCH`, so the eight prefetch readers actually start -- they are
/// the per-key allocation this measures.
const N: u64 = 20_000;

fn config() -> StoreConfig {
    StoreConfig {
        active_accounts: 1 << 16,
        record_capacity: 1 << 17,
        ..Default::default()
    }
}

// --- the measurements ------------------------------------------------------
//
// Every measurement is of the *second* settle of a key, and of a read against
// a store that already holds it. That is deliberate: a first settle finds
// nothing on disk, so neither the prefetch nor the pre-image read allocates,
// and measuring it would report a per-key cost of zero that production never
// sees. A mainnet follower rewrites accounts that already exist.

/// One test, not several, and deliberately so: the counting allocator is
/// process-wide and counts every thread, so two measurements running at once
/// in the same binary would each report the other's allocations. Cargo runs
/// test *binaries* as separate processes, which is the isolation this relies
/// on; test functions inside one binary run concurrently, which it cannot
/// survive. Keep this file to a single `#[test]`.
#[test]
fn what_the_store_asks_the_allocator_for_per_record_and_per_read() {
    let dir = TempStore::new("settle");
    let (settle_allocs, settle_bytes, put_allocs, put_bytes) = {
        let mut store = StateStore::open(dir.path(), config()).unwrap();

        // Warm the disk: after this every key in the next batch exists in
        // MDBX, which is what makes the prefetch and the pre-image path do
        // any work at all.
        for n in 0..N {
            store.put(record(n)).unwrap();
        }
        store.flush(1).unwrap();

        // The rewrite. `put` takes the pre-image of each displaced record
        // here, so this phase is the "second generation" of
        // `docs/what-is-left-open.md`'s investigation 2.
        //
        // The records are built first and handed over ready-made: constructing
        // one allocates its data buffer and its `Arc`, and those are the
        // seam's allocations, not the store's. Measuring them here would
        // charge `put` for its caller.
        let next: Vec<AccountRecord> = (0..N).map(rewritten).collect();
        let (put_allocs, put_bytes, ()) = measure(|| {
            for r in next {
                store.put(r).unwrap();
            }
        });
        assert_eq!(store.dirty_len() as u64, N);

        let (settle_allocs, settle_bytes, report) = measure(|| store.flush(2).unwrap());
        assert_eq!(report.written as u64, N);
        (settle_allocs, settle_bytes, put_allocs, put_bytes)
    };

    // A fresh store over the same file, so every read misses the RAM tier and
    // goes to MDBX -- the state the tier is in after a restart, and the state
    // that sets ARC's fill rate per
    // `docs/research-the-two-problems-are-one.md`. Opened only after the
    // first handle is dropped: MDBX takes an exclusive lock on the file.
    let cold = StateStore::open(dir.path(), config()).unwrap();
    let (read_allocs, read_bytes, found) = measure(|| {
        let mut found = 0u64;
        for n in 0..N {
            if cold.get_uncached(&key(n)).unwrap().is_some() {
                found += 1;
            }
        }
        found
    });
    assert_eq!(found, N);

    println!(
        "\n{N} records\n\
         put (rewrite):  {put_allocs:>8} allocations  {:>5} MiB  {:.2}/record\n\
         settle:         {settle_allocs:>8} allocations  {:>5} MiB  {:.2}/record\n\
         cold reads:     {read_allocs:>8} allocations  {:>5} MiB  {:.2}/read\n",
        put_bytes / (1 << 20),
        put_allocs as f64 / N as f64,
        settle_bytes / (1 << 20),
        settle_allocs as f64 / N as f64,
        read_bytes / (1 << 20),
        read_allocs as f64 / N as f64,
    );

    the_settle_does_not_allocate_per_prefetched_key();
    what_a_pre_image_actually_holds();
}

/// The claim the pool makes, stated so it cannot quietly regress: the number
/// of allocations a settle makes must not grow with the number of keys the
/// prefetch reads.
///
/// Checked as a ratio between two batch sizes rather than an absolute count,
/// because the fixed costs of a settle (the batch vector, the transaction, the
/// owner index) are allowed to exist and are not what this is about.
fn the_settle_does_not_allocate_per_prefetched_key() {
    let small = settle_allocations(10_000);
    let large = settle_allocations(20_000);

    // One buffer per key would make this ~1 or more -- the prefetch reads
    // every key, and the serial pass reads the ones whose pre-image it does
    // not have. Pooled, the extra 10,000 keys cost a handful of allocations.
    let growth = (large as f64 - small as f64) / 10_000.0;
    println!(
        "\n10,000 keys: {small} allocations\n20,000 keys: {large} allocations\nper extra key: {growth:.3}\n"
    );
    assert!(
        growth < 0.5,
        "a settle allocates {growth:.3} times per prefetched key; the prefetch is \
         allocating a buffer per key again"
    );
}

fn settle_allocations(n: u64) -> u64 {
    let dir = TempStore::new(&format!("scale-{n}"));
    let mut store = StateStore::open(dir.path(), config()).unwrap();
    for k in 0..n {
        store.put(record(k)).unwrap();
    }
    store.flush(1).unwrap();
    for k in 0..n {
        store.put(rewritten(k)).unwrap();
    }
    let (allocs, _, _) = measure(|| store.flush(2).unwrap());
    allocs
}

// ---- temporary probe for option 2's premise, not for commit ---------------

/// Does taking a pre-image copy the old account's data, or share it?
///
/// Option 2 in `docs/what-is-left-open.md` proposed holding a reference to the
/// slab instead of a clone, on the grounds that it "would halve the live set".
/// That is only true if the clone duplicates the bytes, and it does not: `data`
/// is an `Arc`, so a pre-image costs one `AccountRecord` and shares the body.
/// Kept as a test because the whole argument for option 2 turns on this number
/// and a future change to `AccountRecord` could quietly invalidate it.
fn what_a_pre_image_actually_holds() {
    let dir = TempStore::new("preimage");
    let mut store = StateStore::open(dir.path(), config()).unwrap();

    // 2,000 accounts with a 4 KiB body each: 8 MiB of value bytes. Large
    // enough that a copy would be unmistakable.
    const M: u64 = 2_000;
    const BODY: usize = 4096;
    let first: Vec<AccountRecord> = (0..M)
        .map(|n| {
            let mut r = AccountRecord::empty_at(key(n), 1_000 + n, 1);
            r.data = std::sync::Arc::new(vec![(n & 0xff) as u8; BODY]);
            r
        })
        .collect();
    for r in first {
        store.put(r).unwrap();
    }
    store.flush(1).unwrap();

    // Now overwrite each one. `put` takes a pre-image of the displaced record
    // for every key, which is the "second generation".
    let second: Vec<AccountRecord> = (0..M)
        .map(|n| {
            let mut r = AccountRecord::empty_at(key(n), 2_000 + n, 2);
            r.data = std::sync::Arc::new(vec![((n + 1) & 0xff) as u8; BODY]);
            r
        })
        .collect();
    let (allocs, bytes, ()) = measure(|| {
        for r in second {
            store.put(r).unwrap();
        }
    });

    let per_record_bytes = bytes as f64 / M as f64;
    println!(
        "\n{M} records overwritten, {BODY} B of data each\n\
         pre-image capture: {allocs} allocations, {bytes} bytes  \
         ({:.1} allocations/record, {per_record_bytes:.0} bytes/record)\n\
         size_of::<AccountRecord>() = {}\n\
         a COPY of the data would be {BODY} bytes/record; a SHARED reference ~{} \n",
        allocs as f64 / M as f64,
        std::mem::size_of::<AccountRecord>(),
        std::mem::size_of::<AccountRecord>() + 16,
    );

    assert!(
        per_record_bytes < (BODY / 4) as f64,
        "the pre-image appears to copy the account body: {per_record_bytes:.0} B/record \
         against a {BODY} B body"
    );
}

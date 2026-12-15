//! What eviction actually returns to the allocator.
//!
//! `tier shrink` reports entries freed, and on bc2 on 2026-12-15 it reported
//! 1,500,949 of them while the process grew to 108 GB of swap. Entry count is
//! not memory: a record's account data is an `Arc<Vec<u8>>` allocated outside
//! the slab, so a slot can leave the index, leave the arena, and leave its
//! buffer behind.
//!
//! These tests count bytes rather than entries. The allocator below wraps the
//! system one and keeps a running total, which is the only measure that cannot
//! be satisfied by a counter that merely says the right thing.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use colored_index::{AccountRecord, Pubkey};
use state_store::{StateStore, StoreConfig};

// ---------------------------------------------------------------------------
// A counting allocator, so "freed" means returned rather than forgotten
// ---------------------------------------------------------------------------

static LIVE: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size(), Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size(), Ordering::Relaxed);
        }
        p
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            LIVE.fetch_add(new, Ordering::Relaxed);
            LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn live_bytes() -> usize {
    LIVE.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Scaffolding, matching tests/store.rs
// ---------------------------------------------------------------------------

/// Account data big enough that a leaked buffer is visible next to the fixed
/// per-record overhead, and not so big that the test is slow.
const DATA_LEN: usize = 1024;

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

fn record(n: u64, lamports: u64) -> AccountRecord {
    let mut r = AccountRecord::empty(key(n), lamports);
    r.data = std::sync::Arc::new(vec![(n & 0xff) as u8; DATA_LEN]);
    r
}

struct TempStore(std::path::PathBuf);

impl TempStore {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "state-store-evict-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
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

fn config() -> StoreConfig {
    StoreConfig {
        active_accounts: 4096,
        record_capacity: 8192,
        ..Default::default()
    }
}

/// One settle: take the dirty cut, write it, install the hash.
fn settle(store: &mut StateStore, slot: u64) {
    let prepared = store.flush_prepare();
    let commit = store.flush_write(&prepared, slot).expect("flush writes");
    store.flush_install(commit);
}

/// Shrink to `floor` residents, the way the seam's `shrink` does.
fn shrink_to(store: &mut StateStore, floor: usize) -> usize {
    let want = store.resident().saturating_sub(floor);
    if want == 0 {
        return 0;
    }
    let mut freed = store.evict(want);
    if freed == 0 {
        store.age();
        freed = store.evict(want);
    }
    freed
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

#[test]
fn eviction_returns_the_account_data_not_just_the_index_entry() {
    // The narrow claim: after evicting down to a floor, the bytes held are
    // proportional to the floor, not to the high-water mark.
    //
    // `tier shrink` counts entries, and entries came down on bc2 exactly as
    // asked. If the buffers do not come down with them, every eviction is a
    // promise the allocator never sees kept.
    let dir = TempStore::new("returns-data");
    let mut store = StateStore::open(dir.path(), config()).expect("opens");

    const N: u64 = 3_000;
    for n in 0..N {
        store.put(record(n, n + 1)).expect("put");
    }
    settle(&mut store, 1);

    let full = live_bytes();
    let resident_full = store.resident();
    assert_eq!(resident_full, N as usize, "every account is resident");

    let floor = 300usize;
    let freed = shrink_to(&mut store, floor);
    let after = live_bytes();

    assert!(
        store.resident() <= floor + 64,
        "eviction reached its floor: resident {} against floor {floor} \
         (freed {freed})",
        store.resident()
    );

    // Each evicted record should return at least its data buffer. Allow the
    // index and the slab chunks to stay, since neither shrinks on eviction.
    let evicted = resident_full - store.resident();
    let returned = full.saturating_sub(after);
    let expected = evicted * DATA_LEN;
    assert!(
        returned >= expected * 3 / 4,
        "evicting {evicted} records returned {returned} bytes, but their data \
         alone is {expected}; the buffers are outliving the entries"
    );
}

#[test]
fn a_read_evict_cycle_does_not_grow_the_heap_without_bound() {
    // The bc2 shape, in miniature. With the trigger low enough that eviction
    // runs continuously, the read path re-admits what eviction just dropped:
    //
    //   evict -> read miss -> codec::decode -> admit -> evict -> ...
    //
    // Each re-admission allocates a fresh buffer. If any step keeps the old
    // one, the cycle has a slope, and on bc2 that slope reached 58 GB in
    // `codec::decode` alone. Steady state is the whole claim: the tenth cycle
    // must cost no more than the second.
    let dir = TempStore::new("read-evict-cycle");
    let mut store = StateStore::open(dir.path(), config()).expect("opens");

    const N: u64 = 3_000;
    for n in 0..N {
        store.put(record(n, n + 1)).expect("put");
    }
    settle(&mut store, 1);

    let floor = 300usize;
    let mut marks = Vec::new();

    for cycle in 0..10u64 {
        shrink_to(&mut store, floor);
        // Read them back, which is what the seam's `serve` does on a miss:
        // decode out of MDBX and make the account resident again.
        for n in 0..N {
            let _ = store.get(&key(n)).expect("get");
        }
        marks.push(live_bytes());
        // Nothing is written, so nothing is dirty and every resident is a
        // candidate. A cycle that cannot evict is not exercising the path.
        assert!(
            store.resident() > floor,
            "cycle {cycle}: the reads made accounts resident again"
        );
    }

    let early = marks[1];
    let late = marks[9];
    let slope = late.saturating_sub(early);
    assert!(
        slope <= early / 10,
        "the heap grew {slope} bytes between cycle 2 ({early}) and cycle 10 \
         ({late}); a read-evict cycle in steady state must not accumulate. \
         marks: {marks:?}"
    );
}

#[test]
fn a_settle_releases_pre_images_even_when_eviction_ran_during_it() {
    // `flush_install` clears `pre_image` for every slot in the dirty cut, and
    // the comment there says why: each one holds a second copy of an account
    // written once and then left idle.
    //
    // It finds those slots with `records.get_mut`, which answers for whatever
    // occupies the slot *now*. `flush_prepare` clears the dirty bits, so for
    // the whole length of a settle -- 60 to 250 seconds on bc2 -- the records
    // being flushed are marked clean, which is to say evictable. Evict one and
    // its slot can be handed to another key before `flush_install` arrives.
    //
    // This test runs that order deliberately: prepare, write, evict, install.
    let dir = TempStore::new("preimage-release");
    let mut store = StateStore::open(dir.path(), config()).expect("opens");

    const N: u64 = 2_000;
    for n in 0..N {
        store.put(record(n, n + 1)).expect("put");
    }
    settle(&mut store, 1);

    // Write them again, so every record carries a pre-image of its first
    // version. These are the second copies the release exists to drop.
    for n in 0..N {
        store.put(record(n, n + 100)).expect("put");
    }

    let prepared = store.flush_prepare();
    let commit = store.flush_write(&prepared, 2).expect("flush writes");

    // Eviction lands mid-settle, which is exactly when the dirty bits are
    // down. Keep a floor well below the batch so slots are genuinely freed.
    shrink_to(&mut store, 200);

    let before_install = live_bytes();
    store.flush_install(commit);
    let after_install = live_bytes();

    // Whatever survived eviction must still have its pre-image released. The
    // install can only free; it must never be the step that grows the heap.
    assert!(
        after_install <= before_install,
        "flush_install grew the heap by {} bytes after an eviction ran during \
         the settle; it is supposed to drop pre-images, not acquire them",
        after_install - before_install
    );

    // And the store must still be usable and correct afterwards.
    for n in (0..N).step_by(97) {
        let got = store.get(&key(n)).expect("get").expect("account exists");
        assert_eq!(
            got.lamports,
            n + 100,
            "the second write is what is stored for key {n}"
        );
    }
}

#[test]
fn no_resident_record_keeps_a_pre_image_after_the_settle_that_consumed_it() {
    // `flush_install` releases pre-images by slot number, against the arena as
    // it stands *after* the write phase. `flush_prepare` has already cleared
    // the dirty bits, so for the whole length of a settle every record in the
    // batch is clean, which is to say evictable, and its slot can be retired
    // and handed to another key before the install arrives.
    //
    // A slot that moved is a release that did not happen. The record that
    // inherited the slot gets its pre-image cleared instead -- harmless, since
    // `Unknown` only costs a read -- while the record the release was aimed at
    // keeps a second copy of an account that is now on disk. That is the
    // retention the release exists to prevent, and eviction is what lets it
    // through.
    let dir = TempStore::new("preimage-complete");
    let mut store = StateStore::open(dir.path(), config()).expect("opens");

    const N: u64 = 1_500;
    for n in 0..N {
        store.put(record(n, n + 1)).expect("put");
    }
    settle(&mut store, 1);
    // Second write: now every record carries `Was(..)` of its first version.
    for n in 0..N {
        store.put(record(n, n + 100)).expect("put");
    }

    let prepared = store.flush_prepare();
    let commit = store.flush_write(&prepared, 2).expect("flush writes");

    // Evict mid-settle, then churn the freed slots by admitting fresh keys, so
    // the slots the install is about to look up belong to someone else.
    shrink_to(&mut store, 400);
    for n in N..(N + 600) {
        store.put(record(n, 7)).expect("put");
    }

    store.flush_install(commit);

    // Count residents from the first batch that still carry a pre-image.
    let mut stale = 0usize;
    let mut checked = 0usize;
    for n in 0..N {
        if let Some(rec) = store.get(&key(n)).expect("get") {
            if rec.lamports != n + 100 {
                continue; // not the settled version
            }
            checked += 1;
            if !matches!(rec.pre_image, colored_index::PreImage::Unknown) {
                stale += 1;
            }
        }
    }

    assert_eq!(
        stale, 0,
        "{stale} of {checked} settled records still carry a pre-image after \
         the settle that consumed it; each one is a second copy of an account \
         already on disk, retained because eviction moved its slot"
    );
}

//! The record slab allocates chunks on demand, so capacity it has not reached
//! costs nothing.
//!
//! Before this, `with_capacity` built one array covering the whole capacity by
//! writing `None` into every slot. The write is what cost: the pages were
//! dirty from startup, so the kernel could not discard them and had to swap
//! them instead. On bc2, a slab configured for 16,777,216 records held
//! 261 MB resident against 1.66 GB in swap 48 minutes after a restart -- the
//! sum being the whole 2.0 GB array, for records the store had not yet stored.
//! Slots are handed out monotonically from a bump pointer and reused only from
//! below it, so the untouched region is always a contiguous tail.

use colored_index::{AccountRecord, Keyed, Pubkey, RecordSlab, SlabFull};
use std::cell::UnsafeCell;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Barrier,
};

fn key(n: u64) -> Pubkey {
    let mut k = [0u8; 32];
    k[..8].copy_from_slice(&n.to_le_bytes());
    k
}

fn slots_per_chunk<T>() -> usize {
    RecordSlab::<T>::chunk_slots()
}

fn chunk_bytes<T>() -> usize {
    slots_per_chunk::<T>() * std::mem::size_of::<UnsafeCell<Option<T>>>()
}

fn eager_bytes<T>(capacity: usize) -> usize {
    (capacity + 1) * std::mem::size_of::<UnsafeCell<Option<T>>>()
}

/// A record that reports when it is dropped, to catch a leaked chunk.
struct Counted {
    k: Pubkey,
    alive: Arc<AtomicUsize>,
}

impl Counted {
    fn new(n: u64, alive: &Arc<AtomicUsize>) -> Self {
        alive.fetch_add(1, Ordering::Relaxed);
        Self {
            k: key(n),
            alive: Arc::clone(alive),
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Keyed for Counted {
    fn key(&self) -> Pubkey {
        self.k
    }
}

#[test]
fn a_production_sized_slab_allocates_no_record_chunks_until_an_insert_arrives() {
    // bc2's configured capacity.
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(16_777_216);
    let eager = eager_bytes::<AccountRecord>(16_777_216);
    let actual = slab.memory_bytes();
    assert!(
        actual * 1000 < eager,
        "a slab with no records must not hold a thousandth of its capacity: \
         {actual} bytes against {eager} if it were allocated up front"
    );
    assert_eq!(slab.len(), 0);
    assert_eq!(slab.capacity(), 16_777_216);
}

#[test]
fn memory_grows_one_chunk_at_a_time_and_only_where_inserts_reached() {
    let spc = slots_per_chunk::<AccountRecord>();
    let capacity = 4 * spc;
    let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(capacity);
    let pointers = slab.memory_bytes();

    slab.insert(AccountRecord::empty(key(1), 1)).expect("first");
    assert_eq!(
        slab.memory_bytes() - pointers,
        chunk_bytes::<AccountRecord>(),
        "the first insert allocates exactly one chunk"
    );

    // Slot 0 is burned, so the bump pointer reaches the second chunk on
    // insert number `spc`.
    for n in 2..=spc as u64 {
        slab.insert(AccountRecord::empty(key(n), n)).expect("fills");
    }
    let two = slab.memory_bytes();
    assert_eq!(
        two - pointers,
        2 * chunk_bytes::<AccountRecord>(),
        "crossing into the second chunk allocates one more, not the rest"
    );
    assert!(
        two * 2 < eager_bytes::<AccountRecord>(capacity),
        "two chunks of a four-chunk capacity must cost less than half of \
         allocating it all: {two} against {}",
        eager_bytes::<AccountRecord>(capacity)
    );
}

#[test]
fn the_full_configured_capacity_is_still_usable() {
    // Ends part-way into a second chunk, so an off-by-one in the chunk count
    // would lose the tail.
    let capacity = slots_per_chunk::<u64>() + 7;
    let slab: RecordSlab<u64> = RecordSlab::with_capacity(capacity);
    for n in 0..capacity {
        slab.insert(n as u64)
            .unwrap_or_else(|_| panic!("insert {n} of {capacity} must fit"));
    }
    assert_eq!(slab.len(), capacity);
    assert_eq!(slab.insert(0), Err(SlabFull), "and then it is full");
}

#[test]
fn records_either_side_of_a_chunk_boundary_read_back() {
    let spc = slots_per_chunk::<u64>();
    let slab: RecordSlab<u64> = RecordSlab::with_capacity(2 * spc);
    let mut slots = Vec::new();
    for n in 0..(spc + 4) {
        slots.push((n, slab.insert(n as u64).expect("fits")));
    }
    // The boundary is where the indexing arithmetic could go wrong.
    for (n, slot) in slots.iter().skip(spc - 4) {
        assert_eq!(
            slab.get(*slot),
            Some(&(*n as u64)),
            "slot {slot} straddling the chunk boundary must hold record {n}"
        );
    }
    assert_eq!(slab.get(slots[0].1), Some(&0));
}

#[test]
fn a_slot_in_a_chunk_no_insert_reached_reads_as_absent() {
    let spc = slots_per_chunk::<u64>();
    let slab: RecordSlab<u64> = RecordSlab::with_capacity(4 * spc);
    slab.insert(7).expect("one record");
    // Deep in chunks that were never allocated. Must answer, not fault.
    for slot in [spc, 2 * spc + 11, 4 * spc] {
        let slot = u32::try_from(slot).expect("fits u32");
        assert_eq!(slab.get(slot), None, "slot {slot} has no chunk");
    }
    // And past the end entirely.
    assert_eq!(slab.get(u32::MAX), None);
}

#[test]
fn concurrent_inserts_racing_into_one_fresh_chunk_lose_nothing() {
    // Every thread's first insert lands in the first chunk, which no one has
    // allocated yet: the compare-exchange decides, and the losers must not
    // free a chunk anyone is using.
    let slab: Arc<RecordSlab<u64>> = Arc::new(RecordSlab::with_capacity(2 * slots_per_chunk::<u64>()));
    let threads = 16;
    let each = 2_000;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for t in 0..threads {
        let slab = Arc::clone(&slab);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut mine = Vec::with_capacity(each);
            for i in 0..each {
                let value = (t * each + i) as u64;
                mine.push((value, slab.insert(value).expect("capacity is ample")));
            }
            mine
        }));
    }
    let mut seen = std::collections::HashMap::new();
    for h in handles {
        for (value, slot) in h.join().expect("thread") {
            assert_eq!(
                slab.get(slot),
                Some(&value),
                "slot {slot} must hold the record its inserter was given"
            );
            assert!(
                seen.insert(slot, value).is_none(),
                "slot {slot} was handed to two inserters"
            );
        }
    }
    assert_eq!(seen.len(), threads * each);
    assert_eq!(slab.len(), threads * each);
}

#[test]
fn dropping_the_slab_drops_every_record_in_every_chunk() {
    let spc = slots_per_chunk::<Counted>();
    let alive = Arc::new(AtomicUsize::new(0));
    let total = spc + 10;
    {
        let slab: RecordSlab<Counted> = RecordSlab::with_capacity(2 * spc);
        for n in 0..total as u64 {
            slab.insert(Counted::new(n, &alive)).expect("fits");
        }
        assert_eq!(
            alive.load(Ordering::Relaxed),
            total,
            "every record is alive while the slab is"
        );
    }
    assert_eq!(
        alive.load(Ordering::Relaxed),
        0,
        "dropping the slab must drop the records in both chunks -- a chunk the \
         Drop impl forgets is a leak the old single array could not have had"
    );
}

#[test]
fn a_chunk_lands_inside_an_allocator_size_class() {
    // 120 bytes is `Option<AccountRecord>`: the `Arc<Vec<u8>>` niche is already
    // spent on `PreImage`'s discriminant, so `Option` takes its own byte and
    // the struct pads to 120. 69,905 of them is 8,388,600 -- eight bytes inside
    // jemalloc's 8 MiB class, so a chunk wastes nothing on rounding.
    //
    // The single array it replaced could not do this. 16,777,217 * 120 is
    // 2,013,266,040, between the 1.75 GiB and 2 GiB classes, so jemalloc served
    // 2 GiB and ~128 MB was never addressable. Dropping the `+1` would not have
    // helped: 16,777,216 * 120 rounds to the same class.
    //
    // If a field is added to AccountRecord this fails, which is the point: the
    // new chunk size wants checking against the class list before it is taken.
    assert_eq!(
        std::mem::size_of::<Option<AccountRecord>>(),
        120,
        "Option<AccountRecord> changed size"
    );
    let bytes = chunk_bytes::<AccountRecord>();
    assert_eq!(bytes, 8_388_600, "a chunk is no longer 8,388,600 bytes");
    assert!(
        bytes <= 8 << 20,
        "a chunk must not overshoot the 8 MiB class, got {bytes}"
    );
}

// Where do inserts actually start failing, as a function of load?
use colored_index::{AccountRecord, ColoredIndex, RecordSlab};
fn key(n: u64) -> [u8; 32] {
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
fn main() {
    for want in [1_000usize, 10_000, 100_000, 1_000_000] {
        let idx = ColoredIndex::with_capacity(want);
        let slab: RecordSlab<AccountRecord> = RecordSlab::with_capacity(want * 4);
        let cap = idx.capacity();
        let mut n = 0u64;
        loop {
            let k = key(n);
            n += 1;
            let Ok(slot) = slab.insert(AccountRecord::empty(k, n)) else {
                break;
            };
            if idx.insert_resident(&k, u64::from(slot), &slab).is_err() {
                break;
            }
        }
        println!(
            "capacity {cap:>9}: first insert failure at {} entries = {:.1}% load",
            idx.len(),
            100.0 * idx.len() as f64 / cap as f64
        );
    }
}

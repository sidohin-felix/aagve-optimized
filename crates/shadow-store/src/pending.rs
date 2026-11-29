//! Writes held until their slot is rooted.
//!
//! # Why this exists
//!
//! Account updates arrive as slots are **processed**, but a slot is only final
//! when it is **rooted**, and rooting lags processing by roughly 32 slots. The
//! first version of this plugin applied each write immediately and flushed
//! when a slot rooted, which meant the state it labelled "slot N" actually
//! contained writes from N+1, N+2 and so on — the processing tip, not slot N.
//!
//! A live run caught it: the bootstrap matched the validator exactly, and then
//! every post-replay comparison disagreed. The report made the cause legible,
//! because the verdict for slot 2204 was written *after* the periodic report
//! for slot 2234 — we were already 30 slots ahead of the state we were
//! claiming to describe.
//!
//! So writes are buffered per `(slot, bank_id)` and applied only when that
//! bank roots. The store then always holds exactly the rooted frontier, which
//! is what a follower wants anyway: the rooted chain, not whichever fork is
//! currently winning.
//!
//! `bank_id` is part of the key because several banks can exist at one slot
//! while forks compete. Agave distinguishes them, and so must this: applying
//! the wrong fork's writes would corrupt the state as surely as applying them
//! too early.

use {
    colored_index::{AccountRecord, Pubkey},
    std::collections::{BTreeMap, HashMap, btree_map::Entry},
};

/// A bank, identified the way Agave identifies one.
pub type BankKey = (u64, u64);

/// Buffering refused the write because the buffer is full.
#[derive(Debug, PartialEq, Eq)]
pub struct BufferFull {
    pub records: usize,
    pub limit: usize,
}

/// Writes waiting for their bank to root.
#[derive(Debug, Default)]
pub struct Pending {
    /// Keyed `(slot, bank_id)` and ordered by slot, so pruning dead forks
    /// below a root is a range scan rather than a search.
    batches: BTreeMap<BankKey, Vec<AccountRecord>>,
    records: usize,
    /// How many buffered writes exist per pubkey.
    ///
    /// Kept so a read can ask "is my value for this account known-stale?" in
    /// constant time. Without it the read verifier would have to scan every
    /// batch, on the transaction load path.
    held: HashMap<Pubkey, u32>,
}

impl Pending {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> usize {
        self.records
    }

    pub fn banks(&self) -> usize {
        self.batches.len()
    }

    /// Hold a write until `(slot, bank_id)` roots.
    ///
    /// Refuses past `limit` rather than growing without bound: a bank that is
    /// never rooted and never marked dead would otherwise accumulate for ever,
    /// and taking a validator down by exhausting its memory is a far worse
    /// failure than a shadow store that admits it lost track.
    pub fn buffer(
        &mut self,
        slot: u64,
        bank_id: u64,
        record: AccountRecord,
        limit: usize,
    ) -> Result<(), BufferFull> {
        if self.records >= limit {
            return Err(BufferFull {
                records: self.records,
                limit,
            });
        }
        *self.held.entry(record.key).or_insert(0) += 1;
        match self.batches.entry((slot, bank_id)) {
            Entry::Occupied(mut e) => e.get_mut().push(record),
            Entry::Vacant(e) => {
                e.insert(vec![record]);
            }
        }
        self.records += 1;
        Ok(())
    }

    /// Take a bank's writes, because it rooted.
    pub fn take(&mut self, slot: u64, bank_id: u64) -> Option<Vec<AccountRecord>> {
        let batch = self.batches.remove(&(slot, bank_id))?;
        self.records = self.records.saturating_sub(batch.len());
        self.release(&batch);
        Some(batch)
    }

    /// Whether a buffered write exists for `key`, meaning the store's own
    /// value for it is known to be behind the processing tip.
    pub fn holds(&self, key: &Pubkey) -> bool {
        self.held.contains_key(key)
    }

    fn release(&mut self, batch: &[AccountRecord]) {
        for record in batch {
            if let Some(n) = self.held.get_mut(&record.key) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    self.held.remove(&record.key);
                }
            }
        }
    }

    /// Drop a bank's writes, because it died.
    pub fn drop_bank(&mut self, slot: u64, bank_id: u64) -> usize {
        match self.batches.remove(&(slot, bank_id)) {
            Some(batch) => {
                self.records = self.records.saturating_sub(batch.len());
                self.release(&batch);
                batch.len()
            }
            None => 0,
        }
    }

    /// Drop everything at or below `slot` that has not been applied.
    ///
    /// Once `slot` is rooted no competing bank at or below it can ever root,
    /// so anything still buffered down there belongs to an abandoned fork.
    /// Returns how many records were discarded.
    pub fn prune_through(&mut self, slot: u64) -> usize {
        let doomed: Vec<BankKey> = self
            .batches
            .range(..=(slot, u64::MAX))
            .map(|(key, _)| *key)
            .collect();
        let mut dropped = 0;
        for key in doomed {
            if let Some(batch) = self.batches.remove(&key) {
                dropped += batch.len();
                self.records = self.records.saturating_sub(batch.len());
                self.release(&batch);
            }
        }
        dropped
    }

    /// Forget everything. Used when the plugin has already lost a write and
    /// its state is not worth the memory.
    pub fn clear(&mut self) -> usize {
        let dropped = self.records;
        self.batches.clear();
        self.held.clear();
        self.records = 0;
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use colored_index::Pubkey;

    fn record(n: u8) -> AccountRecord {
        AccountRecord::empty([n; 32] as Pubkey, u64::from(n) + 1)
    }

    #[test]
    fn writes_are_kept_per_bank_and_taken_on_root() {
        let mut pending = Pending::new();
        pending.buffer(10, 1, record(1), 100).unwrap();
        pending.buffer(10, 1, record(2), 100).unwrap();
        // A competing fork at the same slot.
        pending.buffer(10, 2, record(3), 100).unwrap();
        assert_eq!(pending.records(), 3);
        assert_eq!(pending.banks(), 2);

        let rooted = pending.take(10, 1).expect("bank 1 rooted");
        assert_eq!(rooted.len(), 2, "only that bank's writes");
        assert_eq!(pending.records(), 1, "the other fork is untouched");
    }

    #[test]
    fn a_dead_bank_is_discarded() {
        let mut pending = Pending::new();
        pending.buffer(10, 1, record(1), 100).unwrap();
        assert_eq!(pending.drop_bank(10, 1), 1);
        assert_eq!(pending.records(), 0);
        assert_eq!(pending.drop_bank(10, 1), 0, "dropping twice is harmless");
        assert!(pending.take(10, 1).is_none());
    }

    #[test]
    fn rooting_prunes_abandoned_forks_below_it() {
        let mut pending = Pending::new();
        pending.buffer(8, 1, record(1), 100).unwrap(); // an abandoned fork
        pending.buffer(10, 1, record(2), 100).unwrap(); // the one that roots
        pending.buffer(10, 9, record(3), 100).unwrap(); // its competitor
        pending.buffer(12, 1, record(4), 100).unwrap(); // still in flight

        let applied = pending.take(10, 1).expect("rooted");
        assert_eq!(applied.len(), 1);
        let dropped = pending.prune_through(10);
        assert_eq!(dropped, 2, "slot 8's fork and slot 10's competitor");
        assert_eq!(pending.records(), 1, "slot 12 survives");
        assert!(pending.take(12, 1).is_some());
    }

    #[test]
    fn the_buffer_refuses_rather_than_growing_without_bound() {
        let mut pending = Pending::new();
        pending.buffer(1, 1, record(1), 2).unwrap();
        pending.buffer(1, 1, record(2), 2).unwrap();
        assert_eq!(
            pending.buffer(1, 1, record(3), 2),
            Err(BufferFull {
                records: 2,
                limit: 2
            }),
            "a bank that never roots must not be allowed to exhaust memory"
        );
        assert_eq!(pending.records(), 2);
    }

    #[test]
    fn a_held_pubkey_is_known_stale_until_its_write_lands() {
        let mut pending = Pending::new();
        let key: Pubkey = [1u8; 32];
        assert!(!pending.holds(&key));
        pending.buffer(10, 1, record(1), 100).unwrap();
        assert!(pending.holds(&key), "a buffered write makes it stale");

        // The same account written again in a later slot: still held after the
        // first lands, because the second has not.
        pending.buffer(11, 1, record(1), 100).unwrap();
        pending.take(10, 1).expect("slot 10 rooted");
        assert!(pending.holds(&key), "slot 11's write is still pending");
        pending.take(11, 1).expect("slot 11 rooted");
        assert!(!pending.holds(&key), "now it is current");
    }

    #[test]
    fn dropping_and_pruning_release_their_pubkeys() {
        let mut pending = Pending::new();
        pending.buffer(10, 1, record(1), 100).unwrap();
        pending.buffer(12, 1, record(2), 100).unwrap();
        pending.drop_bank(10, 1);
        assert!(!pending.holds(&[1u8; 32]));
        pending.prune_through(12);
        assert!(!pending.holds(&[2u8; 32]));
    }

    #[test]
    fn clearing_forgets_everything() {
        let mut pending = Pending::new();
        for n in 0..5u8 {
            pending.buffer(u64::from(n), 1, record(n), 100).unwrap();
        }
        assert_eq!(pending.clear(), 5);
        assert_eq!(pending.records(), 0);
        assert_eq!(pending.banks(), 0);
    }
}

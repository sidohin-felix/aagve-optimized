//! Measuring a snapshot without loading it.
//!
//! Loading mainnet into MDBX needs room for the state; measuring it needs none.
//! This is the pass that answers the questions the design has been
//! extrapolating: how many accounts there really are, how large their data
//! really is, and what the store would therefore cost.

use {
    crate::appendvec,
    crate::{SnapshotError, map_file, storage_files},
    accounts_lt_hash::{LtHash, account_lt_hash},
    appendvec::AppendVecReader,
    std::path::Path,
};

/// Bucket boundaries for the data-size histogram, in bytes. Chosen around the
/// sizes that actually occur: 0 for lamport-only accounts, 165 for an SPL
/// token account, 128/256 for small program state, then powers of two.
pub const BUCKETS: [usize; 9] = [0, 1, 128, 165, 256, 1_024, 4_096, 65_536, 1_048_576];

#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub files: usize,
    /// Records read, including dead ones and duplicates across slots.
    pub records: usize,
    /// Records with zero lamports.
    pub dead: usize,
    /// Account data bytes, excluding headers.
    pub data_bytes: u64,
    /// On-disk bytes the records occupy, headers and alignment included.
    pub stored_bytes: u64,
    /// Total lamports over the records read. Not the cluster's capitalisation:
    /// duplicates across slots are counted more than once.
    pub lamports: u128,
    pub executable: usize,
    pub largest_data: usize,
    pub highest_slot: u64,
    /// Counts per [`BUCKETS`] bucket: `histogram[i]` counts records whose data
    /// length is at least `BUCKETS[i]` and below `BUCKETS[i + 1]`.
    pub histogram: [usize; BUCKETS.len()],
}

impl ScanReport {
    fn record_size(&mut self, data_len: usize) {
        let bucket = BUCKETS
            .iter()
            .rposition(|low| data_len >= *low)
            .unwrap_or(0);
        self.histogram[bucket] += 1;
    }

    /// Mean account data length.
    pub fn mean_data_len(&self) -> f64 {
        if self.records == 0 {
            return 0.0;
        }
        self.data_bytes as f64 / self.records as f64
    }

    /// What this many accounts would cost in the store's own encoding: a
    /// 50-byte record header plus the data, with the key held by the index
    /// rather than stored in the value.
    pub fn store_value_bytes(&self) -> u64 {
        self.data_bytes + 50 * self.records as u64
    }
}

/// Read every account under `dir` and measure it, without a store.
///
/// When `with_hash` is set, the accounts lattice hash of what was read is
/// computed too. Note that it is only the hash of the *state* if each pubkey
/// appeared once: a snapshot that holds several slots' copies of an account
/// would mix all of them in. Checking that is what loading into a store is
/// for.
pub fn scan(
    dir: impl AsRef<Path>,
    with_hash: bool,
    mut on_progress: impl FnMut(&ScanReport),
) -> Result<(ScanReport, Option<LtHash>), SnapshotError> {
    let files = storage_files(dir)?;
    let mut report = ScanReport::default();
    let mut hash = with_hash.then(LtHash::identity);
    let mut next_report = 1_000_000usize;

    for file in &files {
        report.files += 1;
        report.highest_slot = report.highest_slot.max(file.slot);
        let mapped = map_file(&file.path)?;
        let mut reader = AppendVecReader::new(&mapped);
        while let Some(next) = reader.next_account() {
            let account = next.map_err(|source| SnapshotError::Record {
                path: file.path.display().to_string(),
                source,
            })?;
            report.records += 1;
            let len = account.data.len();
            report.data_bytes += len as u64;
            report.stored_bytes += appendvec::aligned(appendvec::STORE_META_OVERHEAD + len) as u64;
            report.lamports += u128::from(account.lamports);
            report.largest_data = report.largest_data.max(len);
            if account.executable {
                report.executable += 1;
            }
            if account.is_dead() {
                report.dead += 1;
            }
            report.record_size(len);
            if let Some(hash) = hash.as_mut() {
                hash.mix_in(&account_lt_hash(
                    &account.pubkey,
                    account.lamports,
                    account.data,
                    account.executable,
                    &account.owner,
                ));
            }
            if report.records >= next_report {
                on_progress(&report);
                next_report = report.records + 1_000_000;
            }
        }
    }
    Ok((report, hash))
}

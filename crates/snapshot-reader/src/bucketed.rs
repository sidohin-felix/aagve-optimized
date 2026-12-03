//! A bootstrap that does not slow down as it runs.
//!
//! # The problem this exists for
//!
//! [`Loader::load`](crate::Loader::load) streams storage files in slot order
//! and puts each record straight into the store. Slot order is not key order,
//! so MDBX receives effectively random keys into a growing B-tree: pages split
//! instead of filling, and write amplification climbs with the tree. Measured
//! on a real mainnet snapshot, the rate fell from 1.08 GB/min to 0.30 GB/min
//! over the first hour and was still falling — a 3.6x decay with no floor in
//! sight.
//!
//! [`Loader::load_sorted_in_memory`](crate::Loader::load_sorted_in_memory)
//! avoids that by sorting first, so MDBX can append into filling pages. But it
//! holds every account in memory at once, which mainnet does not fit in.
//!
//! # What this does instead
//!
//! A bucket sort, in two passes:
//!
//! 1. Stream every storage file once, in slot order, and append each record to
//!    one of `N` bucket files chosen by the **leading bits of its pubkey**.
//! 2. For each bucket in ascending order: read it, sort by `(key, slot)`, keep
//!    the highest slot per key, and hand it to
//!    [`StateStore::bulk_load`](state_store::StateStore::bulk_load).
//!
//! Because a bucket is chosen by the key's leading bits and MDBX compares keys
//! lexicographically, processing buckets in order means every key arrives
//! greater than the last — so `APPEND` succeeds throughout and pages fill. The
//! sort cost is paid per bucket rather than over the whole set, and peak memory
//! is roughly `total / N` rather than `total`.
//!
//! Duplicate handling is identical to the sorted path: the same pubkey can
//! appear in several storage files at different slots, and the highest slot
//! wins. Both copies land in the same bucket, because the bucket depends only
//! on the key.

use {
    crate::{LoadReport, SnapshotError, appendvec::AppendVecReader, map_file},
    colored_index::{AccountRecord, Pubkey},
    state_store::StateStore,
    std::{
        fs::File,
        io::{BufReader, BufWriter, Read, Write},
        path::{Path, PathBuf},
    },
};

/// How many buckets by default.
///
/// 256 means the bucket is simply the first byte of the pubkey. Peak memory is
/// one bucket's worth, so roughly `total / 256` — about 400 MB over a mainnet
/// snapshot's ~100 GB of account data. It also keeps 256 open file handles,
/// which fits comfortably under a default 1024 descriptor limit; a much larger
/// bucket count would not.
pub const DEFAULT_BUCKETS: usize = 256;

/// Which bucket a key belongs in.
///
/// Takes the leading bits, so bucket order is key order. `buckets` must be a
/// power of two and at most 65536.
fn bucket_of(key: &Pubkey, buckets: usize) -> usize {
    debug_assert!(buckets.is_power_of_two());
    let top = u32::from(key[0]) << 8 | u32::from(key[1]);
    // Take the high bits of the 16-bit prefix.
    let shift = 16 - buckets.trailing_zeros();
    (top >> shift) as usize
}

/// A record as a bucket file holds it.
///
/// A private, temporary format: these files live only for the duration of one
/// bootstrap. Fixed fields first so the variable-length data is last.
fn write_record(out: &mut impl Write, rec: &AccountRecord) -> std::io::Result<()> {
    out.write_all(&rec.slot.to_le_bytes())?;
    out.write_all(&rec.key)?;
    out.write_all(&rec.lamports.to_le_bytes())?;
    out.write_all(&rec.rent_epoch.to_le_bytes())?;
    out.write_all(&rec.owner)?;
    out.write_all(&[u8::from(rec.executable)])?;
    let len = u32::try_from(rec.data.len()).unwrap_or(u32::MAX);
    out.write_all(&len.to_le_bytes())?;
    out.write_all(&rec.data)?;
    Ok(())
}

const FIXED: usize = 8 + 32 + 8 + 8 + 32 + 1 + 4;

/// Read one record back. `Ok(None)` at a clean end of file.
fn read_record(src: &mut impl Read) -> std::io::Result<Option<AccountRecord>> {
    let mut head = [0u8; FIXED];
    let mut filled = 0;
    while filled < FIXED {
        match src.read(&mut head[filled..])? {
            0 if filled == 0 => return Ok(None),
            0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "a bucket file ended inside a record header",
                ));
            }
            n => filled += n,
        }
    }
    let slot = u64::from_le_bytes(head[0..8].try_into().unwrap());
    let mut key = [0u8; 32];
    key.copy_from_slice(&head[8..40]);
    let lamports = u64::from_le_bytes(head[40..48].try_into().unwrap());
    let rent_epoch = u64::from_le_bytes(head[48..56].try_into().unwrap());
    let mut owner = [0u8; 32];
    owner.copy_from_slice(&head[56..88]);
    let executable = head[88] != 0;
    let data_len = u32::from_le_bytes(head[89..93].try_into().unwrap()) as usize;
    let mut data = vec![0u8; data_len];
    src.read_exact(&mut data)?;
    Ok(Some(AccountRecord {
        pre_image: colored_index::PreImage::Unknown,
        key,
        lamports,
        owner,
        executable,
        rent_epoch,
        data: std::sync::Arc::new(data),
        slot,
    }))
}

/// What a bucketed load did, beyond [`LoadReport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BucketReport {
    pub load: LoadReport,
    /// Buckets that held at least one record.
    pub buckets_used: usize,
    /// Records dropped as older duplicates of the same pubkey.
    pub duplicates: usize,
    /// The largest number of records any single bucket held, which is what
    /// bounded peak memory.
    pub largest_bucket: usize,
}

/// Load a snapshot into `store` without the rate decaying as it goes.
///
/// `work` is where bucket files are written; they are deleted as they are
/// consumed, so peak extra disk is roughly the account data plus one bucket.
pub fn load_bucketed(
    store: &mut StateStore,
    dir: impl AsRef<Path>,
    work: impl AsRef<Path>,
    buckets: usize,
) -> Result<BucketReport, SnapshotError> {
    load_bucketed_across(store, &[dir.as_ref().to_path_buf()], work, buckets)
}

/// As [`load_bucketed`], over several snapshot directories at once.
///
/// For a full archive and its incremental. The bucketed path needs no other
/// change to accept one: pass 2 already sorts each bucket by `(key, slot)` and
/// keeps the highest slot per pubkey, which is exactly how an incremental is
/// meant to be applied over its base. The only thing that was single-directory
/// about it was finding the files.
pub fn load_bucketed_across(
    store: &mut StateStore,
    dirs: &[PathBuf],
    work: impl AsRef<Path>,
    buckets: usize,
) -> Result<BucketReport, SnapshotError> {
    assert!(
        buckets.is_power_of_two() && (2..=65536).contains(&buckets),
        "buckets must be a power of two in 2..=65536"
    );
    let work = work.as_ref();
    std::fs::create_dir_all(work).map_err(|source| SnapshotError::Io {
        path: work.display().to_string(),
        source,
    })?;

    let files = crate::storage_files_across(dirs)?;
    let mut report = BucketReport::default();

    // ---- pass 1: scatter ------------------------------------------------
    let paths: Vec<PathBuf> = (0..buckets).map(|b| work.join(format!("b{b:05}"))).collect();
    {
        let mut writers = Vec::with_capacity(buckets);
        for p in &paths {
            let f = File::create(p).map_err(|source| SnapshotError::Io {
                path: p.display().to_string(),
                source,
            })?;
            writers.push(BufWriter::with_capacity(1 << 16, f));
        }

        for file in &files {
            report.load.files += 1;
            report.load.highest_slot = report.load.highest_slot.max(file.slot);
            let mapped = map_file(&file.path)?;
            let mut reader = AppendVecReader::new(&mapped);
            while let Some(next) = reader.next_account() {
                let account = next.map_err(|source| SnapshotError::Record {
                    path: file.path.display().to_string(),
                    source,
                })?;
                report.load.records += 1;
                report.load.data_bytes += account.data.len();
                if account.is_dead() {
                    report.load.dead += 1;
                }
                let rec = account.to_record(file.slot);
                let b = bucket_of(&rec.key, buckets);
                write_record(&mut writers[b], &rec).map_err(|source| SnapshotError::Io {
                    path: paths[b].display().to_string(),
                    source,
                })?;
            }
        }
        for (w, p) in writers.iter_mut().zip(&paths) {
            w.flush().map_err(|source| SnapshotError::Io {
                path: p.display().to_string(),
                source,
            })?;
        }
    }

    // ---- pass 2: sort each bucket and append ----------------------------
    for p in &paths {
        let mut records = Vec::new();
        {
            let f = File::open(p).map_err(|source| SnapshotError::Io {
                path: p.display().to_string(),
                source,
            })?;
            let mut src = BufReader::with_capacity(1 << 16, f);
            while let Some(rec) = read_record(&mut src).map_err(|source| SnapshotError::Io {
                path: p.display().to_string(),
                source,
            })? {
                records.push(rec);
            }
        }
        // Consume as we go, so peak disk is bounded by what is left.
        let _ = std::fs::remove_file(p);

        if records.is_empty() {
            continue;
        }
        report.buckets_used += 1;
        report.largest_bucket = report.largest_bucket.max(records.len());

        // Same rule as the sorted path: (key, slot) ascending puts the highest
        // slot for a pubkey last, so keeping the last of each run keeps the
        // newest version.
        records.sort_by(|a, b| a.key.cmp(&b.key).then(a.slot.cmp(&b.slot)));
        let mut winners: Vec<AccountRecord> = Vec::with_capacity(records.len());
        for rec in records {
            match winners.last_mut() {
                Some(prev) if prev.key == rec.key => {
                    *prev = rec;
                    report.duplicates += 1;
                }
                _ => winners.push(rec),
            }
        }

        let loaded = store.bulk_load(report.load.highest_slot, winners)?;
        report.load.flushes += 1;
        debug_assert!(loaded.loaded > 0);
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_order_is_key_order() {
        // The property the whole design rests on: if bucket(a) < bucket(b) then
        // a < b bytewise, so processing buckets in order feeds MDBX ascending
        // keys and APPEND keeps working.
        for buckets in [2usize, 16, 256, 4096, 65536] {
            let mut last = 0usize;
            for first in 0..=255u8 {
                for second in [0u8, 0x3f, 0x80, 0xff] {
                    let mut k = [0u8; 32];
                    k[0] = first;
                    k[1] = second;
                    let b = bucket_of(&k, buckets);
                    assert!(b < buckets, "bucket {b} out of range for {buckets}");
                    assert!(b >= last, "bucket order must not go backwards");
                    last = b;
                }
            }
        }
    }

    #[test]
    fn every_bucket_is_reachable_and_distinct() {
        // A bucket function that collapsed everything into one bucket would
        // pass the ordering test above and defeat the point.
        for buckets in [2usize, 256, 1024] {
            let mut seen = vec![false; buckets];
            for i in 0..buckets {
                let mut k = [0u8; 32];
                let shift = 16 - buckets.trailing_zeros();
                let top = (i as u32) << shift;
                k[0] = (top >> 8) as u8;
                k[1] = top as u8;
                seen[bucket_of(&k, buckets)] = true;
            }
            assert!(seen.into_iter().all(|s| s), "{buckets}: some bucket unused");
        }
    }

    #[test]
    fn a_record_survives_the_bucket_file_round_trip() {
        let rec = AccountRecord {
            pre_image: colored_index::PreImage::Unknown,
            key: [7u8; 32],
            lamports: 42,
            owner: [9u8; 32],
            executable: true,
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(vec![1, 2, 3, 4, 5]),
            slot: 12_345,
        };
        let mut buf = Vec::new();
        write_record(&mut buf, &rec).unwrap();
        let mut src = &buf[..];
        let back = read_record(&mut src).unwrap().unwrap();
        assert_eq!(back, rec);
        assert!(read_record(&mut src).unwrap().is_none(), "clean end of file");
    }

    #[test]
    fn an_empty_data_record_round_trips_too() {
        let rec = AccountRecord::empty_at([3u8; 32], 0, 9);
        let mut buf = Vec::new();
        write_record(&mut buf, &rec).unwrap();
        let back = read_record(&mut &buf[..]).unwrap().unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn a_truncated_bucket_file_is_an_error_not_a_silent_stop() {
        let rec = AccountRecord::empty_at([1u8; 32], 5, 1);
        let mut buf = Vec::new();
        write_record(&mut buf, &rec).unwrap();
        buf.truncate(FIXED - 3);
        let err = read_record(&mut &buf[..]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }
}

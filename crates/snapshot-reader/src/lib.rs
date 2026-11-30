//! Reading account state out of an Agave snapshot.
//!
//! Without this, the store has nothing real in it: the lattice hash has
//! nothing true to hash, the SVM has nothing true to execute, and the store's
//! size numbers are extrapolations from a measurement script rather than from
//! the state itself.
//!
//! # What a snapshot is
//!
//! A `snapshot-<slot>-<hash>.tar.zst` archive holds, among other things:
//!
//! ```text
//! version                     the snapshot format version
//! snapshots/<slot>/<slot>     the serialised bank, including the storage manifest
//! accounts/<slot>.<id>        the account storage files -- the actual state
//! ```
//!
//! The account files are what this reads. Their names carry the slot, which is
//! what makes [`latest wins`](Loader) possible without parsing the bank.
//!
//! # The two things that make a reader correct
//!
//! **How much of each file is real.** An AppendVec is allocated larger than it
//! is used and Agave records the written length in the bank's storage
//! manifest. This reader does not parse the bank, so it stops at the first
//! all-zero record header instead — see
//! [`AppendVecReader::next_account`](appendvec::AppendVecReader::next_account)
//! for why no real account can produce one. Where the exact length is known,
//! pass only that many bytes.
//!
//! **Which copy of a pubkey wins.** A pubkey can appear in several storage
//! files, one per slot it was written in, and the highest slot is the live
//! one. The filename gives the slot, so [`Loader`] processes files in
//! ascending slot order and lets later writes overwrite earlier ones. A
//! zero-lamport account at the highest slot means the account is gone, and the
//! store deletes it on flush.
//!
//! Processing in slot order rather than collecting into a map is what keeps
//! this streaming: mainnet has hundreds of millions of accounts and their
//! pubkeys alone would not fit in RAM.

pub mod appendvec;
pub mod bucketed;
pub mod scan;

use {
    appendvec::{AppendVecReader, ReadError},
    colored_index::{AccountRecord, Pubkey},
    state_store::{StateStore, StoreError},
    std::path::{Path, PathBuf},
};

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("reading {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("{path} is not a valid account storage file name; expected <slot>.<id>")]
    BadFileName { path: String },
    #[error("in {path}: {source}")]
    Record { path: String, source: ReadError },
    #[error("no account storage files found under {path}")]
    NoAccountFiles { path: String },
    #[error(
        "{a} and {b} both hold storage file {slot}.{id}; these are not a full \
         snapshot and its incremental"
    )]
    OverlappingStorage {
        a: String,
        b: String,
        slot: u64,
        id: u64,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// One account storage file, with the slot its name carries.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StorageFile {
    /// Sorted on first, which is what gives latest-slot-wins.
    pub slot: u64,
    pub id: u64,
    pub path: PathBuf,
}

/// List the account storage files under `dir`, in ascending slot order.
///
/// Accepts a snapshot's `accounts/` directory, the extracted snapshot root, a
/// running Agave's `accounts/run/`, or the accounts directory above it — so a
/// caller does not have to know which layout it has. A live node uses
/// `accounts/run/`, which is not the same shape as an extracted archive.
/// Whether a directory holds at least one `<slot>.<id>` file.
///
/// Used only to choose between the candidate layouts; the real parse happens
/// once, afterwards.
fn has_storage_files(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some((slot, id)) = name.split_once('.')
            && slot.parse::<u64>().is_ok()
            && id.parse::<u64>().is_ok()
        {
            return true;
        }
    }
    false
}

pub fn storage_files(dir: impl AsRef<Path>) -> Result<Vec<StorageFile>, SnapshotError> {
    let dir = dir.as_ref();

    // Where the storage files actually are depends on who produced them.
    // An extracted snapshot archive puts them in `accounts/`. A *running*
    // Agave puts them in `accounts/run/` -- which is the layout anyone
    // bootstrapping from a live node's accounts directory will hand us, and
    // pointing at `accounts/` there used to fail with "no account files"
    // despite 186k of them sitting one level down.
    //
    // Checked most specific first, so a directory containing both does not
    // resolve to the wrong one.
    let candidates = [
        dir.join("accounts").join("run"),
        dir.join("run"),
        dir.join("accounts"),
        dir.to_path_buf(),
    ];
    let search = candidates
        .iter()
        .find(|c| c.is_dir() && has_storage_files(c))
        .cloned()
        .unwrap_or_else(|| dir.to_path_buf());

    let entries = std::fs::read_dir(&search).map_err(|source| SnapshotError::Io {
        path: search.display().to_string(),
        source,
    })?;

    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| SnapshotError::Io {
            path: search.display().to_string(),
            source,
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // `<slot>.<id>`. Anything else in the directory is not ours to read.
        let Some((slot, id)) = name.split_once('.') else {
            continue;
        };
        let (Ok(slot), Ok(id)) = (slot.parse::<u64>(), id.parse::<u64>()) else {
            continue;
        };
        found.push(StorageFile { slot, id, path });
    }
    if found.is_empty() {
        return Err(SnapshotError::NoAccountFiles {
            path: search.display().to_string(),
        });
    }
    found.sort();
    Ok(found)
}

/// List the storage files of several snapshot directories as one ascending
/// slot order.
///
/// This exists for a full snapshot archive and its incremental. Agave's
/// incremental holds the storages for `(base_slot, incremental_slot]` and the
/// full holds everything at or below `base_slot`, so the two sets are disjoint
/// in slot and the merged order is just the concatenation sorted again. Both
/// loaders already resolve a pubkey by highest slot, so nothing about the
/// merge is special-cased further down: an account the incremental rewrote
/// wins because its slot is higher, and an account it deleted wins the same
/// way, as a zero-lamport record.
///
/// A storage file present in two of the directories is refused rather than
/// read twice. Highest-slot-wins would survive it, but it means the caller's
/// belief about these directories is wrong -- the same directory passed twice,
/// or an incremental paired with a full it was not based on -- and a quiet
/// success there would be a store silently missing whatever the real pair
/// would have contributed.
pub fn storage_files_across(
    dirs: &[PathBuf],
) -> Result<Vec<StorageFile>, SnapshotError> {
    let mut found: Vec<StorageFile> = Vec::new();
    let mut origin: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        for file in storage_files(dir)? {
            if let Some(i) = found
                .iter()
                .position(|f| f.slot == file.slot && f.id == file.id)
            {
                return Err(SnapshotError::OverlappingStorage {
                    a: origin[i].display().to_string(),
                    b: dir.display().to_string(),
                    slot: file.slot,
                    id: file.id,
                });
            }
            found.push(file);
            origin.push(dir.clone());
        }
    }
    found.sort();
    Ok(found)
}

/// What a load did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadReport {
    /// Storage files read.
    pub files: usize,
    /// Records read, including dead ones and including several for one pubkey.
    pub records: usize,
    /// Records with zero lamports, which mean the account is gone.
    pub dead: usize,
    /// Account data bytes read, excluding the 136-byte headers.
    pub data_bytes: usize,
    /// The highest slot any file was named for.
    pub highest_slot: u64,
    /// Flushes performed while loading.
    pub flushes: usize,
}

/// Loads a snapshot's accounts into a [`StateStore`].
///
/// Streams: files are read in ascending slot order and records are written
/// straight through, with a flush every `flush_every` records, after which the
/// RAM tier is aged, evicted and reclaimed so residency stays bounded. The
/// flush alone does not bound it: a clean record still holds its slab slot.
/// Nothing accumulates per-account state, so this works at mainnet scale.
pub struct Loader {
    flush_every: usize,
}

impl Default for Loader {
    fn default() -> Self {
        Self::new()
    }
}

impl Loader {
    pub fn new() -> Self {
        // Enough that a flush amortises over a decent batch, small enough that
        // the RAM tier is not asked to hold more than it has room for. A
        // caller that knows its store's capacity should set this.
        Self {
            flush_every: 100_000,
        }
    }

    pub fn flush_every(mut self, records: usize) -> Self {
        self.flush_every = records.max(1);
        self
    }

    /// Load every account under `dir` into `store`, holding nothing per-account
    /// in memory.
    ///
    /// The store ends up holding the state as of the highest slot seen, and its
    /// checkpoint is set to that slot.
    ///
    /// # This is the slow path, measurably
    ///
    /// Accounts arrive in slot order, so MDBX sees random key insertions and
    /// splits pages it could have filled. Measured over two million accounts
    /// with a mean data length of 165 bytes (`examples/load_cost.rs`):
    ///
    /// | | on disk | rate |
    /// | --- | --- | --- |
    /// | this, slot order | 671 B/account | 71,000/s |
    /// | [`Loader::load_sorted_in_memory`], key order | 319 B/account | 258,000/s |
    ///
    /// So a key-sorted bootstrap is **2.1x smaller on disk and 3.6x faster**.
    /// Use it when the snapshot fits in RAM. At mainnet scale neither fits, and
    /// the right answer is an external sort — see `docs/snapshot-bootstrap.md`.
    pub fn load(
        &self,
        store: &mut StateStore,
        dir: impl AsRef<Path>,
    ) -> Result<LoadReport, SnapshotError> {
        self.load_across(store, &[dir.as_ref().to_path_buf()])
    }

    /// As [`Loader::load`], over several snapshot directories at once.
    ///
    /// For a full archive and its incremental. See [`storage_files_across`]
    /// for why the merge needs nothing but the slot order it already has.
    pub fn load_across(
        &self,
        store: &mut StateStore,
        dirs: &[PathBuf],
    ) -> Result<LoadReport, SnapshotError> {
        let files = storage_files_across(dirs)?;
        let mut report = LoadReport::default();
        let mut since_flush = 0usize;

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
                report.data_bytes += account.data.len();
                if account.is_dead() {
                    report.dead += 1;
                }
                // A dead account is written too: `put` with zero lamports is
                // how a deletion reaches the store, and it must override an
                // earlier live write of the same pubkey.
                store.put(account.to_record(file.slot))?;
                since_flush += 1;

                if since_flush >= self.flush_every {
                    store.flush(file.slot)?;
                    // Flushing bounds *dirty* data, not residency: a flushed
                    // record is clean but still occupies its slab slot. The
                    // comment above used to claim the flush bounded RAM; it
                    // does not, and a mainnet-sized load died with SlabFull
                    // after 2.5 GB because nothing was ever evicted.
                    //
                    // A bootstrap writes and never reads, so residency buys
                    // nothing here. `age` clears the referenced bits so CLOCK
                    // will give the slots up, `evict` retires them, and
                    // `maintain` reclaims -- retire alone does not free, by
                    // design, because a reader may still hold the slot.
                    store.age();
                    store.evict(usize::MAX);
                    store.maintain();
                    report.flushes += 1;
                    since_flush = 0;
                }
            }
        }

        // The final flush settles the checkpoint at the highest slot, so the
        // store reports the slot its state actually corresponds to.
        store.flush(report.highest_slot)?;
        store.maintain();
        report.flushes += 1;
        Ok(report)
    }
}

impl Loader {
    /// Load by sorting every record by key first, then appending.
    ///
    /// Much cheaper per account than [`Loader::load`] — MDBX fills leaf pages
    /// instead of splitting them — at the cost of holding **every account in
    /// memory at once**. At roughly 165 bytes of data plus 32 of key plus the
    /// record's own fields, a hundred million accounts would need tens of
    /// gigabytes, so this is for snapshots that fit: a test cluster, a
    /// development ledger, a verification run. Mainnet needs an external sort.
    ///
    /// Requires an **empty store**: it drops closed accounts rather than
    /// writing them, which is only correct when there is nothing for them to
    /// delete.
    pub fn load_sorted_in_memory(
        &self,
        store: &mut StateStore,
        dir: impl AsRef<Path>,
    ) -> Result<LoadReport, SnapshotError> {
        self.load_sorted_in_memory_across(store, &[dir.as_ref().to_path_buf()])
    }

    /// As [`Loader::load_sorted_in_memory`], over several snapshot
    /// directories at once. See [`storage_files_across`].
    pub fn load_sorted_in_memory_across(
        &self,
        store: &mut StateStore,
        dirs: &[PathBuf],
    ) -> Result<LoadReport, SnapshotError> {
        let files = storage_files_across(dirs)?;
        let mut report = LoadReport::default();

        // (key, slot, record). Sorting on (key, slot) puts every copy of a
        // pubkey together with the highest slot last, so a single pass keeps
        // the winner -- the same latest-wins rule as `load`, decided here
        // rather than by overwriting.
        let mut all: Vec<(Pubkey, u64, AccountRecord)> = Vec::new();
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
                report.data_bytes += account.data.len();
                if account.is_dead() {
                    report.dead += 1;
                }
                all.push((account.pubkey, file.slot, account.to_record(file.slot)));
            }
        }

        all.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

        let mut winners: Vec<AccountRecord> = Vec::new();
        let mut i = 0;
        while i < all.len() {
            // The last entry for this key is the highest slot.
            let mut j = i;
            while j + 1 < all.len() && all[j + 1].0 == all[i].0 {
                j += 1;
            }
            let (_, _, record) = &all[j];
            // A closed account has nothing to delete in an empty store, so it
            // is simply not written.
            if record.lamports != 0 {
                winners.push(record.clone());
            }
            i = j + 1;
        }
        drop(all);

        let loaded = store.bulk_load(report.highest_slot, winners)?;
        debug_assert_eq!(loaded.out_of_order, 0, "the input was sorted by key");
        // bulk_load has already committed the records, the hash and the
        // checkpoint. The flush is here only to settle anything the index
        // still holds, and is a no-op in the usual case.
        store.flush(report.highest_slot)?;
        store.maintain();
        report.flushes = 1;
        Ok(report)
    }
}

/// Map a storage file for reading.
///
/// Mapped rather than read: a mainnet storage file is hundreds of megabytes and
/// the records are walked once, so there is no reason to copy it into the heap
/// first.
pub(crate) fn map_file(path: &Path) -> Result<memmap2::Mmap, SnapshotError> {
    let file = std::fs::File::open(path).map_err(|source| SnapshotError::Io {
        path: path.display().to_string(),
        source,
    })?;
    // SAFETY: the file is read-only here and the records are parsed with bounds
    // checks. A concurrent truncation by another process would be unsound, so
    // this must only be pointed at a snapshot nothing else is writing — which
    // is what an extracted snapshot is.
    unsafe { memmap2::Mmap::map(&file) }.map_err(|source| SnapshotError::Io {
        path: path.display().to_string(),
        source,
    })
}

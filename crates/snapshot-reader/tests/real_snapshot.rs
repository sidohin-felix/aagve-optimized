//! The hash, checked against a real validator's.
//!
//! Everything else about the accounts lattice hash in this repo is
//! self-consistency: the incremental total matches a rescan, the per-account
//! input matches Agave's known-answer vector. None of it proved that the hash
//! over a *whole real state* equals what Agave records for that state.
//!
//! This does. `tests/fixtures/archive/snapshot-100-<hash>.tar.zst` was produced
//! by `solana-test-validator 5.0.0-alpha.1 (src:00350cc5)` running a real
//! single-node cluster through its real snapshot pipeline. And the hash in that
//! filename is not decoration — Agave builds it from the bank's own recorded
//! value:
//!
//! ```text
//! // snapshots/src/snapshot_hash.rs
//! impl SnapshotHash {
//!     pub fn new(accounts_lt_hash_checksum: AccountsLtHashChecksum) -> Self {
//!         Self(Hash::new_from_array(accounts_lt_hash_checksum.0))
//!     }
//! }
//! // snapshots/src/snapshot_package.rs:50
//! let hash = SnapshotHash::new(bank_fields_to_serialize.accounts_lt_hash.0.checksum());
//! ```
//!
//! So the filename carries the base58 of the bank's accounts-lattice-hash
//! checksum. If this repo computes the same value from the account files alone,
//! its hash *is* Agave's, over a state Agave built.
//!
//! What this does not establish: mainnet scale or population. This is 349
//! accounts from a fresh cluster, not 500 million from the live chain.

use {
    snapshot_reader::{Loader, scan::scan, storage_files},
    state_store::{StateStore, StoreConfig},
    std::path::{Path, PathBuf},
};

fn archive_path() -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archive");
    std::fs::read_dir(&dir)
        .expect("fixture dir")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with(".tar.zst"))
        .expect("a .tar.zst fixture")
}

/// The slot and the base58 hash Agave put in the archive's name.
fn slot_and_hash_from_name(path: &Path) -> (u64, String) {
    let name = path.file_name().unwrap().to_string_lossy();
    let rest = name
        .strip_prefix("snapshot-")
        .expect("named snapshot-<slot>-<hash>.tar.zst");
    let (slot, rest) = rest.split_once('-').expect("slot then hash");
    let hash = rest.strip_suffix(".tar.zst").expect(".tar.zst");
    (slot.parse().expect("slot is a u64"), hash.to_string())
}

/// Unpack the archive into a temp dir. Reading archives is not a library
/// feature, so this is test-only.
fn unpack(into: &Path) {
    let file = std::fs::File::open(archive_path()).expect("open the archive");
    let decoded = zstd::Decoder::new(file).expect("zstd");
    let mut archive = tar::Archive::new(decoded);
    archive.unpack(into).expect("unpack");
    // Agave writes the storage files with no permission bits, which the
    // archive preserves; they have to be readable to be read.
    fix_permissions(&into.join("accounts"));
}

#[cfg(unix)]
fn fix_permissions(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let _ = std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(not(unix))]
fn fix_permissions(_dir: &Path) {}

/// The headline: our hash over the account files equals the hash Agave
/// recorded for this state.
#[test]
fn our_lattice_hash_matches_the_validators_recorded_hash() {
    let (slot, expected) = slot_and_hash_from_name(&archive_path());
    assert_eq!(slot, 100);

    let dir = tempfile::tempdir().expect("tempdir");
    unpack(dir.path());

    let files = storage_files(dir.path()).expect("the archive has account files");
    assert_eq!(files.len(), 2, "two storage files, slots 0 and 100");
    assert_eq!(files[0].slot, 0);
    assert_eq!(files[1].slot, 100);

    let (report, hash) = scan(dir.path(), true, |_| {}).expect("scan");
    let hash = hash.expect("asked for the hash");

    assert_eq!(report.records, 349, "the state this cluster produced");
    assert_eq!(report.dead, 0, "a fresh cluster has closed nothing");
    assert!(
        report.executable >= 1,
        "the loaders and programs are in here"
    );

    assert_eq!(
        hash.checksum().to_string(),
        expected,
        "our accounts lattice hash disagrees with the one this validator \
         recorded for slot {slot}"
    );
}

/// And through the store, which is the path a bootstrap actually takes: load
/// the accounts, then the store's own incrementally maintained hash must be
/// the validator's hash too.
#[test]
fn loading_the_snapshot_gives_the_store_the_validators_hash() {
    let (slot, expected) = slot_and_hash_from_name(&archive_path());

    let dir = tempfile::tempdir().expect("tempdir");
    unpack(dir.path());

    let store_dir = tempfile::tempdir().expect("tempdir");
    let mut store = StateStore::open(
        store_dir.path(),
        StoreConfig {
            active_accounts: 4096,
            record_capacity: 8192,
            ..StoreConfig::default()
        },
    )
    .expect("open");

    let report = Loader::new()
        .load_sorted_in_memory(&mut store, dir.path())
        .expect("load the snapshot");
    assert_eq!(report.records, 349);
    assert_eq!(report.highest_slot, slot);

    assert_eq!(
        store.lt_hash_checksum().to_string(),
        expected,
        "after loading a real snapshot the store's hash must be the \
         validator's hash"
    );
    // And the incremental total still agrees with a full rescan of MDBX.
    assert_eq!(*store.lt_hash(), store.recompute_lt_hash().expect("rescan"));
    assert_eq!(
        store.checkpoint().expect("checkpoint").map(|c| c.slot),
        Some(slot)
    );
}

/// The streaming load path must reach the same state as the sorted one on real
/// data, not just on the hand-built fixture.
#[test]
fn both_load_paths_agree_on_the_real_snapshot() {
    let (_, expected) = slot_and_hash_from_name(&archive_path());

    let dir = tempfile::tempdir().expect("tempdir");
    unpack(dir.path());

    let cfg = StoreConfig {
        active_accounts: 4096,
        record_capacity: 8192,
        ..StoreConfig::default()
    };
    let store_dir = tempfile::tempdir().expect("tempdir");
    let mut streamed = StateStore::open(store_dir.path(), cfg).expect("open");
    Loader::new()
        .flush_every(64)
        .load(&mut streamed, dir.path())
        .expect("streaming load");

    assert_eq!(
        streamed.lt_hash_checksum().to_string(),
        expected,
        "the streaming path must reach the validator's hash too"
    );
}

/// The strongest statement available about authoritative mode's bootstrap:
/// the numbers handed to Agave in place of its own index generation, derived
/// from a real validator's snapshot, agree with what that validator recorded.
///
/// `scan_for_bootstrap` is what `generate_index_from` returns when the source
/// is authoritative. If its hash were wrong, the bank would fail verification
/// at startup; if its capitalization were wrong, it would fail against the
/// bank's own figure. So this checks the two that are externally verifiable.
#[test]
fn the_bootstrap_scan_reproduces_the_validators_recorded_hash() {
    let (slot, expected) = slot_and_hash_from_name(&archive_path());

    let dir = tempfile::tempdir().expect("tempdir");
    unpack(dir.path());

    let store_dir = tempfile::tempdir().expect("tempdir");
    let mut store = StateStore::open(
        store_dir.path(),
        StoreConfig {
            active_accounts: 4096,
            record_capacity: 8192,
            ..StoreConfig::default()
        },
    )
    .expect("open");

    let report = Loader::new()
        .load_sorted_in_memory(&mut store, dir.path())
        .expect("load the snapshot");
    assert_eq!(report.records, 349);
    assert_eq!(report.highest_slot, slot);

    // Agave asks for exactly these two owners (INDEX_OWNERS_OF_INTEREST).
    let stake: [u8; 32] = solana_sdk_ids::stake::ID.to_bytes();
    let vote: [u8; 32] = solana_sdk_ids::vote::ID.to_bytes();
    let info = store
        .scan_for_bootstrap(&[stake, vote])
        .expect("bootstrap scan");

    // 1. The hash Agave would verify the rebuilt bank against.
    assert_eq!(
        info.lt_hash.checksum().to_string(),
        expected,
        "the hash handed to generate_index must be the validator's own"
    );
    // 2. It also has to equal the incrementally maintained one, or the two
    //    halves of this store disagree with each other.
    assert_eq!(&info.lt_hash, store.lt_hash());

    // 3. Capitalization is checked against the bank's figure, so it must at
    //    least be the sum of what the snapshot contained.
    assert!(
        info.capitalization > 0,
        "a real cluster has a nonzero supply"
    );
    assert_eq!(
        info.live_accounts + info.zero_lamport_records,
        349,
        "every record the snapshot held is accounted for, live or closed"
    );

    // 4. The owner lists are what the stakes cache is built from. This cluster
    //    is a single-node test validator, so it has exactly one vote account
    //    and one stake account -- which is the point: the lists are derived,
    //    not guessed.
    let votes = &info.pubkeys_by_owner[&vote];
    let stakes = &info.pubkeys_by_owner[&stake];
    println!(
        "vote-owned: {}, stake-owned: {}, live: {}, closed: {}, capitalization: {}",
        votes.len(),
        stakes.len(),
        info.live_accounts,
        info.zero_lamport_records,
        info.capitalization
    );
    let mut sorted = votes.clone();
    sorted.sort_unstable();
    assert_eq!(votes, &sorted, "Agave documents these as sorted");
}

/// The bucketed loader must reach byte-identical state to the sorted one.
///
/// It exists for speed, so the only thing that makes it acceptable is that it
/// changes nothing about the result. Checked against a real validator's
/// snapshot, and against that validator's own recorded hash, so "identical"
/// is anchored to something external rather than to our other implementation.
#[test]
fn bucketed_and_sorted_loads_agree_on_the_real_snapshot() {
    use snapshot_reader::bucketed::load_bucketed;

    let (slot, expected) = slot_and_hash_from_name(&archive_path());
    let dir = tempfile::tempdir().expect("tempdir");
    unpack(dir.path());

    let cfg = || StoreConfig {
        active_accounts: 4096,
        record_capacity: 8192,
        ..StoreConfig::default()
    };

    // The sorted path, as the reference.
    let sorted_dir = tempfile::tempdir().expect("tempdir");
    let mut sorted = StateStore::open(sorted_dir.path(), cfg()).expect("open");
    let sorted_report = Loader::new()
        .load_sorted_in_memory(&mut sorted, dir.path())
        .expect("sorted load");

    // The bucketed path. A small bucket count so several buckets are actually
    // used on a 349-account fixture.
    let bucket_dir = tempfile::tempdir().expect("tempdir");
    let work = tempfile::tempdir().expect("tempdir");
    let mut bucketed = StateStore::open(bucket_dir.path(), cfg()).expect("open");
    let report = load_bucketed(&mut bucketed, dir.path(), work.path(), 16).expect("bucketed load");

    assert_eq!(report.load.records, sorted_report.records, "same records read");
    assert_eq!(report.load.files, sorted_report.files, "same files read");
    assert_eq!(report.load.highest_slot, slot);
    assert!(report.buckets_used > 1, "the test should exercise several buckets");

    // The two independent things that must match.
    assert_eq!(
        bucketed.lt_hash_checksum().to_string(),
        sorted.lt_hash_checksum().to_string(),
        "the two loaders disagree about the state they produced"
    );
    assert_eq!(
        bucketed.lt_hash_checksum().to_string(),
        expected,
        "and it must still be the validator's own hash"
    );
    assert_eq!(
        bucketed.checkpoint().unwrap().map(|c| c.slot),
        Some(slot),
        "checkpoint must be the highest slot, so replay resumes correctly"
    );

    // Bucket files are temporary and must not be left behind.
    let leftover = std::fs::read_dir(work.path()).unwrap().count();
    assert_eq!(leftover, 0, "bucket files should be consumed as they are read");

    println!(
        "buckets used {}, largest {}, duplicates dropped {}",
        report.buckets_used, report.largest_bucket, report.duplicates
    );
}

/// Latest slot must win, and the bucket a record lands in must not depend on
/// its slot — otherwise two versions of one account could end up in different
/// buckets and both survive.
#[test]
fn bucketed_keeps_the_newest_version_of_a_duplicated_account() {
    use {
        colored_index::AccountRecord,
        snapshot_reader::bucketed::load_bucketed,
    };

    fn key_of(n: u64) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0] = (n % 251) as u8;
        k[1] = (n / 251) as u8;
        k[8..16].copy_from_slice(&n.to_le_bytes());
        k
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let accounts = dir.path().join("accounts");
    std::fs::create_dir_all(&accounts).unwrap();

    // Same 50 pubkeys in three files at rising slots, with rising lamports.
    for (i, slot) in [10u64, 20, 30].iter().enumerate() {
        let mut bytes = Vec::new();
        for n in 0..50u64 {
            let mut rec = vec![0u8; 136];
            rec[8..16].copy_from_slice(&0u64.to_le_bytes());
            rec[16..48].copy_from_slice(&key_of(n));
            // lamports encode which file wrote them
            rec[48..56].copy_from_slice(&(1_000 + (i as u64) * 100 + n).to_le_bytes());
            rec[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
            bytes.extend_from_slice(&rec);
        }
        std::fs::write(accounts.join(format!("{slot}.0")), &bytes).unwrap();
    }

    let store_dir = tempfile::tempdir().expect("tempdir");
    let work = tempfile::tempdir().expect("tempdir");
    let mut store = StateStore::open(
        store_dir.path(),
        StoreConfig {
            active_accounts: 1024,
            record_capacity: 2048,
            ..StoreConfig::default()
        },
    )
    .expect("open");

    let report = load_bucketed(&mut store, dir.path(), work.path(), 64).expect("load");
    assert_eq!(report.load.records, 150, "all three copies were read");
    assert_eq!(report.duplicates, 100, "two older copies per key were dropped");

    // Slot 30 wrote lamports 1_200 + n.
    for n in 0..50u64 {
        let got = store.get(&key_of(n)).unwrap().unwrap();
        assert_eq!(
            got.lamports,
            1_200 + n,
            "key {n} kept the wrong version; slot 30 should win"
        );
        assert_eq!(got.slot, 30);
    }
    let _ = AccountRecord::empty([0u8; 32], 0);
}

//! Loading a full snapshot together with its incremental.
//!
//! Agave's incremental archive holds the account storages for
//! `(base_slot, incremental_slot]`, so a store loaded from both ends up at the
//! incremental's slot instead of the full archive's -- which is the difference
//! between replaying tens of thousands of slots and not. Both loaders already
//! resolve a pubkey by highest slot, so composing a pair needs no new merge
//! rule; what it needs is for the file enumeration to span both directories
//! and for nothing else to quietly assume one.
//!
//! The case these tests exist for is the third one: an account *deleted* in
//! the incremental's range arrives as a zero-lamport record and has to win
//! over its live version in the full archive. That is the same misconception
//! behind the bank hash divergences at mainnet slots 475287656 and 475287741,
//! by a third route -- a store that keeps a deleted account is a store that
//! answers reads with an account the cluster says is gone.

use {
    snapshot_reader::{Loader, SnapshotError, bucketed::load_bucketed_across, storage_files_across},
    state_store::{StateStore, StoreConfig},
    std::path::{Path, PathBuf},
};

/// The record layout, as `tests/appendvec.rs` lays it out by hand. Duplicated
/// rather than shared because each integration test file is its own crate.
fn record(pubkey: u8, lamports: u64, data: &[u8]) -> Vec<u8> {
    const OVERHEAD: usize = 136;
    let mut out = vec![0u8; OVERHEAD];
    out[0..8].copy_from_slice(&7u64.to_le_bytes()); // write_version, ignored
    out[8..16].copy_from_slice(&(data.len() as u64).to_le_bytes());
    out[16..48].copy_from_slice(&[pubkey; 32]);
    out[48..56].copy_from_slice(&lamports.to_le_bytes());
    out[56..64].copy_from_slice(&u64::MAX.to_le_bytes()); // rent_epoch
    out[64..96].copy_from_slice(&[0x11; 32]); // owner
    out.extend_from_slice(data);
    out.resize((out.len() + 7) & !7, 0);
    out
}

/// Write one storage file named `<slot>.<id>` under `<dir>/accounts/`.
fn storage(dir: &Path, slot: u64, id: u64, records: &[Vec<u8>]) {
    let accounts = dir.join("accounts");
    std::fs::create_dir_all(&accounts).expect("mkdir");
    let mut bytes = Vec::new();
    for r in records {
        bytes.extend_from_slice(r);
    }
    std::fs::write(accounts.join(format!("{slot}.{id}")), bytes).expect("write storage");
}

const A: u8 = 0xA1; // rewritten by the incremental
const B: u8 = 0xB2; // deleted by the incremental
const C: u8 = 0xC3; // created by the incremental
const D: u8 = 0xD4; // untouched, so only the full archive has it

/// A full archive at slot 100 and an incremental at 150 based on it.
fn pair(root: &Path) -> (PathBuf, PathBuf) {
    let full = root.join("full");
    let inc = root.join("inc");
    storage(
        &full,
        100,
        1,
        &[
            record(A, 500, &[1, 2, 3]),
            record(B, 900, &[4]),
            record(D, 7, &[]),
        ],
    );
    storage(
        &inc,
        150,
        1,
        &[
            record(A, 777, &[9, 9]),
            record(B, 0, &[]), // closed in the incremental's range
            record(C, 42, &[5, 5, 5]),
        ],
    );
    (full, inc)
}

fn open_store(dir: &Path) -> StateStore {
    StateStore::open(
        dir,
        StoreConfig {
            active_accounts: 1024,
            record_capacity: 4096,
            ..StoreConfig::default()
        },
    )
    .expect("open store")
}

fn assert_composed(store: &StateStore, which: &str) {
    let a = store
        .get_uncached(&[A; 32])
        .expect("read A")
        .unwrap_or_else(|| panic!("{which}: A must exist"));
    assert_eq!(a.lamports, 777, "{which}: the incremental's A must win");
    assert_eq!(a.slot, 150, "{which}: at the incremental's slot");
    assert_eq!(&a.data[..], &[9, 9], "{which}: with the incremental's data");

    assert!(
        store.get_uncached(&[B; 32]).expect("read B").is_none(),
        "{which}: B was closed in the incremental's range, so the store must not \
         hold it -- this is the 741 bug class"
    );

    let c = store
        .get_uncached(&[C; 32])
        .expect("read C")
        .unwrap_or_else(|| panic!("{which}: C must exist"));
    assert_eq!(c.lamports, 42, "{which}: C came from the incremental");

    let d = store
        .get_uncached(&[D; 32])
        .expect("read D")
        .unwrap_or_else(|| panic!("{which}: D must exist"));
    assert_eq!(
        d.lamports, 7,
        "{which}: D is only in the full archive and must survive the merge"
    );
    assert_eq!(d.slot, 100, "{which}: still at the full archive's slot");

    assert_eq!(
        store.checkpoint().expect("checkpoint").map(|c| c.slot),
        Some(150),
        "{which}: the store is as of the incremental's slot, not the full's"
    );
}

#[test]
fn the_bucketed_path_composes_a_pair() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (full, inc) = pair(tmp.path());
    let mut store = open_store(&tmp.path().join("store"));
    let report = load_bucketed_across(
        &mut store,
        &[full, inc],
        tmp.path().join("work"),
        2,
    )
    .expect("load the pair");
    assert_eq!(report.load.files, 2, "both storage files were read");
    assert_eq!(report.load.highest_slot, 150);
    // A and B each appear twice across the pair; the older copy of each is the
    // duplicate that gets dropped.
    assert_eq!(report.duplicates, 2, "one older copy each of A and B");
    assert_composed(&store, "bucketed");
}

#[test]
fn the_streaming_path_composes_a_pair_the_same_way() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (full, inc) = pair(tmp.path());
    let mut store = open_store(&tmp.path().join("store"));
    let report = Loader::new()
        .load_across(&mut store, &[full, inc])
        .expect("load the pair");
    assert_eq!(report.files, 2);
    assert_eq!(report.highest_slot, 150);
    assert_composed(&store, "streaming");
}

/// The order the directories are given in must not matter: the merge is
/// decided by the slot in each file's name, not by the argument order. A
/// loader that relied on the order would still pass the tests above.
#[test]
fn the_directory_order_does_not_decide_the_winner() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (full, inc) = pair(tmp.path());
    let mut store = open_store(&tmp.path().join("store"));
    Loader::new()
        .load_across(&mut store, &[inc, full])
        .expect("load the pair reversed");
    assert_composed(&store, "reversed");
}

/// Reading a storage file twice is refused, because it means the caller's
/// belief about these directories is wrong -- the same directory passed twice,
/// or an incremental paired with a full it was not based on. Highest-slot-wins
/// would survive it, which is exactly why it has to be refused here: the load
/// would succeed and the store would be missing whatever the real pair would
/// have contributed.
#[test]
fn the_same_directory_twice_is_refused() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (full, _inc) = pair(tmp.path());
    let err = storage_files_across(&[full.clone(), full.clone()]).expect_err("must refuse");
    match err {
        SnapshotError::OverlappingStorage { slot, id, .. } => {
            assert_eq!((slot, id), (100, 1));
        }
        other => panic!("wrong error: {other}"),
    }
}

/// One directory still works, which is the path every existing caller takes.
#[test]
fn a_single_directory_is_unchanged() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (full, _inc) = pair(tmp.path());
    let files = storage_files_across(&[full]).expect("list");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].slot, 100);
}

/// The control for the tests above. Without the incremental the store is as of
/// the full archive, so every assertion in `assert_composed` is false -- which
/// is what makes those tests evidence that the pair is doing the work, rather
/// than evidence that a store loaded from anything holds plausible accounts.
#[test]
fn without_the_incremental_the_store_is_as_of_the_full_archive() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (full, _inc) = pair(tmp.path());
    let mut store = open_store(&tmp.path().join("store"));
    Loader::new()
        .load_across(&mut store, &[full])
        .expect("load the full archive alone");

    let a = store.get_uncached(&[A; 32]).expect("read A").expect("A");
    assert_eq!(a.lamports, 500, "the full archive's A");
    assert!(
        store.get_uncached(&[B; 32]).expect("read B").is_some(),
        "B is still live at the full archive's slot; only the incremental closes it"
    );
    assert!(
        store.get_uncached(&[C; 32]).expect("read C").is_none(),
        "C does not exist yet at the full archive's slot"
    );
    assert_eq!(
        store.checkpoint().expect("checkpoint").map(|c| c.slot),
        Some(100),
    );
}

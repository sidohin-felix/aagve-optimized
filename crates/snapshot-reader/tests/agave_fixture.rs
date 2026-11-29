//! Reading a file Agave itself wrote.
//!
//! `tests/appendvec.rs` pins the arithmetic against bytes this repo lays out by
//! hand, which proves self-consistency and nothing more. This is the test that
//! establishes the layout is *Agave's*: the fixture under `tests/fixtures/` was
//! produced by `AppendVec::append_accounts` in Agave 5.0.0-alpha.1, and the
//! manifest beside it was printed by Agave from the same accounts.
//!
//! The manifest carries each account's own accounts-lattice-hash checksum,
//! which covers lamports, data, executable, owner and pubkey together. So one
//! comparison per account validates every hashed field at once, and in a way
//! that is sensitive to field *order* — a reader that swapped `owner` and
//! `pubkey` would decode plausible-looking accounts and fail here. `rent_epoch`
//! is checked separately because Agave does not hash it.
//!
//! Regenerate with `accounts-db/examples/gen_appendvec.rs` (see
//! `docs/snapshot-bootstrap.md`).

use {
    accounts_lt_hash::{account_lt_hash, record_lt_hash},
    snapshot_reader::{Loader, appendvec::AppendVecReader, storage_files},
    state_store::{StateStore, StoreConfig},
    std::path::{Path, PathBuf},
};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

#[derive(Debug)]
struct Expected {
    pubkey: [u8; 32],
    lamports: u64,
    owner: [u8; 32],
    executable: bool,
    rent_epoch: u64,
    data_len: usize,
    lt_checksum: [u8; 32],
}

fn unhex32(s: &str) -> [u8; 32] {
    assert_eq!(s.len(), 64, "expected 32 hex bytes, got {s:?}");
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).expect("hex");
    }
    out
}

/// Agave's own description of what it wrote.
fn manifest() -> Vec<Expected> {
    let text = std::fs::read_to_string(fixture_dir().join("manifest.txt")).expect("manifest");
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(f.len(), 7, "malformed manifest line: {line:?}");
            Expected {
                pubkey: unhex32(f[0]),
                lamports: f[1].parse().expect("lamports"),
                owner: unhex32(f[2]),
                executable: f[3] == "1",
                rent_epoch: f[4].parse().expect("rent_epoch"),
                data_len: f[5].parse().expect("data_len"),
                lt_checksum: unhex32(f[6]),
            }
        })
        .collect()
}

#[test]
fn the_reader_reproduces_every_account_agave_wrote() {
    let expected = manifest();
    assert_eq!(expected.len(), 10, "the fixture has ten accounts");

    let files = storage_files(fixture_dir()).expect("finds the storage file");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].slot, 777, "the slot comes from the file name");
    assert_eq!(files[0].id, 1);

    let bytes = std::fs::read(&files[0].path).expect("read the fixture");
    assert_eq!(
        bytes.len(),
        11_976,
        "the fixture is exactly the length Agave reported writing"
    );

    let read: Vec<_> = AppendVecReader::new(&bytes)
        .map(|r| r.expect("every record must parse"))
        .collect();
    assert_eq!(
        read.len(),
        expected.len(),
        "read {} accounts, Agave wrote {}",
        read.len(),
        expected.len()
    );

    for (i, (got, want)) in read.iter().zip(&expected).enumerate() {
        assert_eq!(got.pubkey, want.pubkey, "account {i}: pubkey");
        assert_eq!(got.lamports, want.lamports, "account {i}: lamports");
        assert_eq!(got.owner, want.owner, "account {i}: owner");
        assert_eq!(got.executable, want.executable, "account {i}: executable");
        assert_eq!(got.rent_epoch, want.rent_epoch, "account {i}: rent_epoch");
        assert_eq!(got.data.len(), want.data_len, "account {i}: data_len");

        // The field that catches everything else at once, including order.
        let hash = account_lt_hash(
            &got.pubkey,
            got.lamports,
            got.data,
            got.executable,
            &got.owner,
        );
        assert_eq!(
            hash.checksum().0,
            want.lt_checksum,
            "account {i}: the lattice hash of what we read differs from Agave's"
        );

        // And through the store's record type, which is what a load writes.
        assert_eq!(
            record_lt_hash(&got.to_record(files[0].slot)).checksum().0,
            want.lt_checksum
        );
    }
}

/// A zero-lamport account is not stored as it was handed over: Agave
/// substitutes a default account and keeps only the pubkey. A loader that
/// expected the original owner or data back would be wrong about what a closed
/// account looks like on disk.
#[test]
fn a_closed_account_is_stored_as_a_default_account() {
    let files = storage_files(fixture_dir()).expect("storage file");
    let bytes = std::fs::read(&files[0].path).expect("read");
    let read: Vec<_> = AppendVecReader::new(&bytes)
        .map(|r| r.expect("parses"))
        .collect();

    let dead: Vec<_> = read.iter().filter(|a| a.is_dead()).collect();
    assert_eq!(dead.len(), 1, "the fixture has one closed account");
    let dead = dead[0];

    assert_eq!(dead.lamports, 0);
    assert_eq!(dead.owner, [0u8; 32], "the owner is gone");
    assert_eq!(dead.data.len(), 0, "the data is gone");
    assert_ne!(dead.pubkey, [0u8; 32], "but the pubkey is kept");

    // Its lattice hash is the identity, which is what lets the store drop it
    // without the total needing a special case.
    assert_eq!(
        account_lt_hash(
            &dead.pubkey,
            dead.lamports,
            dead.data,
            dead.executable,
            &dead.owner
        ),
        accounts_lt_hash::LtHash::identity()
    );
}

/// The whole path: Agave's bytes into the store, with the store's own lattice
/// hash matching a scan of what landed.
#[test]
fn the_fixture_loads_into_the_store_and_hashes_consistently() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = StateStore::open(
        dir.path(),
        StoreConfig {
            active_accounts: 1024,
            record_capacity: 4096,
            ..StoreConfig::default()
        },
    )
    .expect("open");

    let report = Loader::new()
        .load(&mut store, fixture_dir())
        .expect("load the fixture");

    assert_eq!(report.files, 1);
    assert_eq!(report.records, 10);
    assert_eq!(report.dead, 1);
    assert_eq!(report.highest_slot, 777);

    // The closed account must not be in the store.
    let expected = manifest();
    let mut live = 0;
    for want in &expected {
        let found = store.get_uncached(&want.pubkey).expect("read");
        if want.lamports == 0 {
            assert!(
                found.is_none(),
                "a closed account must not survive the load"
            );
            continue;
        }
        let rec = found.expect("a live account must be present");
        assert_eq!(rec.lamports, want.lamports);
        assert_eq!(rec.owner, want.owner);
        assert_eq!(rec.executable, want.executable);
        assert_eq!(rec.rent_epoch, want.rent_epoch);
        assert_eq!(rec.data.len(), want.data_len);
        assert_eq!(record_lt_hash(&rec).checksum().0, want.lt_checksum);
        live += 1;
    }
    assert_eq!(live, 9);

    assert_eq!(
        *store.lt_hash(),
        store.recompute_lt_hash().expect("rescan"),
        "the store's hash must match a scan of what the load wrote"
    );
    assert_eq!(
        store.checkpoint().expect("checkpoint").map(|c| c.slot),
        Some(777),
        "the store should report the slot the snapshot came from"
    );
}

/// Later slots win. Two files naming the same pubkey must resolve to the
/// higher-slot copy, which is the rule that makes a multi-slot snapshot load
/// correctly.
#[test]
fn a_later_slot_overrides_an_earlier_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let accounts = dir.path().join("accounts");
    std::fs::create_dir_all(&accounts).expect("mkdir");

    // Reuse Agave's bytes for the low slot, and for the high slot write a
    // single record changing one of those accounts.
    let src = std::fs::read(&storage_files(fixture_dir()).expect("files")[0].path).expect("read");
    std::fs::write(accounts.join("100.1"), &src).expect("write low slot");

    let target = manifest()
        .into_iter()
        .find(|e| e.lamports == 1_000_000_000)
        .expect("the token-sized account");

    let mut rec = vec![0u8; 136];
    rec[8..16].copy_from_slice(&0u64.to_le_bytes()); // data_len
    rec[16..48].copy_from_slice(&target.pubkey);
    rec[48..56].copy_from_slice(&777_777u64.to_le_bytes()); // new lamports
    rec[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
    rec[64..96].copy_from_slice(&[0xAA; 32]); // new owner
    std::fs::write(accounts.join("200.1"), &rec).expect("write high slot");

    let mut store = StateStore::open(
        dir.path(),
        StoreConfig {
            active_accounts: 1024,
            record_capacity: 4096,
            ..StoreConfig::default()
        },
    )
    .expect("open");

    let report = Loader::new().load(&mut store, dir.path()).expect("load");
    assert_eq!(report.files, 2);
    assert_eq!(report.records, 11);
    assert_eq!(report.highest_slot, 200);

    let rec = store
        .get_uncached(&target.pubkey)
        .expect("read")
        .expect("present");
    assert_eq!(rec.lamports, 777_777, "the higher slot must win");
    assert_eq!(rec.owner, [0xAA; 32]);
    assert_eq!(rec.data.len(), 0);

    assert_eq!(
        *store.lt_hash(),
        store.recompute_lt_hash().expect("rescan"),
        "the hash must reflect only the winning copy"
    );
}

/// The sorted path must agree with the streaming one, account for account and
/// hash for hash. If they disagree, one of them resolves latest-slot-wins
/// wrongly.
#[test]
fn the_sorted_load_agrees_with_the_streaming_load() {
    // Two slots naming an overlapping set, so latest-wins actually matters.
    let src = std::fs::read(&storage_files(fixture_dir()).expect("files")[0].path).expect("read");
    let target = manifest()
        .into_iter()
        .find(|e| e.lamports == 1_000_000_000)
        .expect("the token-sized account");

    let mut high = vec![0u8; 136];
    high[8..16].copy_from_slice(&0u64.to_le_bytes());
    high[16..48].copy_from_slice(&target.pubkey);
    high[48..56].copy_from_slice(&424_242u64.to_le_bytes());
    high[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
    high[64..96].copy_from_slice(&[0xBB; 32]);

    let build = |dir: &Path| {
        let accounts = dir.join("accounts");
        std::fs::create_dir_all(&accounts).expect("mkdir");
        std::fs::write(accounts.join("100.1"), &src).expect("low");
        std::fs::write(accounts.join("200.1"), &high).expect("high");
    };

    let cfg = StoreConfig {
        active_accounts: 1024,
        record_capacity: 4096,
        ..StoreConfig::default()
    };

    let a_dir = tempfile::tempdir().expect("tempdir");
    build(a_dir.path());
    let a_store_dir = tempfile::tempdir().expect("tempdir");
    let mut a = StateStore::open(a_store_dir.path(), cfg.clone()).expect("open");
    let a_report = Loader::new().load(&mut a, a_dir.path()).expect("stream");

    let b_dir = tempfile::tempdir().expect("tempdir");
    build(b_dir.path());
    let b_store_dir = tempfile::tempdir().expect("tempdir");
    let mut b = StateStore::open(b_store_dir.path(), cfg).expect("open");
    let b_report = Loader::new()
        .load_sorted_in_memory(&mut b, b_dir.path())
        .expect("sorted");

    assert_eq!(a_report.records, b_report.records);
    assert_eq!(a_report.dead, b_report.dead);
    assert_eq!(a_report.highest_slot, b_report.highest_slot);

    assert_eq!(
        *a.lt_hash(),
        *b.lt_hash(),
        "the two load paths must produce the same state"
    );
    assert_eq!(*a.lt_hash(), a.recompute_lt_hash().expect("rescan"));
    assert_eq!(*b.lt_hash(), b.recompute_lt_hash().expect("rescan"));

    let got = b
        .get_uncached(&target.pubkey)
        .expect("read")
        .expect("present");
    assert_eq!(
        got.lamports, 424_242,
        "the sorted path must honour the slot"
    );
    assert_eq!(got.owner, [0xBB; 32]);
}

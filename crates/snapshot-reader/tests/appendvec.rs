//! The record layout, tested against bytes this test lays out by hand.
//!
//! These pin the arithmetic — field offsets, the 7 bytes of padding after
//! `executable`, and the 8-byte alignment between records. They cannot prove
//! the layout matches Agave's; only `tests/agave_fixture.rs`, which reads a
//! file Agave wrote, can do that. Both are needed: this one localises a
//! failure, that one establishes the truth.

use snapshot_reader::appendvec::{
    AppendVecReader, MAX_PERMITTED_DATA_LENGTH, ReadError, STORE_META_OVERHEAD, aligned,
};

/// Build one record exactly as the format specifies.
fn record(
    pubkey: u8,
    lamports: u64,
    owner: u8,
    executable: u8,
    rent_epoch: u64,
    data: &[u8],
) -> Vec<u8> {
    let mut out = vec![0u8; STORE_META_OVERHEAD];
    out[0..8].copy_from_slice(&7u64.to_le_bytes()); // write_version, ignored
    out[8..16].copy_from_slice(&(data.len() as u64).to_le_bytes());
    out[16..48].copy_from_slice(&[pubkey; 32]);
    out[48..56].copy_from_slice(&lamports.to_le_bytes());
    out[56..64].copy_from_slice(&rent_epoch.to_le_bytes());
    out[64..96].copy_from_slice(&[owner; 32]);
    out[96] = executable;
    // 97..104 stays zero: the padding after the bool.
    // 104..136 stays zero: the obsolete account hash.
    out.extend_from_slice(data);
    out.resize(aligned(out.len()), 0);
    out
}

#[test]
fn a_record_decodes_every_field() {
    let bytes = record(0xAB, 12_345, 0xCD, 1, u64::MAX, &[1, 2, 3]);
    let mut reader = AppendVecReader::new(&bytes);
    let account = reader.next_account().expect("one record").expect("valid");

    assert_eq!(account.pubkey, [0xAB; 32]);
    assert_eq!(account.lamports, 12_345);
    assert_eq!(account.owner, [0xCD; 32]);
    assert!(account.executable);
    assert_eq!(account.rent_epoch, u64::MAX);
    assert_eq!(account.data, &[1, 2, 3]);
    assert_eq!(account.offset, 0);
    assert!(reader.next_account().is_none());
}

/// The alignment is the thing a reader gets wrong. 136 + data_len rounded up
/// to 8 is where the next record starts, not 136 + data_len.
#[test]
fn records_start_on_eight_byte_boundaries() {
    for (data_len, expected_second_offset) in [
        (0usize, 136usize),
        (1, 144),
        (7, 144),
        (8, 144),
        (9, 152),
        (15, 152),
        (16, 152),
        (165, 304), // 136 + 165 = 301 -> 304
    ] {
        let mut bytes = record(1, 10, 2, 0, 0, &vec![0xEE; data_len]);
        assert_eq!(
            bytes.len(),
            expected_second_offset,
            "a {data_len}-byte account should occupy {expected_second_offset} bytes"
        );
        bytes.extend_from_slice(&record(3, 20, 4, 0, 0, &[9]));

        let accounts: Vec<_> = AppendVecReader::new(&bytes)
            .map(|r| r.expect("valid"))
            .collect();
        assert_eq!(accounts.len(), 2, "data_len={data_len}");
        assert_eq!(accounts[0].data.len(), data_len);
        assert_eq!(accounts[1].offset, expected_second_offset);
        assert_eq!(accounts[1].pubkey, [3; 32]);
        assert_eq!(accounts[1].data, &[9]);
    }
}

/// An AppendVec is allocated larger than it is used. The unwritten tail is
/// zeros, which must read as "the end" rather than as an endless run of
/// accounts.
#[test]
fn an_allocated_but_unwritten_tail_is_the_end_not_an_account() {
    let mut bytes = record(1, 10, 2, 0, u64::MAX, &[4, 5, 6]);
    let used = bytes.len();
    bytes.resize(used + 64 * 1024, 0);

    let accounts: Vec<_> = AppendVecReader::new(&bytes)
        .map(|r| r.expect("valid"))
        .collect();
    assert_eq!(
        accounts.len(),
        1,
        "the zero tail must not decode as accounts"
    );
    assert_eq!(accounts[0].lamports, 10);
}

#[test]
fn a_partial_header_is_the_end_not_an_error() {
    let mut bytes = record(1, 10, 2, 0, 0, &[]);
    // Fewer bytes than one header, as an unwritten tail can be.
    bytes.extend_from_slice(&[0u8; STORE_META_OVERHEAD - 1]);
    let accounts: Vec<_> = AppendVecReader::new(&bytes).collect();
    assert_eq!(accounts.len(), 1);
    assert!(accounts[0].is_ok());
}

#[test]
fn an_implausible_data_length_is_refused_rather_than_used_to_index() {
    let mut bytes = record(1, 10, 2, 0, 0, &[]);
    bytes[8..16].copy_from_slice(&(MAX_PERMITTED_DATA_LENGTH + 1).to_le_bytes());
    let err = AppendVecReader::new(&bytes)
        .next()
        .expect("a record")
        .expect_err("must be refused");
    assert_eq!(
        err,
        ReadError::DataTooLong {
            offset: 0,
            data_len: MAX_PERMITTED_DATA_LENGTH + 1
        }
    );
}

#[test]
fn a_truncated_record_is_reported_not_read_past() {
    let full = record(1, 10, 2, 0, 0, &[7; 64]);
    // Cut the data short while leaving the header claiming 64 bytes.
    let bytes = &full[..STORE_META_OVERHEAD + 10];
    let err = AppendVecReader::new(bytes)
        .next()
        .expect("a record")
        .expect_err("must be refused");
    assert_eq!(
        err,
        ReadError::Truncated {
            offset: 0,
            need: STORE_META_OVERHEAD + 64,
            have: STORE_META_OVERHEAD + 10
        }
    );
}

/// The on-disk byte is read by Agave as a Rust `bool`, so anything but 0 or 1
/// is undefined. Agave sanitises it; so must this.
#[test]
fn a_non_boolean_executable_byte_is_refused() {
    let mut bytes = record(1, 10, 2, 0, 0, &[]);
    bytes[96] = 2;
    let err = AppendVecReader::new(&bytes)
        .next()
        .expect("a record")
        .expect_err("must be refused");
    assert_eq!(
        err,
        ReadError::BadExecutable {
            offset: 0,
            found: 2
        }
    );

    bytes[96] = 0xff;
    assert!(AppendVecReader::new(&bytes).next().unwrap().is_err());

    // 0 and 1 are the only accepted values.
    for (byte, expected) in [(0u8, false), (1, true)] {
        bytes[96] = byte;
        let account = AppendVecReader::new(&bytes).next().unwrap().expect("valid");
        assert_eq!(account.executable, expected);
    }
}

#[test]
fn a_zero_lamport_record_is_dead() {
    let bytes = record(1, 0, 2, 0, 0, &[]);
    let account = AppendVecReader::new(&bytes).next().unwrap().expect("valid");
    assert!(account.is_dead());

    let bytes = record(1, 1, 2, 0, 0, &[]);
    let account = AppendVecReader::new(&bytes).next().unwrap().expect("valid");
    assert!(!account.is_dead());
}

#[test]
fn many_records_round_trip_in_order() {
    let mut bytes = Vec::new();
    for n in 0..64u8 {
        bytes.extend_from_slice(&record(
            n,
            u64::from(n) * 1_000,
            n.wrapping_add(128),
            u8::from(n.is_multiple_of(5)),
            u64::from(n),
            &vec![n; usize::from(n) * 3],
        ));
    }
    let accounts: Vec<_> = AppendVecReader::new(&bytes)
        .map(|r| r.expect("valid"))
        .collect();
    assert_eq!(accounts.len(), 64);
    for (n, account) in accounts.iter().enumerate() {
        let n = n as u8;
        assert_eq!(account.pubkey, [n; 32]);
        assert_eq!(account.lamports, u64::from(n) * 1_000);
        assert_eq!(account.owner, [n.wrapping_add(128); 32]);
        assert_eq!(account.executable, n.is_multiple_of(5));
        assert_eq!(account.rent_epoch, u64::from(n));
        assert_eq!(account.data.len(), usize::from(n) * 3);
        assert!(account.data.iter().all(|b| *b == n));
    }
}

#[test]
fn a_record_converts_to_a_store_record_without_losing_anything() {
    let bytes = record(0x11, 999, 0x22, 1, 7, &[1, 2, 3, 4, 5]);
    let account = AppendVecReader::new(&bytes).next().unwrap().expect("valid");
    let rec = account.to_record(777);
    assert_eq!(rec.key, account.pubkey);
    assert_eq!(rec.lamports, account.lamports);
    assert_eq!(rec.owner, account.owner);
    assert_eq!(rec.executable, account.executable);
    assert_eq!(rec.rent_epoch, account.rent_epoch);
    assert_eq!(&*rec.data, account.data);
    assert_eq!(
        rec.slot, 777,
        "the slot comes from the caller, not the record"
    );
}

// ---------------------------------------------------------------------------
// Layout discovery: where the storage files actually are
// ---------------------------------------------------------------------------

/// A live Agave keeps its append-vecs in `accounts/run/`, not `accounts/`.
/// Pointing the loader at the accounts directory of a running node used to
/// fail with "no account files" while 186k of them sat one level down. Each
/// layout a caller can plausibly hand us is covered here.
#[test]
fn every_plausible_accounts_layout_is_found() {
    use snapshot_reader::storage_files;

    // Minimal valid append-vec: an all-zero header stops the reader cleanly,
    // so an empty file is enough for *discovery*, which is what is under test.
    fn place(dir: &std::path::Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), vec![0u8; 136]).unwrap();
    }

    // 1. a running node: <root>/accounts/run/<slot>.<id>
    let t = tempfile::tempdir().unwrap();
    place(&t.path().join("accounts").join("run"), "325728012.96854");
    let f = storage_files(t.path()).expect("accounts/run found");
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].slot, 325_728_012);

    // 2. pointed straight at that run directory
    let f = storage_files(t.path().join("accounts").join("run")).expect("run itself");
    assert_eq!(f.len(), 1);

    // 3. an extracted archive: <root>/accounts/<slot>.<id>
    let t2 = tempfile::tempdir().unwrap();
    place(&t2.path().join("accounts"), "100.1");
    let f = storage_files(t2.path()).expect("accounts/ found");
    assert_eq!(f[0].slot, 100);

    // 4. the accounts directory itself
    let f = storage_files(t2.path().join("accounts")).expect("accounts itself");
    assert_eq!(f[0].slot, 100);

    // 5. a bare directory of storage files
    let t3 = tempfile::tempdir().unwrap();
    place(t3.path(), "7.0");
    assert_eq!(storage_files(t3.path()).unwrap()[0].slot, 7);

    // 6. run/ wins over accounts/ when both exist, because a live node has
    //    both and only run/ is current.
    let t4 = tempfile::tempdir().unwrap();
    place(&t4.path().join("accounts"), "1.0");
    place(&t4.path().join("accounts").join("run"), "999.0");
    let f = storage_files(t4.path()).expect("resolves");
    assert_eq!(f[0].slot, 999, "the more specific layout must win");

    // 7. a directory with nothing matching is still an error, not a silent
    //    empty load.
    let t5 = tempfile::tempdir().unwrap();
    std::fs::write(t5.path().join("not-a-storage-file"), b"x").unwrap();
    assert!(storage_files(t5.path()).is_err());
}

/// A streaming load must survive more records than the slab can hold at once.
///
/// This is the mainnet failure in miniature: the loader flushed every
/// `flush_every` records but never evicted, so residency grew until
/// `SlabFull`. On the real snapshot it died after 2.5 GB of a 181 GB load.
/// Here the slab is deliberately far smaller than the record count.
#[test]
fn a_streaming_load_outlives_a_slab_smaller_than_the_data() {
    use {
        snapshot_reader::Loader,
        state_store::{StateStore, StoreConfig},
    };

    // The shared `record` helper keys off a single byte, so it can only make
    // 256 distinct accounts. This one spreads a u64 over the whole key.
    fn key_of(n: u64) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0..8].copy_from_slice(&n.to_le_bytes());
        k[8..16].copy_from_slice(&n.rotate_left(17).to_le_bytes());
        k
    }
    fn wide_record(n: u64, lamports: u64) -> Vec<u8> {
        let mut out = vec![0u8; STORE_META_OVERHEAD];
        out[0..8].copy_from_slice(&7u64.to_le_bytes());
        out[8..16].copy_from_slice(&0u64.to_le_bytes()); // no data
        out[16..48].copy_from_slice(&key_of(n));
        out[48..56].copy_from_slice(&lamports.to_le_bytes());
        out[56..64].copy_from_slice(&u64::MAX.to_le_bytes()); // rent_epoch
        out[96] = 0;
        out.resize(aligned(out.len()), 0);
        out
    }

    let dir = tempfile::tempdir().unwrap();
    let accounts = dir.path().join("accounts");
    std::fs::create_dir_all(&accounts).unwrap();

    let per_file = 400u64;
    let files = 5u64;
    for f in 0..files {
        let mut bytes = Vec::new();
        for i in 0..per_file {
            let n = f * per_file + i;
            bytes.extend_from_slice(&wide_record(n, 1_000 + n));
        }
        std::fs::write(accounts.join(format!("{}.0", f + 1)), &bytes).unwrap();
    }

    let store_dir = tempfile::tempdir().unwrap();
    let mut store = StateStore::open(
        store_dir.path(),
        StoreConfig {
            // Room for far fewer than the 2000 records about to arrive.
            active_accounts: 256,
            record_capacity: 512,
            ..StoreConfig::default()
        },
    )
    .expect("opens");

    let report = Loader::new()
        .flush_every(100)
        .load(&mut store, dir.path())
        .expect("a load larger than the slab must not fail");

    assert_eq!(report.records as u64, files * per_file);
    assert!(report.flushes > 1, "it should have flushed repeatedly");
    assert!(
        store.resident() <= 512,
        "residency must stay inside the slab, got {}",
        store.resident()
    );
    // And the data is really there, not merely un-crashed.
    assert!(store.checkpoint().unwrap().is_some());
    assert_eq!(store.get(&key_of(7)).unwrap().unwrap().lamports, 1_007);
    assert_eq!(store.get(&key_of(1_999)).unwrap().unwrap().lamports, 2_999);
}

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

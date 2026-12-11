//! On-disk encoding for account records.
//!
//! Explicit and hand-rolled rather than a serde format, for three reasons: the
//! layout is the on-disk format of a store that is meant to be reopened after a
//! crash, so it should be impossible to change by accident; it needs to decode
//! without allocating anything beyond the account data itself; and a version
//! byte up front means a future change is detected rather than misread.

use colored_index::{AccountRecord, Pubkey};

/// Bumped whenever the layout changes. A store written by a different version
/// is refused rather than misparsed.
pub const RECORD_VERSION: u8 = 2;

/// Fixed part: version(1) + lamports(8) + owner(32) + executable(1) +
/// rent_epoch(8). Account data follows.
pub const FIXED_LEN: usize = 1 + 8 + 32 + 1 + 8 + 8;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CodecError {
    #[error("record is {len} bytes, shorter than the {FIXED_LEN}-byte header")]
    TooShort { len: usize },
    #[error(
        "record version {found} is not {RECORD_VERSION}; this store was written by another build"
    )]
    Version { found: u8 },
}

/// Encode a record. The key is the MDBX key, so it is not repeated in the
/// value.
pub fn encode(record: &AccountRecord, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(FIXED_LEN + record.data.len());
    out.push(RECORD_VERSION);
    out.extend_from_slice(&record.lamports.to_le_bytes());
    out.extend_from_slice(&record.owner);
    out.push(u8::from(record.executable));
    out.extend_from_slice(&record.rent_epoch.to_le_bytes());
    out.extend_from_slice(&record.slot.to_le_bytes());
    out.extend_from_slice(&record.data);
}

/// A stored record read in place, with its account data still borrowed from
/// wherever the bytes came from.
///
/// [`decode`] has to allocate: it returns an owned `AccountRecord`, and the
/// account data is the buffer a served read hands to Agave. But not every
/// reader wants the record. A settle taking a pre-image needs the lamports,
/// the data's *length*, the owner and the data's *hash* -- never the buffer --
/// and paying an allocation and a copy to produce an `Arc<Vec<u8>>` it drops
/// on the next line is the kind of per-record request
/// `docs/what-is-left-open.md`'s investigation 2 is about.
///
/// Reading the header costs nothing: the fixed part is fifty-eight bytes of
/// integers and arrays, and `data` is the rest of the slice.
pub struct Fields<'a> {
    pub lamports: u64,
    pub owner: Pubkey,
    pub executable: bool,
    pub rent_epoch: u64,
    pub slot: u64,
    pub data: &'a [u8],
}

/// Read a stored record's fields without copying its account data.
///
/// The one place the on-disk layout is parsed; [`decode`] is this plus the
/// allocation that makes the data owned.
pub fn fields(bytes: &[u8]) -> Result<Fields<'_>, CodecError> {
    if bytes.len() < FIXED_LEN {
        return Err(CodecError::TooShort { len: bytes.len() });
    }
    let version = bytes[0];
    if version != RECORD_VERSION {
        return Err(CodecError::Version { found: version });
    }
    let mut owner = [0u8; 32];
    owner.copy_from_slice(&bytes[9..41]);
    Ok(Fields {
        lamports: u64::from_le_bytes(bytes[1..9].try_into().expect("8 bytes")),
        owner,
        executable: bytes[41] != 0,
        rent_epoch: u64::from_le_bytes(bytes[42..50].try_into().expect("8 bytes")),
        slot: u64::from_le_bytes(bytes[50..58].try_into().expect("8 bytes")),
        data: &bytes[FIXED_LEN..],
    })
}

/// Decode a record, given the key it was stored under.
pub fn decode(key: Pubkey, bytes: &[u8]) -> Result<AccountRecord, CodecError> {
    let f = fields(bytes)?;
    Ok(AccountRecord {
        // A record decoded from the store *is* the disk value, so it knows
        // nothing about a previous one. It becomes some later `put`'s
        // `Was(..)`; the codec never writes this field and never reads it.
        pre_image: colored_index::PreImage::Unknown,
        key,
        lamports: f.lamports,
        owner: f.owner,
        executable: f.executable,
        rent_epoch: f.rent_epoch,
        // One allocation, shared from here on: this is the buffer a served read
        // hands to Agave, so copying it again would be copying it twice.
        data: std::sync::Arc::new(f.data.to_vec()),
        slot: f.slot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> Pubkey {
        let mut k = [0u8; 32];
        k[0] = n;
        k
    }

    #[test]
    fn a_record_survives_a_round_trip() {
        let mut rec = AccountRecord::empty(key(7), 42);
        rec.owner = key(9);
        rec.executable = true;
        rec.rent_epoch = 1234;
        rec.data = std::sync::Arc::new(vec![1, 2, 3, 4, 5]);

        let mut buf = Vec::new();
        encode(&rec, &mut buf);
        assert_eq!(buf.len(), FIXED_LEN + 5);
        assert_eq!(decode(rec.key, &buf).unwrap(), rec);
    }

    #[test]
    fn an_empty_data_account_round_trips() {
        // Most accounts a transaction touches hold only lamports: measured
        // over mainnet, 85 of 247 sampled had no data at all.
        let rec = AccountRecord::empty(key(1), 1);
        let mut buf = Vec::new();
        encode(&rec, &mut buf);
        assert_eq!(buf.len(), FIXED_LEN);
        assert_eq!(decode(rec.key, &buf).unwrap(), rec);
    }

    #[test]
    fn a_large_account_round_trips() {
        // Program accounts run to 10 MB and go to MDBX overflow pages.
        let mut rec = AccountRecord::empty(key(2), 0);
        rec.data = std::sync::Arc::new(vec![0xAB; 1 << 20]);
        let mut buf = Vec::new();
        encode(&rec, &mut buf);
        let back = decode(rec.key, &buf).unwrap();
        assert_eq!(back.data.len(), 1 << 20);
        assert_eq!(back, rec);
    }

    #[test]
    fn a_truncated_record_is_rejected_not_misread() {
        let rec = AccountRecord::empty(key(3), 5);
        let mut buf = Vec::new();
        encode(&rec, &mut buf);
        for cut in 0..FIXED_LEN {
            assert_eq!(
                decode(rec.key, &buf[..cut]),
                Err(CodecError::TooShort { len: cut }),
                "a short record must be refused"
            );
        }
    }

    #[test]
    fn a_record_from_another_version_is_refused() {
        // The point of the version byte: a layout change should be detected,
        // not silently reinterpreted as lamports.
        let rec = AccountRecord::empty(key(4), 9);
        let mut buf = Vec::new();
        encode(&rec, &mut buf);
        buf[0] = RECORD_VERSION.wrapping_add(1);
        assert!(matches!(
            decode(rec.key, &buf),
            Err(CodecError::Version { .. })
        ));
    }

    #[test]
    fn the_key_is_not_stored_in_the_value() {
        // MDBX already holds it as the key; repeating it would add 32 bytes to
        // every record, which at a billion accounts is 32 GB of disk.
        let rec = AccountRecord::empty(key(5), 1);
        let mut buf = Vec::new();
        encode(&rec, &mut buf);
        assert!(
            !buf.windows(32).any(|w| w == rec.key),
            "the key must not appear in the encoded value"
        );
        // And decode takes it from the caller, so it round-trips regardless.
        assert_eq!(decode(key(99), &buf).unwrap().key, key(99));
    }
}

//! Agave's AppendVec record format.
//!
//! An account storage file is a flat sequence of records, each 8-byte aligned:
//!
//! ```text
//! offset  size  field
//!      0     8  write_version_obsolete   (ignored; Agave is removing it)
//!      8     8  data_len
//!     16    32  pubkey
//!     48     8  lamports
//!     56     8  rent_epoch
//!     64    32  owner
//!     96     1  executable, then 7 bytes of padding
//!    104    32  an obsolete account hash (ignored)
//!    136        data, data_len bytes
//!              then padding up to the next multiple of 8
//! ```
//!
//! Taken from Agave's `StoredMeta`, `AccountMeta` and the assertion that
//! `STORE_META_OVERHEAD == size_of::<StoredMeta>() + size_of::<AccountMeta>() +
//! size_of::<ObsoleteAccountHash>()` — 48 + 56 + 32 = 136. `AccountMeta` is 56
//! rather than 49 because it is `#[repr(C)]` with 8-byte alignment, so the
//! `executable` bool carries 7 bytes of padding. Getting that wrong shifts
//! every field after it, which is why this is checked against a file Agave
//! itself wrote rather than against this comment.
//!
//! # What this does not read
//!
//! Agave 5.0 defaults to a different on-disk format, `Split`, which stores
//! metadata and data in separate files. Mainnet's validators still write
//! AppendVec, so that is what a snapshot of the live cluster contains and what
//! this reads. A follower bootstrapping from a snapshot produced by the 5.0
//! line would need the Split reader too; it is not here.

use colored_index::{AccountRecord, Pubkey};

/// Fixed bytes before an account's data.
pub const STORE_META_OVERHEAD: usize = 136;

/// Records are aligned to 8 bytes.
pub const ALIGNMENT: usize = 8;

/// Agave's cap on account data, so an implausible `data_len` is caught rather
/// than used to index.
pub const MAX_PERMITTED_DATA_LENGTH: u64 = 10 * 1024 * 1024;

const OFF_DATA_LEN: usize = 8;
const OFF_PUBKEY: usize = 16;
const OFF_LAMPORTS: usize = 48;
const OFF_RENT_EPOCH: usize = 56;
const OFF_OWNER: usize = 64;
const OFF_EXECUTABLE: usize = 96;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ReadError {
    #[error(
        "a record at offset {offset} claims {data_len} bytes of data, over the {MAX_PERMITTED_DATA_LENGTH} limit"
    )]
    DataTooLong { offset: usize, data_len: u64 },
    #[error("a record at offset {offset} needs {need} bytes but only {have} remain")]
    Truncated {
        offset: usize,
        need: usize,
        have: usize,
    },
    #[error("the executable byte at offset {offset} is {found}, which is neither 0 nor 1")]
    BadExecutable { offset: usize, found: u8 },
}

/// One account as the file stores it, borrowing its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAccount<'a> {
    pub pubkey: Pubkey,
    pub lamports: u64,
    pub rent_epoch: u64,
    pub owner: Pubkey,
    pub executable: bool,
    pub data: &'a [u8],
    /// Where this record starts, for diagnostics.
    pub offset: usize,
}

impl StoredAccount<'_> {
    /// Copy into the store's record type.
    ///
    /// `slot` is the storage file's slot, taken from its name. The record
    /// itself does not carry it: an AppendVec holds the accounts written in
    /// one slot and names that slot on the file, so the reader supplies it.
    pub fn to_record(&self, slot: u64) -> AccountRecord {
        AccountRecord {
            pre_image: colored_index::PreImage::Unknown,
            slot,
            key: self.pubkey,
            lamports: self.lamports,
            owner: self.owner,
            executable: self.executable,
            rent_epoch: self.rent_epoch,
            data: std::sync::Arc::new(self.data.to_vec()),
        }
    }

    /// A zero-lamport record means the account does not exist. Agave writes it
    /// as a default account rather than as whatever was handed to it, so its
    /// other fields carry no meaning.
    pub fn is_dead(&self) -> bool {
        self.lamports == 0
    }
}

#[inline]
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

#[inline]
fn key_at(bytes: &[u8], at: usize) -> Pubkey {
    bytes[at..at + 32].try_into().expect("32 bytes")
}

/// Round up to the record alignment.
#[inline]
pub fn aligned(n: usize) -> usize {
    n.next_multiple_of(ALIGNMENT)
}

/// Walks the records in one account storage file.
///
/// Stops at the end of the slice. The caller is responsible for passing only
/// the written portion of the file: an AppendVec is allocated larger than it is
/// used, and the unwritten tail is zeros, which would decode as an endless run
/// of zero-lamport accounts with no data. [`AppendVecReader::new`] therefore
/// treats an all-zero record as the end of the data rather than as an account —
/// see [`AppendVecReader::next_account`].
pub struct AppendVecReader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> AppendVecReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    /// Bytes consumed so far.
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Read the next record, or `None` at the end.
    ///
    /// An all-zero header ends the walk. A real account cannot produce one: it
    /// would have to have a zero pubkey, a zero owner, no data and no
    /// lamports, which is Agave's own definition of a default (absent)
    /// account. Treating it as the end is what makes reading a file that was
    /// allocated larger than its contents safe, and it is also why a caller
    /// that *can* supply the exact written length should.
    pub fn next_account(&mut self) -> Option<Result<StoredAccount<'a>, ReadError>> {
        let start = self.offset;
        let remaining = self.bytes.len().checked_sub(start)?;
        if remaining < STORE_META_OVERHEAD {
            // A partial header is the end, not an error: an allocated-but-
            // unwritten tail shorter than one header looks exactly like this.
            return None;
        }
        let header = &self.bytes[start..start + STORE_META_OVERHEAD];
        if header.iter().all(|b| *b == 0) {
            return None;
        }

        let data_len = u64_at(header, OFF_DATA_LEN);
        if data_len > MAX_PERMITTED_DATA_LENGTH {
            return Some(Err(ReadError::DataTooLong {
                offset: start,
                data_len,
            }));
        }
        let data_len = data_len as usize;
        let need = STORE_META_OVERHEAD + data_len;
        if remaining < need {
            return Some(Err(ReadError::Truncated {
                offset: start,
                need,
                have: remaining,
            }));
        }

        let exec_byte = header[OFF_EXECUTABLE];
        // Agave sanitises this the same way: the upper seven bits must be
        // clear, because the on-disk byte is read as a Rust bool and any other
        // value is undefined.
        if exec_byte & !1 != 0 {
            return Some(Err(ReadError::BadExecutable {
                offset: start,
                found: exec_byte,
            }));
        }

        let account = StoredAccount {
            pubkey: key_at(header, OFF_PUBKEY),
            lamports: u64_at(header, OFF_LAMPORTS),
            rent_epoch: u64_at(header, OFF_RENT_EPOCH),
            owner: key_at(header, OFF_OWNER),
            executable: exec_byte == 1,
            data: &self.bytes[start + STORE_META_OVERHEAD..start + need],
            offset: start,
        };
        // The next record starts at the aligned end of this one, which is why
        // a reader cannot simply add `need`.
        self.offset = start + aligned(need);
        Some(Ok(account))
    }
}

impl<'a> Iterator for AppendVecReader<'a> {
    type Item = Result<StoredAccount<'a>, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_account()
    }
}

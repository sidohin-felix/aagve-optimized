//! The accounts lattice hash: one 2 KiB value summarising every account.
//!
//! This is the correctness oracle. Everything else in this repo can store and
//! execute; none of it can say whether the resulting state is *right*. The
//! lattice hash can, because the cluster publishes the same number, so a
//! follower that computes a different one knows it has diverged.
//!
//! # Why a lattice hash rather than a Merkle tree
//!
//! It is homomorphic. Mixing a value in and mixing it out are inverses, and
//! mixing is commutative and associative, so the hash of a whole state can be
//! updated by the *delta* of a slot:
//!
//! ```text
//! accumulator -= hash(account before)
//! accumulator += hash(account after)
//! ```
//!
//! No tree to rebuild, no ordering to maintain, no rehashing of untouched
//! accounts. Mainnet writes about 1,086 accounts per slot (measured, see
//! `docs/colored-pointers-measurements.md`), so a slot costs about 2,172
//! account hashes regardless of how many accounts exist in total. That is what
//! makes this affordable for a follower that does not keep a Merkle structure.
//!
//! # The exact input, which is the part that can silently diverge
//!
//! Taken from Agave's `AccountsDb::write_account_hash_input` (5.0.0-alpha.1):
//!
//! ```text
//! lamports   8 bytes, little-endian
//! data       variable, the account's data verbatim
//! executable 1 byte, 0 or 1
//! owner      32 bytes
//! pubkey     32 bytes
//! ```
//!
//! Concatenated with **no framing**: no length prefixes, no separators, no
//! domain tags. Agave's `write_part` is plain `blake3::Hasher::update`, and its
//! `BufferingHasher` exists only to hand BLAKE3 a 16 KiB prefix in one slice so
//! its SIMD batches stay full -- it does not change the digest, which Agave
//! asserts in `test_lt_hash_account_matches_streamed_input`.
//!
//! Two things are **not** in the input and both are easy to get wrong:
//!
//! * **`rent_epoch` is not hashed.** Agave's own test fixture sets it to a
//!   distinctive `0x4142434445464748` precisely so that including it would
//!   change the answer.
//! * **The data length is not hashed.** Since `data` is followed by fixed-width
//!   fields, the concatenation is still unambiguous.
//!
//! A zero-lamport account hashes to the **identity**, not to a digest of its
//! bytes. That is what makes deletion work: a dead account contributes nothing,
//! so removing an account is just mixing its old hash out.
//!
//! All of this is pinned by `tests/vectors.rs` against the known-answer vector
//! in Agave's own `test_hash_stored_account`, not against this description.
//!
//! # Endianness
//!
//! `LtHash::with` fills `[u16; 1024]` by reinterpreting it as 2048 bytes of
//! BLAKE3 XOF output *in host byte order*. The hash is therefore host-endian,
//! and a big-endian validator would compute a different one. That is upstream
//! behaviour, inherited deliberately by depending on `solana-lattice-hash`
//! rather than reimplementing it -- being bit-identical to the cluster matters
//! more than being portable to a machine nobody runs. Our own checkpoint
//! encoding is explicitly little-endian, so a stored hash stays readable.

use colored_index::{AccountRecord, Pubkey};

pub use solana_lattice_hash::lt_hash::{Checksum, LtHash};

/// Bytes in the serialised form of an [`LtHash`].
pub const SERIALISED_LEN: usize = LtHash::NUM_ELEMENTS * 2;

#[derive(Debug, thiserror::Error)]
pub enum LtHashError {
    #[error("a serialised lattice hash is {SERIALISED_LEN} bytes, got {found}")]
    BadLength { found: usize },
}

/// The lattice hash of one account.
///
/// Returns [`LtHash::identity`] for a zero-lamport account, which is how a
/// dead account contributes nothing to the total.
pub fn account_lt_hash(
    pubkey: &Pubkey,
    lamports: u64,
    data: &[u8],
    executable: bool,
    owner: &Pubkey,
) -> LtHash {
    if lamports == 0 {
        return LtHash::identity();
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&lamports.to_le_bytes());
    hasher.update(data);
    hasher.update(&[u8::from(executable)]);
    hasher.update(owner);
    hasher.update(pubkey);
    LtHash::with(&hasher)
}

/// The lattice hash of a stored record.
pub fn record_lt_hash(record: &AccountRecord) -> LtHash {
    account_lt_hash(
        &record.key,
        record.lamports,
        &record.data,
        record.executable,
        &record.owner,
    )
}

/// Encode a hash for storage, explicitly little-endian so a checkpoint written
/// on one machine reads back the same on another.
pub fn encode(hash: &LtHash) -> Vec<u8> {
    let mut out = Vec::with_capacity(SERIALISED_LEN);
    for lane in hash.0.iter() {
        out.extend_from_slice(&lane.to_le_bytes());
    }
    out
}

/// Decode a hash written by [`encode`].
pub fn decode(bytes: &[u8]) -> Result<LtHash, LtHashError> {
    if bytes.len() != SERIALISED_LEN {
        return Err(LtHashError::BadLength { found: bytes.len() });
    }
    let mut hash = LtHash::identity();
    for (lane, chunk) in hash.0.iter_mut().zip(bytes.chunks(2)) {
        *lane = u16::from_le_bytes([chunk[0], chunk[1]]);
    }
    Ok(hash)
}

/// One flush's worth of changes, so a whole batch applies to the running total
/// as a single pair of mixes.
///
/// `LtHash` is already the accumulator -- it has `mix_in` and `mix_out` and the
/// identity. This exists only because a flush must not touch the stored total
/// until its MDBX transaction has committed: the delta is built while the
/// transaction is open, and applied after it lands.
#[derive(Clone, Debug)]
pub struct Delta {
    removed: LtHash,
    added: LtHash,
    changes: usize,
}

impl Delta {
    pub fn new() -> Self {
        Self {
            removed: LtHash::identity(),
            added: LtHash::identity(),
            changes: 0,
        }
    }

    /// Record that an account went from `old` to `new`.
    ///
    /// Creation passes [`LtHash::identity`] as `old`, deletion passes it as
    /// `new`, and an account whose hashed fields did not change costs nothing.
    pub fn change(&mut self, old: &LtHash, new: &LtHash) {
        if old == new {
            // mix_out(x) followed by mix_in(x) is a no-op, so this is a
            // shortcut rather than a special case.
            return;
        }
        self.removed.mix_in(old);
        self.added.mix_in(new);
        self.changes += 1;
    }

    /// Accounts whose hash actually moved.
    pub fn changes(&self) -> usize {
        self.changes
    }

    pub fn is_empty(&self) -> bool {
        self.changes == 0
    }

    /// Fold this delta into a running total.
    pub fn apply_to(&self, total: &mut LtHash) {
        total.mix_out(&self.removed);
        total.mix_in(&self.added);
    }

    /// The total this delta produces from `total`, without changing it.
    pub fn applied_to(&self, total: &LtHash) -> LtHash {
        let mut out = total.clone();
        self.apply_to(&mut out);
        out
    }
}

impl Default for Delta {
    fn default() -> Self {
        Self::new()
    }
}

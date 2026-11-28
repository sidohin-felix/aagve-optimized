//! Event types published on the ZMQ socket, and the binary header that
//! precedes every payload.
//!
//! Wire shape is a 3-part ZMQ multipart message:
//!
//! ```text
//! frame 0: topic   (ASCII, trailing '/' so SUB prefix filters are unambiguous)
//! frame 1: header  (32 bytes, little-endian, see `Header`)
//! frame 2: payload (msgpack or JSON, see `wire_format` in the config)
//! ```
//!
//! The header is fixed-layout binary rather than part of the codec so that a
//! subscriber in any language can detect gaps (`seq`) and slot boundaries
//! without decoding the payload.

use serde::{Deserialize, Serialize};

/// Bumped whenever the payload layout changes in a way clients must notice.
pub const SCHEMA_VERSION: u16 = 1;

/// `b"ZXF1"` — lets a subscriber reject frames that are not ours.
pub const HEADER_MAGIC: [u8; 4] = *b"ZXF1";

/// Size of the serialized [`Header`] in bytes.
pub const HEADER_LEN: usize = 32;

/// Topic prefix for native SOL movements.
pub const TOPIC_SOL: &str = "xfer/sol/";
/// Topic prefix for token movements; the mint and a trailing `/` follow.
pub const TOPIC_SPL_PREFIX: &str = "xfer/spl/";
/// Topic for end-of-slot markers.
pub const TOPIC_SLOT: &str = "slot/";

/// Bit values for `Header::flags`.
pub mod flags {
    /// The payload is a [`super::SlotMarker`] rather than a [`super::TxTransfers`].
    pub const SLOT_MARKER: u16 = 1 << 0;
    /// Published before finalization; the slot may still be abandoned.
    pub const UNCONFIRMED: u16 = 1 << 1;
    /// The publisher dropped at least one message before this one.
    pub const AFTER_DROP: u16 = 1 << 2;
}

/// Fixed 32-byte message header.
///
/// Layout, all little-endian:
///
/// | offset | size | field |
/// |---|---|---|
/// | 0  | 4 | magic `ZXF1` |
/// | 4  | 2 | schema version |
/// | 6  | 2 | flags |
/// | 8  | 8 | seq (monotonic per publisher, starts at 1) |
/// | 16 | 8 | slot |
/// | 24 | 8 | block_time (unix seconds, `i64::MIN` when unknown) |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub schema_version: u16,
    pub flags: u16,
    pub seq: u64,
    pub slot: u64,
    pub block_time: Option<i64>,
}

/// Sentinel written to the `block_time` field when the block time is unknown.
const BLOCK_TIME_NONE: i64 = i64::MIN;

impl Header {
    pub fn new(seq: u64, slot: u64, block_time: Option<i64>, flags: u16) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            flags,
            seq,
            slot,
            block_time,
        }
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..4].copy_from_slice(&HEADER_MAGIC);
        out[4..6].copy_from_slice(&self.schema_version.to_le_bytes());
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out[16..24].copy_from_slice(&self.slot.to_le_bytes());
        out[24..32].copy_from_slice(&self.block_time.unwrap_or(BLOCK_TIME_NONE).to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEADER_LEN || bytes[0..4] != HEADER_MAGIC {
            return None;
        }
        let bt = i64::from_le_bytes(bytes[24..32].try_into().ok()?);
        Some(Self {
            schema_version: u16::from_le_bytes(bytes[4..6].try_into().ok()?),
            flags: u16::from_le_bytes(bytes[6..8].try_into().ok()?),
            seq: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            slot: u64::from_le_bytes(bytes[16..24].try_into().ok()?),
            block_time: if bt == BLOCK_TIME_NONE {
                None
            } else {
                Some(bt)
            },
        })
    }
}

/// One account's balance change within a transaction.
///
/// `mint == None` means native SOL and `account` is then the system account.
/// Otherwise `account` is the token account and `owner` its wallet.
///
/// Raw amounts are strings because an SPL `u64` amount does not survive a
/// round trip through JSON's double, and some clients read the payload as
/// JSON. `delta` is a signed decimal string for the same reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leg {
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// `None` for native SOL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mint: Option<String>,
    /// Owning token program, `None` for native SOL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    pub pre: String,
    pub post: String,
    pub delta: String,
    pub decimals: u8,
    /// True when the account did not exist before the transaction (`pre` is
    /// synthetic zero) — see `created`/`closed` for the mirror case.
    #[serde(default, skip_serializing_if = "is_false")]
    pub created: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub closed: bool,
    /// This leg describes wrapped SOL, and the same movement also appears on
    /// the other topic.
    ///
    /// A wSOL token account's token balance is its lamport balance less the
    /// rent-exempt reserve, so a wSOL transfer moves native lamports too. The
    /// token leg on `xfer/spl/So111.../` and the native leg on `xfer/sol/`
    /// then carry the *same* `delta` for the same account. **Do not add
    /// them.** Their `pre` and `post` do differ: the native side includes the
    /// rent reserve, the token side does not.
    #[serde(default, skip_serializing_if = "is_false")]
    pub wrapped_sol: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Classification of a decoded token-program instruction.
///
/// A balance change alone cannot distinguish a transfer from issuance or a
/// redemption, which matters for USDC and USDT: Circle and Tether mint and
/// burn constantly, and CCTP burns on one chain to mint on another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Transfer,
    TransferChecked,
    MintTo,
    MintToChecked,
    Burn,
    BurnChecked,
    CloseAccount,
    /// Wrapped SOL only: reconciles a wSOL account's token balance with its
    /// lamport balance. This is how a wrap becomes visible.
    SyncNative,
    InitializeAccount,
    FreezeAccount,
    ThawAccount,
    Approve,
    ApproveChecked,
    Revoke,
    SetAuthority,
    /// Native SOL movement decoded from the system program.
    SystemTransfer,
    /// Native SOL movement from `CreateAccount`/`CreateAccountWithSeed`.
    SystemCreateAccount,
}

/// A decoded instruction, giving the from/to pair that balance legs alone
/// cannot express.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedOp {
    pub kind: OpKind,
    pub program: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mint: Option<String>,
    /// Source token account, or source system account for SOL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_owner: Option<String>,
    /// Signer or delegate that authorized the operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    /// Raw amount as a decimal string, when the instruction carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u8>,
    /// `[top_level_index]` for an outer instruction, `[top_level_index, n]`
    /// for the n-th inner instruction under it.
    pub ix_path: Vec<u16>,
    /// Invocation stack height, when the validator recorded it. 1 is top level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_height: Option<u32>,
}

/// Everything published for one transaction on one topic.
///
/// A transaction that moves two mints produces two of these, one per topic,
/// each carrying only that mint's legs and ops. `signature` plus `index`
/// identifies the transaction across topics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxTransfers {
    pub signature: String,
    pub slot: u64,
    /// Index of the transaction within the block.
    pub index: u64,
    pub success: bool,
    /// `Debug` rendering of the `TransactionError`, when the transaction failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
    pub fee: u64,
    pub fee_payer: String,
    /// `None` for the SOL topic, `Some(mint)` for a token topic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mint: Option<String>,
    pub legs: Vec<Leg>,
    pub decoded: Vec<DecodedOp>,
    /// SPL Memo contents, used by exchanges as deposit tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memos: Vec<String>,
}

/// Published once per slot after that slot's transactions, on `slot/`.
///
/// A subscriber that filters a single mint still sees every marker, so it can
/// tell "no USDC in slot N" from "I lost the message".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotMarker {
    pub slot: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_time: Option<i64>,
    /// Number of transaction messages published for this slot, across topics.
    pub published: u64,
    /// Transactions buffered for this slot that carried no matching transfer.
    pub skipped: u64,
    /// Messages the publisher dropped for this slot because the queue or the
    /// socket was full. Non-zero means the subscriber's view of this slot is
    /// incomplete.
    pub dropped: u64,
    /// `seq` of the first and last message published for this slot, inclusive.
    /// Equal to `(seq_of_this_marker, seq_of_this_marker)` when nothing was
    /// published.
    pub seq_first: u64,
    pub seq_last: u64,
}

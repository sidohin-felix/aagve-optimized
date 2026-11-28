//! Program ids and instruction decoding for the few programs that move value.
//!
//! The layouts here are the stable, long-frozen prefixes of the SPL Token and
//! System program instruction enums. Decoding them by hand rather than pulling
//! in `spl-token` keeps the plugin's dependency tree small — it is loaded
//! in-process by the validator — and avoids a version bump every time those
//! crates move.

/// SPL Token.
pub const SPL_TOKEN: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
/// SPL Token-2022.
pub const SPL_TOKEN_2022: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
/// System program.
pub const SYSTEM: &str = "11111111111111111111111111111111";
/// SPL Memo v3 (the current one).
pub const MEMO_V3: &str = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";
/// SPL Memo v1, still used by some older integrations.
pub const MEMO_V1: &str = "Memo1UhkJRfHyvLMcVucJwxXeuD728EqVDDwQDxFMNo";

/// Wrapped SOL: native SOL in SPL Token form, 9 decimals, no mint or freeze
/// authority.
///
/// This mint is special in a way no other mint is. A wSOL token account's
/// token balance *is* its lamport balance, less the rent-exempt reserve, so
/// moving wSOL moves native lamports at the same time. The same movement
/// therefore shows up twice: once as an SPL leg on `xfer/spl/So111.../`, and
/// once as a native leg on `xfer/sol/`. Legs on both sides are tagged
/// `wrapped_sol` so a client does not add them together.
pub const WRAPPED_SOL: &str = "So11111111111111111111111111111111111111112";

/// Is this mint wrapped SOL?
pub fn is_wrapped_sol(mint: &str) -> bool {
    mint == WRAPPED_SOL
}

pub fn is_token_program(id: &str) -> bool {
    id == SPL_TOKEN || id == SPL_TOKEN_2022
}

pub fn is_memo_program(id: &str) -> bool {
    id == MEMO_V3 || id == MEMO_V1
}

use crate::event::OpKind;

/// A token-program instruction, decoded far enough to name the accounts
/// involved. Account fields are indices into the instruction's own account
/// list, not into the transaction's account keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenIx {
    pub kind: OpKind,
    pub amount: Option<u64>,
    pub decimals: Option<u8>,
    /// Position of the source token account in the instruction's accounts.
    pub source: Option<usize>,
    pub destination: Option<usize>,
    pub mint: Option<usize>,
    pub authority: Option<usize>,
}

const EMPTY: TokenIx = TokenIx {
    kind: OpKind::Transfer,
    amount: None,
    decimals: None,
    source: None,
    destination: None,
    mint: None,
    authority: None,
};

fn le_u64(data: &[u8], at: usize) -> Option<u64> {
    let end = at.checked_add(8)?;
    data.get(at..end)?.try_into().ok().map(u64::from_le_bytes)
}

/// Decode an SPL Token / Token-2022 instruction.
///
/// Returns `None` for the many instructions that neither move tokens nor
/// change who controls them (`InitializeMint`, the Token-2022 extension
/// instructions, and anything added after this was written).
///
/// Account positions follow the SPL Token instruction documentation. The
/// single-signer and multisig forms place the authority in the same slot —
/// multisig only appends signer accounts after it — so one mapping covers both.
pub fn decode_token_ix(data: &[u8]) -> Option<TokenIx> {
    let (&tag, rest) = data.split_first()?;
    let ix = match tag {
        // InitializeAccount [account, mint, owner, rent]
        1 => TokenIx {
            kind: OpKind::InitializeAccount,
            destination: Some(0),
            mint: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // Approve [source, delegate, owner] { amount }
        4 => TokenIx {
            kind: OpKind::Approve,
            amount: le_u64(rest, 0),
            source: Some(0),
            destination: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // Revoke [source, owner]
        5 => TokenIx {
            kind: OpKind::Revoke,
            source: Some(0),
            authority: Some(1),
            ..EMPTY
        },
        // SetAuthority [mint|account, current_authority]
        6 => TokenIx {
            kind: OpKind::SetAuthority,
            source: Some(0),
            authority: Some(1),
            ..EMPTY
        },
        // Transfer [source, destination, authority] { amount }
        3 => TokenIx {
            kind: OpKind::Transfer,
            amount: le_u64(rest, 0),
            source: Some(0),
            destination: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // MintTo [mint, destination, authority] { amount }
        7 => TokenIx {
            kind: OpKind::MintTo,
            amount: le_u64(rest, 0),
            mint: Some(0),
            destination: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // Burn [account, mint, authority] { amount }
        8 => TokenIx {
            kind: OpKind::Burn,
            amount: le_u64(rest, 0),
            source: Some(0),
            mint: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // CloseAccount [account, destination, authority]
        9 => TokenIx {
            kind: OpKind::CloseAccount,
            source: Some(0),
            destination: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // FreezeAccount [account, mint, freeze_authority]
        10 => TokenIx {
            kind: OpKind::FreezeAccount,
            source: Some(0),
            mint: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // ThawAccount [account, mint, freeze_authority]
        11 => TokenIx {
            kind: OpKind::ThawAccount,
            source: Some(0),
            mint: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // TransferChecked [source, mint, destination, authority] { amount, decimals }
        12 => TokenIx {
            kind: OpKind::TransferChecked,
            amount: le_u64(rest, 0),
            decimals: rest.get(8).copied(),
            source: Some(0),
            mint: Some(1),
            destination: Some(2),
            authority: Some(3),
        },
        // ApproveChecked [source, mint, delegate, owner] { amount, decimals }
        13 => TokenIx {
            kind: OpKind::ApproveChecked,
            amount: le_u64(rest, 0),
            decimals: rest.get(8).copied(),
            source: Some(0),
            mint: Some(1),
            destination: Some(2),
            authority: Some(3),
        },
        // MintToChecked [mint, destination, authority] { amount, decimals }
        14 => TokenIx {
            kind: OpKind::MintToChecked,
            amount: le_u64(rest, 0),
            decimals: rest.get(8).copied(),
            mint: Some(0),
            destination: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // BurnChecked [account, mint, authority] { amount, decimals }
        15 => TokenIx {
            kind: OpKind::BurnChecked,
            amount: le_u64(rest, 0),
            decimals: rest.get(8).copied(),
            source: Some(0),
            mint: Some(1),
            authority: Some(2),
            ..EMPTY
        },
        // SyncNative [account]
        //
        // The wrap step. Lamports are transferred into a wSOL token account
        // with an ordinary System transfer, which leaves the token balance
        // stale; SyncNative then sets the token balance to the account's
        // lamports minus the rent-exempt reserve. Without decoding it, a wrap
        // looks like an unexplained lamport change with no token instruction.
        17 => TokenIx {
            kind: OpKind::SyncNative,
            source: Some(0),
            ..EMPTY
        },
        // InitializeAccount2 / InitializeAccount3 [account, mint] { owner }
        16 | 18 => TokenIx {
            kind: OpKind::InitializeAccount,
            destination: Some(0),
            mint: Some(1),
            ..EMPTY
        },
        _ => return None,
    };
    Some(ix)
}

/// A System program instruction that moves lamports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemIx {
    pub kind: OpKind,
    pub lamports: u64,
    /// Position of the funding account in the instruction's accounts.
    pub from: usize,
    pub to: usize,
}

/// Decode the two System program instructions that move lamports between
/// accounts a client would call a transfer.
///
/// System instructions are bincode-encoded with a 4-byte little-endian
/// discriminant. `Transfer` is 2, `CreateAccount` is 0 and
/// `CreateAccountWithSeed` is 3; the latter two fund a new account, which a
/// balance-only view cannot tell apart from a plain transfer.
///
/// `TransferWithSeed` (11) is deliberately not decoded: its accounts are
/// `[from, base, to]`, and it is rare enough that the balance legs are a
/// better source of truth than a hand-rolled layout.
pub fn decode_system_ix(data: &[u8]) -> Option<SystemIx> {
    let tag = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
    match tag {
        // CreateAccount { lamports, space, owner } [from, to]
        0 => Some(SystemIx {
            kind: OpKind::SystemCreateAccount,
            lamports: le_u64(data, 4)?,
            from: 0,
            to: 1,
        }),
        // Transfer { lamports } [from, to]
        2 => Some(SystemIx {
            kind: OpKind::SystemTransfer,
            lamports: le_u64(data, 4)?,
            from: 0,
            to: 1,
        }),
        // CreateAccountWithSeed { base, seed, lamports, space, owner } [from, to, base?]
        //
        // `seed` is a bincode String: 8-byte length then bytes. The fixed
        // prefix is the 32-byte base pubkey, so lamports sits after the seed.
        3 => {
            let seed_len = le_u64(data, 4 + 32)? as usize;
            let at = 4usize
                .checked_add(32)?
                .checked_add(8)?
                .checked_add(seed_len)?;
            Some(SystemIx {
                kind: OpKind::SystemCreateAccount,
                lamports: le_u64(data, at)?,
                from: 0,
                to: 1,
            })
        }
        _ => None,
    }
}

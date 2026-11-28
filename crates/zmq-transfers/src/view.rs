//! Plain, owned-or-borrowed views of the data the Geyser callback hands us.
//!
//! The extractor works against these rather than against
//! `agave_geyser_plugin_interface` types for two reasons: the interface types
//! are a web of `&'a` slices that are only valid inside the callback, and
//! tests need to build a transaction by hand without a validator.
//!
//! [`crate::adapter`] converts a `ReplicaTransactionInfoVersions` into a
//! [`TxView`]; nothing else in the crate touches the interface types.

/// A token balance entry, as the runtime reports it.
///
/// `mint`, `owner` and `program_id` arrive from the validator already base58
/// encoded, so they stay as strings all the way to the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenBalanceView<'a> {
    /// Index into [`TxView::account_keys`].
    pub account_index: u8,
    pub mint: &'a str,
    pub owner: &'a str,
    pub program_id: &'a str,
    /// Raw amount, as a decimal string.
    pub amount: &'a str,
    pub decimals: u8,
}

/// One instruction, outer or inner, with its position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IxView<'a> {
    /// Index into [`TxView::account_keys`] of the program being invoked.
    pub program_id_index: u8,
    /// Indices into [`TxView::account_keys`] of the instruction's accounts.
    pub accounts: &'a [u8],
    pub data: &'a [u8],
    /// `[outer]` or `[outer, inner_position]`.
    pub ix_path: Vec<u16>,
    /// 1 for a top-level instruction; deeper for a CPI, when recorded.
    pub stack_height: Option<u32>,
}

/// Everything the extractor needs about one executed transaction.
#[derive(Clone, Debug)]
pub struct TxView<'a> {
    /// Base58 signature.
    pub signature: String,
    pub slot: u64,
    pub index: u64,
    /// `None` when the transaction succeeded, otherwise the rendered error.
    pub err: Option<String>,
    pub fee: u64,
    /// Static message keys, then loaded writable, then loaded readonly — the
    /// order every index in the transaction and its metadata refers to.
    pub account_keys: Vec<String>,
    pub pre_balances: &'a [u64],
    pub post_balances: &'a [u64],
    pub pre_token_balances: &'a [TokenBalanceView<'a>],
    pub post_token_balances: &'a [TokenBalanceView<'a>],
    /// Outer instructions followed by inner instructions, each carrying its
    /// own `ix_path`. Empty when the validator did not record them.
    pub instructions: Vec<IxView<'a>>,
}

impl TxView<'_> {
    pub fn success(&self) -> bool {
        self.err.is_none()
    }

    /// The fee payer is always the first account key.
    pub fn fee_payer(&self) -> &str {
        self.account_keys.first().map(String::as_str).unwrap_or("")
    }

    pub fn key(&self, index: u8) -> Option<&str> {
        self.account_keys
            .get(usize::from(index))
            .map(String::as_str)
    }
}

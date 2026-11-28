//! The only module that touches `agave_geyser_plugin_interface` payload types.
//!
//! Everything here runs inside the validator's callback, on borrowed data that
//! dies when the callback returns, so the job is to build an owned-enough
//! [`TxView`] and hand it to the extractor.

use agave_geyser_plugin_interface::{
    geyser_plugin_interface::ReplicaTransactionInfoVersions,
    transaction_status_meta::TransactionStatusMeta,
};
use solana_message::VersionedMessage;

use crate::view::{IxView, TokenBalanceView, TxView};

/// Borrowed scratch space for one transaction.
///
/// `TxView` holds `&'a` slices, so the vectors they point into have to outlive
/// it. The caller keeps this alive for as long as the view.
#[derive(Default)]
pub struct Scratch<'a> {
    pre_token: Vec<TokenBalanceView<'a>>,
    post_token: Vec<TokenBalanceView<'a>>,
}

/// Pull the `V5` payload out of the version enum.
///
/// `V0_0_4` carries the same fields plus the legacy TowerBFT vote flag, so it
/// is accepted too and the flag ignored. Any future version is skipped rather
/// than guessed at: a plugin built against 8.0.0 must not pretend to
/// understand a layout it has never seen.
pub fn as_v5<'a>(tx: &'a ReplicaTransactionInfoVersions<'a>) -> Option<V5Like<'a>> {
    match tx {
        ReplicaTransactionInfoVersions::V0_0_5(info) => Some(V5Like {
            signature: info.signature.to_string(),
            transaction: info.transaction,
            meta: info.transaction_status_meta,
            index: info.index,
            is_vote: None,
        }),
        ReplicaTransactionInfoVersions::V0_0_4(info) => Some(V5Like {
            signature: info.signature.to_string(),
            transaction: info.transaction,
            meta: info.transaction_status_meta,
            index: info.index,
            is_vote: Some(info.is_vote),
        }),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Version-independent handle on the fields we use.
pub struct V5Like<'a> {
    pub signature: String,
    pub transaction: &'a solana_transaction::versioned::VersionedTransaction,
    pub meta: &'a TransactionStatusMeta<'a>,
    pub index: usize,
    /// `Some` only on `V0_0_4`; `V0_0_5` dropped the flag.
    pub is_vote: Option<bool>,
}

/// Does this transaction touch a token program at all?
///
/// `svm/src/transaction_balances.rs` only collects token balances when the
/// account keys include a token program, and any CPI into it must list it. So
/// this is the same cheap test the runtime uses, applied before we allocate
/// anything: it rejects vote transactions and most of the block.
pub fn touches_token_program(tx: &V5Like) -> bool {
    tx.meta.pre_token_balances.is_some_and(|b| !b.is_empty())
        || tx.meta.post_token_balances.is_some_and(|b| !b.is_empty())
}

/// Build the full account key list in the order every index refers to:
/// static message keys, then loaded writable, then loaded readonly.
fn account_keys(tx: &V5Like) -> Vec<String> {
    let message = &tx.transaction.message;
    // Matched exhaustively on purpose: a message version added later must be a
    // compile error here, not a silently empty key list that would mis-resolve
    // every account index in the metadata.
    let static_keys: &[solana_pubkey::Pubkey] = match message {
        VersionedMessage::Legacy(m) => &m.account_keys,
        VersionedMessage::V0(m) => &m.account_keys,
        // V1 carries no address lookup tables, so `loaded_addresses` below is
        // empty for it and the static keys are the whole list.
        VersionedMessage::V1(m) => &m.account_keys,
    };
    let loaded = tx.meta.loaded_addresses;
    let mut keys = Vec::with_capacity(
        static_keys
            .len()
            .saturating_add(loaded.writable.len())
            .saturating_add(loaded.readonly.len()),
    );
    keys.extend(static_keys.iter().map(ToString::to_string));
    keys.extend(loaded.writable.iter().map(ToString::to_string));
    keys.extend(loaded.readonly.iter().map(ToString::to_string));
    keys
}

/// Convert the interface types into a [`TxView`].
///
/// `scratch` must outlive the returned view.
pub fn to_view<'a>(
    tx: &'a V5Like<'a>,
    slot: u64,
    scratch: &'a mut Scratch<'a>,
    decode_instructions: bool,
) -> TxView<'a> {
    let meta = tx.meta;

    scratch.pre_token = meta
        .pre_token_balances
        .unwrap_or(&[])
        .iter()
        .map(token_balance)
        .collect();
    scratch.post_token = meta
        .post_token_balances
        .unwrap_or(&[])
        .iter()
        .map(token_balance)
        .collect();

    let instructions = if decode_instructions {
        build_instructions(tx)
    } else {
        Vec::new()
    };

    TxView {
        signature: tx.signature.clone(),
        slot,
        index: tx.index as u64,
        err: meta.status.err().map(|e| e.to_string()),
        fee: meta.fee,
        account_keys: account_keys(tx),
        pre_balances: meta.pre_balances,
        post_balances: meta.post_balances,
        pre_token_balances: &scratch.pre_token,
        post_token_balances: &scratch.post_token,
        instructions,
    }
}

fn token_balance<'a>(
    b: &'a agave_geyser_plugin_interface::transaction_status_meta::TransactionTokenBalance<'a>,
) -> TokenBalanceView<'a> {
    TokenBalanceView {
        account_index: b.account_index,
        mint: b.mint,
        owner: b.owner,
        program_id: b.program_id,
        amount: b.ui_token_amount.amount,
        decimals: b.ui_token_amount.decimals,
    }
}

/// Flatten outer and inner instructions into one list with `ix_path` set.
///
/// Every field is borrowed straight out of the transaction and its metadata —
/// `CompiledInstruction::accounts` and `data` are `Vec`s inside types we only
/// hold a reference to, so nothing is copied here.
fn build_instructions<'a>(tx: &'a V5Like<'a>) -> Vec<IxView<'a>> {
    let message = &tx.transaction.message;
    let outer = match message {
        VersionedMessage::Legacy(m) => &m.instructions,
        VersionedMessage::V0(m) => &m.instructions,
        VersionedMessage::V1(m) => &m.instructions,
    };

    let inner = tx.meta.inner_instructions.unwrap_or(&[]);
    let mut out = Vec::with_capacity(outer.len().saturating_add(inner.len()));

    for (i, ix) in outer.iter().enumerate() {
        let top = u16::try_from(i).unwrap_or(u16::MAX);
        out.push(IxView {
            program_id_index: ix.program_id_index,
            accounts: &ix.accounts,
            data: &ix.data,
            ix_path: vec![top],
            stack_height: Some(1),
        });
        // Inner instructions are grouped by the outer index they belong to.
        for group in inner.iter().filter(|g| usize::from(g.index) == i) {
            for (n, nested) in group.instructions.iter().enumerate() {
                out.push(IxView {
                    program_id_index: nested.instruction.program_id_index,
                    accounts: &nested.instruction.accounts,
                    data: &nested.instruction.data,
                    ix_path: vec![top, u16::try_from(n).unwrap_or(u16::MAX)],
                    stack_height: nested.stack_height,
                });
            }
        }
    }
    out
}

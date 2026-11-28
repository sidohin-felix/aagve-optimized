//! Turns one executed transaction into per-mint [`TxTransfers`] messages.
//!
//! Two independent sources are combined:
//!
//! * **Balance legs** — the `pre_token_balances` / `post_token_balances` the
//!   runtime collects in `svm/src/transaction_balances.rs`, and the native
//!   `pre_balances` / `post_balances`. These are authoritative: a swap routed
//!   through four AMMs still shows the net change on every account it touched,
//!   whether the token program was called directly or through a CPI.
//! * **Decoded instructions** — the from/to pair and the operation kind, which
//!   balances cannot express. A balance drop of 100 USDC looks identical
//!   whether it was transferred or burned.
//!
//! Legs are the fallback when instruction recording is off; decoding is what
//! makes the stream useful for attribution.

use crate::{
    event::{DecodedOp, Leg, OpKind, TxTransfers},
    programs,
    view::{TokenBalanceView, TxView},
};
use std::collections::BTreeMap;

/// Which mints to publish.
#[derive(Clone, Debug, Default)]
pub enum MintFilter {
    /// Every mint the transaction touched.
    #[default]
    All,
    /// Only these base58 mints.
    Only(Vec<String>),
}

impl MintFilter {
    pub fn matches(&self, mint: &str) -> bool {
        match self {
            MintFilter::All => true,
            MintFilter::Only(mints) => mints.iter().any(|m| m == mint),
        }
    }

    pub fn is_empty_allowlist(&self) -> bool {
        matches!(self, MintFilter::Only(m) if m.is_empty())
    }
}

/// Extractor settings taken from the plugin config.
#[derive(Clone, Debug)]
pub struct ExtractOptions {
    pub mints: MintFilter,
    /// Publish native SOL movements on `xfer/sol/`.
    pub publish_sol: bool,
    /// Publish transactions that failed. Token balances do not change on
    /// failure, but the fee is still charged, so these are SOL-only.
    pub publish_failed: bool,
    /// Decode instructions into from/to pairs. Costs a pass over the
    /// instruction list; turn off if only net balance deltas are wanted.
    pub decode_instructions: bool,
    /// Collect SPL Memo contents.
    pub collect_memos: bool,
    /// Skip native SOL legs whose only change is the fee the payer paid.
    pub skip_fee_only_sol: bool,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            mints: MintFilter::All,
            publish_sol: false,
            publish_failed: false,
            decode_instructions: true,
            collect_memos: true,
            skip_fee_only_sol: true,
        }
    }
}

/// A token account's balance on one side of the transaction.
#[derive(Clone, Copy)]
struct Side<'a> {
    amount: u128,
    decimals: u8,
    owner: &'a str,
    program_id: &'a str,
}

fn parse_amount(raw: &str) -> u128 {
    // The runtime writes a plain decimal u64. Anything else is a bug upstream;
    // treat it as zero rather than panicking inside the validator process.
    raw.parse::<u128>().unwrap_or(0)
}

fn index_balances<'a>(balances: &'a [TokenBalanceView<'a>]) -> BTreeMap<(u8, &'a str), Side<'a>> {
    let mut out = BTreeMap::new();
    for b in balances {
        out.insert(
            (b.account_index, b.mint),
            Side {
                amount: parse_amount(b.amount),
                decimals: b.decimals,
                owner: b.owner,
                program_id: b.program_id,
            },
        );
    }
    out
}

/// Build the per-mint messages for one transaction.
///
/// Returns `(mint, message)` pairs — `None` as the mint for the native SOL
/// message. An empty result means nothing matched the filter and the
/// transaction can be dropped without publishing.
pub fn extract(tx: &TxView, opts: &ExtractOptions) -> Vec<(Option<String>, TxTransfers)> {
    let mut out = Vec::new();
    if !tx.success() && !opts.publish_failed {
        return out;
    }

    // A failed transaction's instructions describe intent, not effect: the
    // runtime rolled the state back, so its token balances are identical
    // before and after. Reporting its decoded instructions would announce
    // transfers that never happened, so only the balance legs survive — and
    // for a failure those are just the fee. The same goes for its memos.
    let effects_happened = tx.success();

    let memos = if opts.collect_memos && effects_happened {
        collect_memos(tx)
    } else {
        Vec::new()
    };

    let token_legs = token_legs(tx, opts);
    let decoded = if opts.decode_instructions && effects_happened {
        decode_ops(tx, &token_legs)
    } else {
        Vec::new()
    };

    // Token messages: one per mint.
    let mut by_mint: BTreeMap<String, (Vec<Leg>, Vec<DecodedOp>)> = BTreeMap::new();
    for (mint, leg) in token_legs {
        by_mint.entry(mint).or_default().0.push(leg);
    }
    for op in decoded {
        // An op without a mint (CloseAccount on an already-drained account,
        // say) cannot be routed to a topic, so it is dropped rather than
        // duplicated across every mint in the transaction.
        if let Some(mint) = op.mint.clone() {
            if opts.mints.matches(&mint) {
                by_mint.entry(mint).or_default().1.push(op);
            }
        }
    }

    for (mint, (legs, ops)) in by_mint {
        if legs.is_empty() && ops.is_empty() {
            continue;
        }
        out.push((
            Some(mint.clone()),
            TxTransfers {
                signature: tx.signature.clone(),
                slot: tx.slot,
                index: tx.index,
                success: tx.success(),
                err: tx.err.clone(),
                fee: tx.fee,
                fee_payer: tx.fee_payer().to_string(),
                mint: Some(mint),
                legs,
                decoded: ops,
                memos: memos.clone(),
            },
        ));
    }

    if opts.publish_sol {
        let legs = sol_legs(tx, opts);
        let ops = if opts.decode_instructions && effects_happened {
            decode_system_ops(tx)
        } else {
            Vec::new()
        };
        if !legs.is_empty() || !ops.is_empty() {
            out.push((
                None,
                TxTransfers {
                    signature: tx.signature.clone(),
                    slot: tx.slot,
                    index: tx.index,
                    success: tx.success(),
                    err: tx.err.clone(),
                    fee: tx.fee,
                    fee_payer: tx.fee_payer().to_string(),
                    mint: None,
                    legs,
                    decoded: ops,
                    memos,
                },
            ));
        }
    }

    out
}

/// Account indices that hold wrapped SOL.
///
/// Taken from the token balances the runtime already collected, so this costs
/// a pass over a short list rather than any extra lookup. Used to tag the
/// *native* leg of a wSOL account, which is the same movement as its token
/// leg.
fn wrapped_sol_indices(tx: &TxView) -> std::collections::BTreeSet<u8> {
    tx.pre_token_balances
        .iter()
        .chain(tx.post_token_balances.iter())
        .filter(|b| programs::is_wrapped_sol(b.mint))
        .map(|b| b.account_index)
        .collect()
}

/// Token balance legs, paired by `(account_index, mint)`.
///
/// An account created by the transaction appears only in post, and one closed
/// by it only in pre; the missing side counts as zero and the leg is marked
/// `created` or `closed` so a client can tell a genuine zero from an absence.
///
/// Legs whose balance did not change are dropped: a swap lists every account
/// it may touch, and most of them do not move.
fn token_legs(tx: &TxView, opts: &ExtractOptions) -> Vec<(String, Leg)> {
    let pre = index_balances(tx.pre_token_balances);
    let post = index_balances(tx.post_token_balances);

    let mut keys: Vec<(u8, &str)> = pre.keys().copied().collect();
    keys.extend(post.keys().copied());
    keys.sort_unstable();
    keys.dedup();

    let mut out = Vec::new();
    for (account_index, mint) in keys {
        if !opts.mints.matches(mint) {
            continue;
        }
        let p = pre.get(&(account_index, mint));
        let q = post.get(&(account_index, mint));
        let side = match q.or(p) {
            Some(s) => *s,
            None => continue,
        };
        let pre_amount = p.map(|s| s.amount).unwrap_or(0);
        let post_amount = q.map(|s| s.amount).unwrap_or(0);
        if pre_amount == post_amount {
            continue;
        }
        let account = match tx.key(account_index) {
            Some(k) => k.to_string(),
            // An index past the key list means the metadata and the
            // transaction disagree. Skip rather than guess.
            None => continue,
        };
        out.push((
            mint.to_string(),
            Leg {
                account,
                owner: Some(side.owner.to_string()),
                mint: Some(mint.to_string()),
                program: Some(side.program_id.to_string()),
                pre: pre_amount.to_string(),
                post: post_amount.to_string(),
                delta: delta_string(pre_amount, post_amount),
                decimals: side.decimals,
                created: p.is_none(),
                closed: q.is_none(),
                wrapped_sol: programs::is_wrapped_sol(mint),
            },
        ));
    }
    out
}

/// Native SOL legs from the lamport balance arrays.
///
/// The fee payer's delta includes the fee. When `skip_fee_only_sol` is set and
/// the payer's entire change is the fee, the leg is dropped — otherwise every
/// transaction on the chain would produce a SOL message.
fn sol_legs(tx: &TxView, opts: &ExtractOptions) -> Vec<Leg> {
    let n = tx.pre_balances.len().min(tx.post_balances.len());
    let wrapped = wrapped_sol_indices(tx);
    let mut out = Vec::new();
    for i in 0..n {
        let pre = u128::from(tx.pre_balances[i]);
        let post = u128::from(tx.post_balances[i]);
        if pre == post {
            continue;
        }
        if i == 0 && opts.skip_fee_only_sol {
            // `pre - post == fee` means the payer only paid the fee.
            if pre.checked_sub(post) == Some(u128::from(tx.fee)) {
                continue;
            }
        }
        let index = u8::try_from(i).unwrap_or(u8::MAX);
        let account = match tx.key(index) {
            Some(k) => k.to_string(),
            None => continue,
        };
        out.push(Leg {
            account,
            owner: None,
            mint: None,
            program: None,
            pre: pre.to_string(),
            post: post.to_string(),
            delta: delta_string(pre, post),
            decimals: 9,
            created: pre == 0,
            closed: post == 0,
            // A wSOL token account's lamports move with its token balance, so
            // this leg and the one on the wSOL topic are one movement seen
            // twice.
            wrapped_sol: wrapped.contains(&index),
        });
    }
    out
}

fn delta_string(pre: u128, post: u128) -> String {
    if post >= pre {
        // Difference of two u64-range values always fits.
        (post - pre).to_string()
    } else {
        format!("-{}", pre - post)
    }
}

/// Resolve a token account to its owner, using the legs we already built.
fn owner_of<'a>(legs: &'a [(String, Leg)], account: &str) -> Option<&'a str> {
    legs.iter()
        .find(|(_, l)| l.account == account)
        .and_then(|(_, l)| l.owner.as_deref())
}

/// Resolve a token account to its mint, for instructions that do not name one.
///
/// `Transfer` (the unchecked form) carries no mint account, so the only way to
/// route it to a topic is through the balance legs for its source or
/// destination. A transfer between two accounts that both ended at the same
/// balance they started with cannot be routed — but then there is nothing to
/// report either.
fn mint_of<'a>(legs: &'a [(String, Leg)], accounts: &[&str]) -> Option<&'a str> {
    for account in accounts {
        if let Some((mint, _)) = legs.iter().find(|(_, l)| l.account == *account) {
            return Some(mint);
        }
    }
    None
}

/// Decode every token-program instruction in the transaction.
fn decode_ops(tx: &TxView, legs: &[(String, Leg)]) -> Vec<DecodedOp> {
    let mut out = Vec::new();
    for ix in &tx.instructions {
        let program = match tx.key(ix.program_id_index) {
            Some(p) => p,
            None => continue,
        };
        if !programs::is_token_program(program) {
            continue;
        }
        let decoded = match programs::decode_token_ix(ix.data) {
            Some(d) => d,
            None => continue,
        };

        // Instruction account positions -> transaction account keys.
        let at = |pos: Option<usize>| -> Option<&str> {
            let idx = *ix.accounts.get(pos?)?;
            tx.key(idx)
        };
        let source = at(decoded.source);
        let destination = at(decoded.destination);
        let mint_account = at(decoded.mint);
        let authority = at(decoded.authority);

        // Prefer the mint the instruction names, then what the legs say, and
        // for SyncNative fall back to wrapped SOL: the instruction is only
        // valid on a native token account, so the mint is known even when the
        // account's net balance did not change and so produced no leg. Without
        // this, a wrap whose account nets to zero over the transaction loses
        // its explaining instruction.
        let mint = mint_account
            .map(str::to_string)
            .or_else(|| {
                let mut candidates = Vec::new();
                if let Some(s) = source {
                    candidates.push(s);
                }
                if let Some(d) = destination {
                    candidates.push(d);
                }
                mint_of(legs, &candidates).map(str::to_string)
            })
            .or_else(|| {
                (decoded.kind == OpKind::SyncNative).then(|| programs::WRAPPED_SOL.to_string())
            });

        out.push(DecodedOp {
            kind: decoded.kind,
            program: program.to_string(),
            mint,
            from: source.map(str::to_string),
            from_owner: source.and_then(|s| owner_of(legs, s)).map(str::to_string),
            to: destination.map(str::to_string),
            to_owner: destination
                .and_then(|d| owner_of(legs, d))
                .map(str::to_string),
            authority: authority.map(str::to_string),
            amount: decoded.amount.map(|a| a.to_string()),
            decimals: decoded.decimals,
            ix_path: ix.ix_path.clone(),
            stack_height: ix.stack_height,
        });
    }
    out
}

/// Decode System program lamport movements.
fn decode_system_ops(tx: &TxView) -> Vec<DecodedOp> {
    let mut out = Vec::new();
    for ix in &tx.instructions {
        let program = match tx.key(ix.program_id_index) {
            Some(p) => p,
            None => continue,
        };
        if program != programs::SYSTEM {
            continue;
        }
        let decoded = match programs::decode_system_ix(ix.data) {
            Some(d) => d,
            None => continue,
        };
        let at = |pos: usize| -> Option<&str> { tx.key(*ix.accounts.get(pos)?) };
        out.push(DecodedOp {
            kind: decoded.kind,
            program: program.to_string(),
            mint: None,
            from: at(decoded.from).map(str::to_string),
            from_owner: None,
            to: at(decoded.to).map(str::to_string),
            to_owner: None,
            authority: at(decoded.from).map(str::to_string),
            amount: Some(decoded.lamports.to_string()),
            decimals: Some(9),
            ix_path: ix.ix_path.clone(),
            stack_height: ix.stack_height,
        });
    }
    out
}

/// Pull SPL Memo payloads out of the instruction list.
///
/// Exchanges use these as deposit tags, so a client watching a deposit address
/// needs them alongside the transfer.
fn collect_memos(tx: &TxView) -> Vec<String> {
    let mut out = Vec::new();
    for ix in &tx.instructions {
        let program = match tx.key(ix.program_id_index) {
            Some(p) => p,
            None => continue,
        };
        if !programs::is_memo_program(program) {
            continue;
        }
        // Memo data is UTF-8 by the program's own validation, but a failed
        // transaction can carry anything, so this is lossy rather than strict.
        out.push(String::from_utf8_lossy(ix.data).into_owned());
    }
    out
}

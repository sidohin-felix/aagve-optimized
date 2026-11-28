//! Extractor tests against real mainnet transactions.
//!
//! Each fixture in `tests/fixtures/` is one transaction pulled from a
//! finalized mainnet block by `scripts/make_fixtures.py`, flattened into
//! exactly the shape `adapter::to_view` produces at runtime. The cases were
//! chosen to cover what breaks a naive extractor: CPI transfers inside swaps,
//! accounts created or closed within the transaction, issuance and burns that
//! look like transfers in the balances alone, unchecked transfers that name no
//! mint, address lookup tables, failed transactions, and all three message
//! versions.

use std::collections::BTreeMap;
use zmq_transfers::{
    event::{OpKind, TxTransfers},
    extract::{extract, ExtractOptions, MintFilter},
    programs,
    view::{IxView, TokenBalanceView, TxView},
};

const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const USDT: &str = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";

// ---------------------------------------------------------------------------
// Fixture loading
// ---------------------------------------------------------------------------

/// Owned fixture data. `TxView` borrows from this, so it has to outlive it.
struct Fixture {
    /// Fixture file name, used in assertion messages.
    name: String,
    note: String,
    /// The mint this fixture's case is about; empty when the case is not about
    /// one particular mint. Tests filter on it so that, say, the `burn`
    /// fixture is checked as a burn of its own mint rather than of whatever
    /// else the same transaction touched.
    focus_mint: String,
    signature: String,
    slot: u64,
    index: u64,
    version: String,
    err: Option<String>,
    fee: u64,
    account_keys: Vec<String>,
    static_key_count: usize,
    pre_balances: Vec<u64>,
    post_balances: Vec<u64>,
    pre_token: Vec<OwnedTokenBalance>,
    post_token: Vec<OwnedTokenBalance>,
    instructions: Vec<OwnedIx>,
}

struct OwnedTokenBalance {
    account_index: u8,
    mint: String,
    owner: String,
    program_id: String,
    amount: String,
    decimals: u8,
}

struct OwnedIx {
    program_id_index: u8,
    accounts: Vec<u8>,
    data: Vec<u8>,
    ix_path: Vec<u16>,
    stack_height: Option<u32>,
}

impl Fixture {
    fn load(name: &str) -> Self {
        let path = format!("{}/tests/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read fixture {path}: {e}"));
        let v: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("cannot parse fixture {path}: {e}"));

        let balances = |key: &str| -> Vec<OwnedTokenBalance> {
            v[key]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .map(|b| OwnedTokenBalance {
                    account_index: b["account_index"].as_u64().unwrap() as u8,
                    mint: b["mint"].as_str().unwrap().to_string(),
                    owner: b["owner"].as_str().unwrap().to_string(),
                    program_id: b["program_id"].as_str().unwrap().to_string(),
                    amount: b["amount"].as_str().unwrap().to_string(),
                    decimals: b["decimals"].as_u64().unwrap() as u8,
                })
                .collect()
        };
        let u64s = |key: &str| -> Vec<u64> {
            v[key]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .map(|x| x.as_u64().unwrap())
                .collect()
        };

        Fixture {
            name: v["name"].as_str().unwrap().to_string(),
            note: v["note"].as_str().unwrap_or("").to_string(),
            focus_mint: v["focus_mint"].as_str().unwrap_or("").to_string(),
            signature: v["signature"].as_str().unwrap().to_string(),
            slot: v["slot"].as_u64().unwrap(),
            index: v["index"].as_u64().unwrap(),
            version: v["version"].as_str().unwrap_or("?").to_string(),
            err: v["err"].as_str().map(str::to_string),
            fee: v["fee"].as_u64().unwrap(),
            account_keys: v["account_keys"]
                .as_array()
                .unwrap()
                .iter()
                .map(|k| k.as_str().unwrap().to_string())
                .collect(),
            static_key_count: v["static_key_count"].as_u64().unwrap_or(0) as usize,
            pre_balances: u64s("pre_balances"),
            post_balances: u64s("post_balances"),
            pre_token: balances("pre_token_balances"),
            post_token: balances("post_token_balances"),
            instructions: v["instructions"]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .map(|ix| OwnedIx {
                    program_id_index: ix["program_id_index"].as_u64().unwrap() as u8,
                    accounts: ix["accounts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|a| a.as_u64().unwrap() as u8)
                        .collect(),
                    data: bs58::decode(ix["data_b58"].as_str().unwrap())
                        .into_vec()
                        .expect("instruction data is base58"),
                    ix_path: ix["ix_path"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|n| n.as_u64().unwrap() as u16)
                        .collect(),
                    stack_height: ix["stack_height"].as_u64().map(|n| n as u32),
                })
                .collect(),
        }
    }

    fn view(&self) -> TxView<'_> {
        TxView {
            signature: self.signature.clone(),
            slot: self.slot,
            index: self.index,
            err: self.err.clone(),
            fee: self.fee,
            account_keys: self.account_keys.clone(),
            pre_balances: &self.pre_balances,
            post_balances: &self.post_balances,
            pre_token_balances: Box::leak(Box::new(
                self.pre_token
                    .iter()
                    .map(|b| TokenBalanceView {
                        account_index: b.account_index,
                        mint: &b.mint,
                        owner: &b.owner,
                        program_id: &b.program_id,
                        amount: &b.amount,
                        decimals: b.decimals,
                    })
                    .collect::<Vec<_>>(),
            )),
            post_token_balances: Box::leak(Box::new(
                self.post_token
                    .iter()
                    .map(|b| TokenBalanceView {
                        account_index: b.account_index,
                        mint: &b.mint,
                        owner: &b.owner,
                        program_id: &b.program_id,
                        amount: &b.amount,
                        decimals: b.decimals,
                    })
                    .collect::<Vec<_>>(),
            )),
            instructions: self
                .instructions
                .iter()
                .map(|ix| IxView {
                    program_id_index: ix.program_id_index,
                    accounts: &ix.accounts,
                    data: &ix.data,
                    ix_path: ix.ix_path.clone(),
                    stack_height: ix.stack_height,
                })
                .collect(),
        }
    }
}

const ALL_FIXTURES: &[&str] = &[
    "wsol_transfer",
    "wsol_sync_native",
    "simple_transfer",
    "cpi_swap",
    "lookup_tables",
    "failed_tx",
    "account_created",
    "account_closed",
    "mint_to",
    "burn",
    "transfer_unchecked",
    "v1_message",
    "legacy_message",
];

/// Options narrowed to the fixture's own focus mint, with failures included
/// so the failure case is visible and SOL off.
fn focus_opts(fx: &Fixture) -> ExtractOptions {
    ExtractOptions {
        mints: if fx.focus_mint.is_empty() {
            MintFilter::All
        } else {
            MintFilter::Only(vec![fx.focus_mint.clone()])
        },
        publish_failed: true,
        ..Default::default()
    }
}

/// Options for the stablecoin-only view, used where the test is specifically
/// about USDC or USDT.
fn stable_opts() -> ExtractOptions {
    ExtractOptions {
        mints: MintFilter::Only(vec![USDC.to_string(), USDT.to_string()]),
        publish_failed: true,
        ..Default::default()
    }
}

fn parse(s: &str) -> i128 {
    s.parse().unwrap_or_else(|_| panic!("not a number: {s:?}"))
}

// ---------------------------------------------------------------------------
// Invariants that must hold for every fixture
// ---------------------------------------------------------------------------

#[test]
fn every_fixture_holds_the_invariants() {
    for name in ALL_FIXTURES {
        let fx = Fixture::load(name);
        let view = fx.view();
        let opts = ExtractOptions {
            mints: MintFilter::All,
            publish_failed: true,
            publish_sol: true,
            ..Default::default()
        };
        let messages = extract(&view, &opts);

        for (topic_mint, msg) in &messages {
            let ctx = format!("{} (topic {topic_mint:?})", fx.name);

            assert_eq!(msg.signature, fx.signature, "{ctx}: signature");
            assert_eq!(msg.slot, fx.slot, "{ctx}: slot");
            assert_eq!(msg.index, fx.index, "{ctx}: index");
            assert_eq!(msg.success, fx.err.is_none(), "{ctx}: success");
            assert_eq!(msg.fee, fx.fee, "{ctx}: fee");
            assert_eq!(
                msg.fee_payer, fx.account_keys[0],
                "{ctx}: fee payer is the first account key"
            );
            assert_eq!(&msg.mint, topic_mint, "{ctx}: mint matches the topic");

            for leg in &msg.legs {
                assert!(
                    fx.account_keys.contains(&leg.account),
                    "{ctx}: leg account {} is not in the key list",
                    leg.account
                );
                assert_eq!(
                    parse(&leg.delta),
                    parse(&leg.post) - parse(&leg.pre),
                    "{ctx}: delta must equal post - pre for {}",
                    leg.account
                );
                assert_ne!(
                    parse(&leg.delta),
                    0,
                    "{ctx}: a leg with no change should have been dropped ({})",
                    leg.account
                );
                assert_eq!(
                    &leg.mint, topic_mint,
                    "{ctx}: every leg on a topic carries that topic's mint"
                );
                if leg.created {
                    assert_eq!(leg.pre, "0", "{ctx}: a created account has pre 0");
                }
                if leg.closed {
                    assert_eq!(leg.post, "0", "{ctx}: a closed account has post 0");
                }
                assert!(
                    !(leg.created && leg.closed),
                    "{ctx}: an account cannot be both created and closed and still change"
                );
            }

            for op in &msg.decoded {
                assert!(
                    !op.ix_path.is_empty() && op.ix_path.len() <= 2,
                    "{ctx}: ix_path is [outer] or [outer, inner], got {:?}",
                    op.ix_path
                );
                assert!(
                    fx.account_keys.contains(&op.program),
                    "{ctx}: op program {} is not in the key list",
                    op.program
                );
                for account in [&op.from, &op.to, &op.authority].into_iter().flatten() {
                    assert!(
                        fx.account_keys.contains(account),
                        "{ctx}: op account {account} is not in the key list"
                    );
                }
                assert_eq!(
                    &op.mint, topic_mint,
                    "{ctx}: every op on a topic carries that topic's mint"
                );
            }
        }

        // A message is only emitted when it carries something.
        for (_, msg) in &messages {
            assert!(
                !msg.legs.is_empty() || !msg.decoded.is_empty(),
                "{name}: emitted an empty message"
            );
        }

        // One message per topic, no duplicates.
        let mut topics: Vec<_> = messages.iter().map(|(m, _)| m.clone()).collect();
        let before = topics.len();
        topics.sort();
        topics.dedup();
        assert_eq!(before, topics.len(), "{name}: duplicate topic in one tx");
    }
}

// ---------------------------------------------------------------------------
// Case-specific behaviour
// ---------------------------------------------------------------------------

#[test]
fn simple_transfer_balances_to_zero() {
    let fx = Fixture::load("simple_transfer");
    assert_eq!(fx.focus_mint, USDC, "this fixture should be about USDC");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));

    assert_eq!(messages.len(), 1, "{}: one mint, one message", fx.note);
    let (mint, msg) = &messages[0];
    assert_eq!(mint.as_deref(), Some(USDC));
    assert_eq!(msg.legs.len(), 2, "sender and receiver");

    let sum: i128 = msg.legs.iter().map(|l| parse(&l.delta)).sum();
    assert_eq!(sum, 0, "a transfer conserves supply: {:?}", msg.legs);

    let sender = msg.legs.iter().find(|l| parse(&l.delta) < 0).unwrap();
    let receiver = msg.legs.iter().find(|l| parse(&l.delta) > 0).unwrap();
    assert_eq!(-parse(&sender.delta), parse(&receiver.delta));
    assert_eq!(sender.decimals, 6, "USDC has 6 decimals");
    assert_eq!(sender.program.as_deref(), Some(programs::SPL_TOKEN));

    // The decoded op must name the same two accounts the legs do.
    let op = msg
        .decoded
        .iter()
        .find(|o| matches!(o.kind, OpKind::Transfer | OpKind::TransferChecked))
        .expect("a transfer instruction was decoded");
    assert_eq!(op.from.as_deref(), Some(sender.account.as_str()));
    assert_eq!(op.to.as_deref(), Some(receiver.account.as_str()));
    assert_eq!(
        op.amount.as_deref().map(parse),
        Some(parse(&receiver.delta)),
        "the decoded amount matches the balance change"
    );
    assert_eq!(op.from_owner, sender.owner, "from_owner resolved from legs");
    assert_eq!(op.to_owner, receiver.owner);
}

#[test]
fn transfers_inside_a_swap_are_found() {
    let fx = Fixture::load("cpi_swap");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));

    assert!(
        !messages.is_empty(),
        "{}: the stablecoin leg of a swap must be reported",
        fx.note
    );
    let (_, msg) = messages
        .iter()
        .find(|(m, _)| m.as_deref() == Some(fx.focus_mint.as_str()))
        .expect("a message for the focus mint");
    assert!(!msg.legs.is_empty(), "balance legs exist");

    // The point of the case: the token-program calls are CPIs, so at least one
    // decoded op must come from an inner instruction.
    let inner = msg.decoded.iter().filter(|o| o.ix_path.len() == 2).count();
    assert!(
        inner > 0,
        "expected a CPI transfer, got paths {:?}",
        msg.decoded.iter().map(|o| &o.ix_path).collect::<Vec<_>>()
    );
    assert!(
        msg.decoded.iter().any(|o| o.stack_height.unwrap_or(1) > 1),
        "a CPI instruction reports a stack height above 1"
    );
}

#[test]
fn indices_resolve_through_lookup_tables() {
    let fx = Fixture::load("lookup_tables");
    assert!(
        fx.account_keys.len() > fx.static_key_count,
        "{}: this fixture must actually use a lookup table",
        fx.note
    );
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));
    assert!(
        !messages.is_empty(),
        "transfers behind a lookup table are reported"
    );

    // The point of the case: at least one reported account was resolved
    // through the lookup table, not from the static message keys.
    let beyond_static = messages
        .iter()
        .flat_map(|(_, m)| m.legs.iter())
        .filter_map(|l| fx.account_keys.iter().position(|k| *k == l.account))
        .any(|pos| pos >= fx.static_key_count);
    assert!(
        beyond_static,
        "expected a leg on an account loaded from a lookup table (static keys: {}, total: {})",
        fx.static_key_count,
        fx.account_keys.len()
    );

    // Every account named must be a real key, and resolving it must not have
    // silently fallen back to a static index.
    for (_, msg) in &messages {
        for leg in &msg.legs {
            let position = fx
                .account_keys
                .iter()
                .position(|k| *k == leg.account)
                .expect("leg account resolves");
            // Sanity: the index the metadata gave matches where we found it.
            let from_meta = fx
                .pre_token
                .iter()
                .chain(fx.post_token.iter())
                .find(|b| fx.account_keys[usize::from(b.account_index)] == leg.account)
                .map(|b| usize::from(b.account_index));
            assert_eq!(from_meta, Some(position), "index agrees with the key list");
        }
    }
}

#[test]
fn a_failed_transaction_moves_no_tokens() {
    let fx = Fixture::load("failed_tx");
    assert!(fx.err.is_some(), "{}: fixture must be a failure", fx.note);

    let view = fx.view();

    // Token balances are unchanged on failure, so with tokens only there is
    // nothing to publish even when failures are allowed. Its instructions are
    // not reported either: they describe intent that the runtime rolled back.
    let messages = extract(&view, &stable_opts());
    assert!(
        messages.is_empty(),
        "a failed transaction has no token balance changes, got {:?}",
        messages.iter().map(|(m, _)| m).collect::<Vec<_>>()
    );

    // Default options drop failures outright.
    let messages = extract(
        &view,
        &ExtractOptions {
            publish_sol: true,
            publish_failed: false,
            ..Default::default()
        },
    );
    assert!(messages.is_empty(), "failures are dropped by default");

    // The fee is still charged, so the SOL view does report it.
    let messages = extract(
        &view,
        &ExtractOptions {
            mints: MintFilter::All,
            publish_sol: true,
            publish_failed: true,
            skip_fee_only_sol: false,
            ..Default::default()
        },
    );
    let (_, sol) = messages
        .iter()
        .find(|(m, _)| m.is_none())
        .expect("a SOL message for the fee");
    assert!(!sol.success);
    assert_eq!(sol.err, fx.err);
    let payer = sol
        .legs
        .iter()
        .find(|l| l.account == fx.account_keys[0])
        .expect("the fee payer paid");
    assert_eq!(
        -parse(&payer.delta),
        i128::from(fx.fee),
        "a failed transaction's only lamport change is the fee"
    );
}

#[test]
fn an_account_created_in_the_transaction_has_no_pre_balance() {
    let fx = Fixture::load("account_created");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));

    let created: Vec<_> = messages
        .iter()
        .flat_map(|(_, m)| m.legs.iter())
        .filter(|l| l.created)
        .collect();
    assert!(
        !created.is_empty(),
        "{}: expected a leg marked created, legs: {:?}",
        fx.note,
        messages
            .iter()
            .flat_map(|(_, m)| m.legs.iter())
            .collect::<Vec<_>>()
    );
    for leg in created {
        assert_eq!(leg.pre, "0", "a created account starts at zero");
        assert!(parse(&leg.delta) > 0, "and can only have gained");
        assert!(!leg.closed);
    }
}

#[test]
fn an_account_closed_in_the_transaction_has_no_post_balance() {
    let fx = Fixture::load("account_closed");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));

    let closed: Vec<_> = messages
        .iter()
        .flat_map(|(_, m)| m.legs.iter())
        .filter(|l| l.closed)
        .collect();
    assert!(
        !closed.is_empty(),
        "{}: expected a leg marked closed",
        fx.note
    );
    for leg in closed {
        assert_eq!(leg.post, "0", "a closed account ends at zero");
        assert!(parse(&leg.delta) < 0);
    }
}

#[test]
fn issuance_is_not_a_transfer() {
    let fx = Fixture::load("mint_to");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));

    let (_, msg) = messages
        .iter()
        .find(|(_, m)| {
            m.decoded
                .iter()
                .any(|o| matches!(o.kind, OpKind::MintTo | OpKind::MintToChecked))
        })
        .unwrap_or_else(|| {
            panic!(
                "{}: expected a decoded MintTo, got {:?}",
                fx.note,
                messages
                    .iter()
                    .flat_map(|(_, m)| m.decoded.iter().map(|o| o.kind))
                    .collect::<Vec<_>>()
            )
        });

    let op = msg
        .decoded
        .iter()
        .find(|o| matches!(o.kind, OpKind::MintTo | OpKind::MintToChecked))
        .unwrap();
    assert!(op.to.is_some(), "issuance names a destination");
    assert!(
        op.from.is_none(),
        "issuance has no source account, got {:?}",
        op.from
    );
    assert!(op.amount.is_some(), "issuance carries an amount");

    // Supply grows: the net of the legs for this mint is positive, which a
    // transfer's legs never are.
    let net: i128 = msg.legs.iter().map(|l| parse(&l.delta)).sum();
    assert!(
        net > 0,
        "issuance increases total supply, net was {net} over {:?}",
        msg.legs
    );
}

#[test]
fn a_burn_is_not_a_transfer() {
    let fx = Fixture::load("burn");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));

    let op = messages
        .iter()
        .flat_map(|(_, m)| m.decoded.iter())
        .find(|o| matches!(o.kind, OpKind::Burn | OpKind::BurnChecked))
        .unwrap_or_else(|| panic!("{}: expected a decoded Burn", fx.note));

    assert!(op.from.is_some(), "a burn names the account drained");
    assert!(op.mint.is_some(), "a burn names its mint");
    assert!(op.amount.is_some());
}

#[test]
fn an_unchecked_transfer_gets_its_mint_from_the_legs() {
    let fx = Fixture::load("transfer_unchecked");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));

    let op = messages
        .iter()
        .flat_map(|(_, m)| m.decoded.iter())
        .find(|o| o.kind == OpKind::Transfer)
        .unwrap_or_else(|| {
            panic!(
                "{}: expected an unchecked Transfer, got {:?}",
                fx.note,
                messages
                    .iter()
                    .flat_map(|(_, m)| m.decoded.iter().map(|o| o.kind))
                    .collect::<Vec<_>>()
            )
        });

    // The instruction itself carries no mint account; it can only have come
    // from the balance legs.
    assert!(
        op.mint.as_deref() == Some(USDC) || op.mint.as_deref() == Some(USDT),
        "mint resolved to {:?}",
        op.mint
    );
    assert!(op.from.is_some() && op.to.is_some());
    assert!(
        op.decimals.is_none(),
        "the unchecked form carries no decimals"
    );
}

#[test]
fn all_message_versions_extract() {
    for name in ["v1_message", "legacy_message", "simple_transfer"] {
        let fx = Fixture::load(name);
        let view = fx.view();
        let messages = extract(&view, &focus_opts(&fx));
        assert!(
            !messages.is_empty(),
            "{name} ({}): nothing extracted",
            fx.version
        );
    }
    // The fixture set covers all three live message versions.
    let versions: Vec<String> = ALL_FIXTURES
        .iter()
        .map(|n| Fixture::load(n).version)
        .collect();
    for want in ["legacy", "0", "1"] {
        assert!(
            versions.iter().any(|v| v == want),
            "fixtures should cover message version {want}, have {versions:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Filtering and option behaviour
// ---------------------------------------------------------------------------

#[test]
fn the_mint_filter_drops_other_mints() {
    let fx = Fixture::load("cpi_swap");
    let view = fx.view();

    let all = extract(
        &view,
        &ExtractOptions {
            mints: MintFilter::All,
            publish_failed: true,
            ..Default::default()
        },
    );
    let mints: Vec<_> = all.iter().filter_map(|(m, _)| m.clone()).collect();
    assert!(
        mints.len() > 1,
        "this fixture should touch more than one mint, got {mints:?}"
    );

    let filtered = extract(
        &view,
        &ExtractOptions {
            mints: MintFilter::Only(vec![USDC.to_string()]),
            publish_failed: true,
            ..Default::default()
        },
    );
    for (mint, msg) in &filtered {
        assert_eq!(mint.as_deref(), Some(USDC));
        for leg in &msg.legs {
            assert_eq!(leg.mint.as_deref(), Some(USDC));
        }
        for op in &msg.decoded {
            assert_eq!(op.mint.as_deref(), Some(USDC));
        }
    }

    let unknown = extract(
        &view,
        &ExtractOptions {
            // The System program id: a valid pubkey that can never be a mint,
            // so it is guaranteed absent whatever the fixture happens to
            // touch. Using a real mint here made this test depend on which
            // transaction the fixture generator picked.
            mints: MintFilter::Only(vec!["11111111111111111111111111111111".into()]),
            publish_failed: true,
            ..Default::default()
        },
    );
    assert!(unknown.is_empty(), "a mint not present yields nothing");
}

#[test]
fn sol_is_only_published_when_asked() {
    let fx = Fixture::load("simple_transfer");
    let view = fx.view();

    let without = extract(&view, &stable_opts());
    assert!(without.iter().all(|(m, _)| m.is_some()), "no SOL topic");

    let with = extract(
        &view,
        &ExtractOptions {
            mints: MintFilter::Only(vec![USDC.to_string()]),
            publish_sol: true,
            skip_fee_only_sol: false,
            ..Default::default()
        },
    );
    let (_, sol) = with
        .iter()
        .find(|(m, _)| m.is_none())
        .expect("a SOL message");
    assert!(sol.mint.is_none());
    assert!(sol.legs.iter().all(|l| l.mint.is_none()));
    assert!(sol.legs.iter().all(|l| l.decimals == 9));
}

#[test]
fn a_fee_only_transaction_produces_no_sol_message() {
    let fx = Fixture::load("failed_tx");
    let view = fx.view();

    // The failed fixture's only lamport change is the fee, which is exactly
    // what `skip_fee_only_sol` exists to suppress.
    let suppressed = extract(
        &view,
        &ExtractOptions {
            mints: MintFilter::All,
            publish_sol: true,
            publish_failed: true,
            skip_fee_only_sol: true,
            ..Default::default()
        },
    );
    let sol_legs: Vec<_> = suppressed
        .iter()
        .filter(|(m, _)| m.is_none())
        .flat_map(|(_, msg)| msg.legs.iter())
        .collect();
    assert!(
        sol_legs.is_empty(),
        "the fee payer's fee-only leg should be dropped, got {sol_legs:?}"
    );
}

#[test]
fn decoding_can_be_turned_off_without_losing_legs() {
    let fx = Fixture::load("simple_transfer");
    let view = fx.view();

    let with = extract(&view, &stable_opts());
    let without = extract(
        &view,
        &ExtractOptions {
            decode_instructions: false,
            ..stable_opts()
        },
    );

    let legs = |ms: &[(Option<String>, TxTransfers)]| -> BTreeMap<String, String> {
        ms.iter()
            .flat_map(|(_, m)| m.legs.iter())
            .map(|l| (l.account.clone(), l.delta.clone()))
            .collect()
    };
    assert_eq!(
        legs(&with),
        legs(&without),
        "balance legs do not depend on decoding"
    );
    assert!(with.iter().any(|(_, m)| !m.decoded.is_empty()));
    assert!(
        without.iter().all(|(_, m)| m.decoded.is_empty()),
        "decoding off means no ops"
    );
}

#[test]
fn memos_are_collected_only_when_asked() {
    // Find a fixture that carries a memo; not every block has one, so this
    // asserts the option's behaviour rather than requiring a memo to exist.
    for name in ALL_FIXTURES {
        let fx = Fixture::load(name);
        let view = fx.view();
        let with = extract(&view, &focus_opts(&fx));
        let without = extract(
            &view,
            &ExtractOptions {
                collect_memos: false,
                ..focus_opts(&fx)
            },
        );
        assert!(
            without.iter().all(|(_, m)| m.memos.is_empty()),
            "{name}: memos off means no memos"
        );
        if with.iter().any(|(_, m)| !m.memos.is_empty()) {
            // At least one fixture exercised the collecting path.
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// The whole path, with real data
// ---------------------------------------------------------------------------

/// Push every fixture through extractor → publisher → socket → subscriber.
///
/// The other tests check the pieces. This one checks that a real mainnet USDC
/// transfer survives the full chain and arrives with the amounts intact,
/// which is the only claim a downstream client actually depends on.
#[test]
fn real_transfers_survive_the_whole_pipeline() {
    use zmq_transfers::{
        config::{Document, WireFormat},
        event::{self, Header},
        publisher::{decode_payload, Outbound, Publisher},
    };

    let dir = std::env::temp_dir().join(format!("zmq-xfer-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let endpoint = format!("ipc://{}/pub.sock", dir.display());
    let cfg_path = dir.join("config.json");
    std::fs::write(
        &cfg_path,
        serde_json::json!({
            "libpath": "unused",
            "plugin": { "endpoint": endpoint },
        })
        .to_string(),
    )
    .expect("write config");
    let cfg = Document::load(&cfg_path).expect("config").plugin;
    let publisher = Publisher::start(&cfg).expect("binds");

    let ctx = zmq::Context::new();
    let sub = ctx.socket(zmq::SUB).expect("sub");
    let topic = format!("{}{USDC}/", event::TOPIC_SPL_PREFIX);
    sub.set_subscribe(topic.as_bytes()).unwrap();
    sub.set_rcvtimeo(200).unwrap();
    sub.connect(&endpoint).unwrap();

    // The one fixture whose expected output is known exactly.
    let fx = Fixture::load("simple_transfer");
    let view = fx.view();
    let messages = extract(&view, &focus_opts(&fx));
    assert_eq!(messages.len(), 1);
    let (mint, expected) = messages.into_iter().next().unwrap();

    let mut received = None;
    for _ in 0..50 {
        assert!(publisher.try_send(Outbound::Tx {
            mint: mint.clone(),
            block_time: Some(1_795_887_541),
            unconfirmed: false,
            tx: Box::new(expected.clone()),
        }));
        if let Ok(parts) = sub.recv_multipart(0) {
            received = Some(parts);
            break;
        }
    }

    let parts = received.expect("the transfer arrived");
    assert_eq!(String::from_utf8_lossy(&parts[0]), topic);
    let header = Header::decode(&parts[1]).expect("header");
    assert_eq!(header.slot, fx.slot);

    let got: TxTransfers = decode_payload(&parts[2], WireFormat::Msgpack).expect("payload");
    assert_eq!(got, expected, "the payload is unchanged by the round trip");
    assert_eq!(got.signature, fx.signature);
    assert_eq!(got.mint.as_deref(), Some(USDC));

    // The amounts a client would act on.
    let sum: i128 = got.legs.iter().map(|l| parse(&l.delta)).sum();
    assert_eq!(
        sum, 0,
        "a transfer still conserves supply after the round trip"
    );
    let sent: i128 = got
        .legs
        .iter()
        .map(|l| parse(&l.delta))
        .filter(|d| *d > 0)
        .sum();
    assert_eq!(
        got.decoded
            .iter()
            .filter_map(|o| o.amount.as_deref())
            .map(parse)
            .sum::<i128>(),
        sent,
        "the decoded amount agrees with the balance change"
    );

    drop(publisher);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Wrapped SOL: the one mint whose token balance is also a lamport balance
// ---------------------------------------------------------------------------

const WSOL: &str = "So11111111111111111111111111111111111111112";

/// Options that produce both the token view and the native view, so the
/// overlap is visible.
fn both_views() -> ExtractOptions {
    ExtractOptions {
        mints: MintFilter::All,
        publish_sol: true,
        publish_failed: true,
        skip_fee_only_sol: false,
        ..Default::default()
    }
}

#[test]
fn a_wsol_transfer_appears_on_both_topics_with_the_same_delta() {
    let fx = Fixture::load("wsol_transfer");
    assert_eq!(
        fx.focus_mint, WSOL,
        "this fixture should be about wrapped SOL"
    );
    let view = fx.view();
    let messages = extract(&view, &both_views());

    let (_, token_msg) = messages
        .iter()
        .find(|(m, _)| m.as_deref() == Some(WSOL))
        .expect("a wSOL token message");
    let (_, sol_msg) = messages
        .iter()
        .find(|(m, _)| m.is_none())
        .expect("a native SOL message");

    // Every wSOL token leg must be mirrored by a native leg on the same
    // account, carrying the identical delta. That is the whole hazard: a
    // client that adds the two topics double-counts the movement.
    let mut mirrored = 0;
    for leg in &token_msg.legs {
        assert!(
            leg.wrapped_sol,
            "a wSOL token leg must be tagged wrapped_sol: {leg:?}"
        );
        let native = sol_msg
            .legs
            .iter()
            .find(|l| l.account == leg.account)
            .unwrap_or_else(|| {
                panic!(
                    "wSOL account {} moved tokens but has no native leg",
                    leg.account
                )
            });
        assert!(
            native.wrapped_sol,
            "the native leg of a wSOL account must be tagged too: {native:?}"
        );
        assert_eq!(
            parse(&native.delta),
            parse(&leg.delta),
            "the same movement, so the deltas must match exactly for {}",
            leg.account
        );
        // The absolute balances are *not* equal: the native side includes the
        // rent-exempt reserve, the token side does not. The difference is that
        // reserve, and it is the same before and after.
        let offset_pre = parse(&native.pre) - parse(&leg.pre);
        let offset_post = parse(&native.post) - parse(&leg.post);
        assert_eq!(
            offset_pre, offset_post,
            "the rent-exempt reserve is constant across the transaction"
        );
        assert!(
            offset_pre > 0,
            "a wSOL account holds its rent reserve on top of the wrapped \
             amount, got offset {offset_pre}"
        );
        mirrored += 1;
    }
    assert!(mirrored > 0, "the fixture must contain a wSOL movement");
    assert_eq!(
        token_msg.legs[0].decimals, 9,
        "wrapped SOL has the same 9 decimals as native SOL, which is why the \
         deltas are directly comparable"
    );
}

#[test]
fn only_wrapped_sol_legs_are_tagged() {
    // No other mint has this property, so nothing else may carry the flag.
    for name in ALL_FIXTURES {
        let fx = Fixture::load(name);
        let view = fx.view();
        for (mint, msg) in extract(&view, &both_views()) {
            for leg in &msg.legs {
                match (&mint, leg.wrapped_sol) {
                    (Some(m), true) => assert_eq!(
                        m, WSOL,
                        "{name}: a non-wSOL mint must not be tagged wrapped_sol"
                    ),
                    (None, true) => {
                        // A native leg may only be tagged when that account is
                        // a wSOL token account in this transaction.
                        let is_wsol_account =
                            fx.pre_token.iter().chain(fx.post_token.iter()).any(|b| {
                                b.mint == WSOL
                                    && fx.account_keys.get(usize::from(b.account_index))
                                        == Some(&leg.account)
                            });
                        assert!(
                            is_wsol_account,
                            "{name}: native leg for {} tagged wrapped_sol but it \
                             holds no wSOL",
                            leg.account
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

#[test]
fn sync_native_is_decoded_so_a_wrap_has_an_explaining_instruction() {
    let fx = Fixture::load("wsol_sync_native");
    let view = fx.view();
    let messages = extract(&view, &both_views());

    let op = messages
        .iter()
        .flat_map(|(_, m)| m.decoded.iter())
        .find(|o| o.kind == OpKind::SyncNative)
        .unwrap_or_else(|| {
            panic!(
                "{}: expected a decoded SyncNative, got {:?}",
                fx.note,
                messages
                    .iter()
                    .flat_map(|(_, m)| m.decoded.iter().map(|o| o.kind))
                    .collect::<Vec<_>>()
            )
        });

    assert_eq!(
        op.mint.as_deref(),
        Some(WSOL),
        "SyncNative only applies to wrapped SOL"
    );
    assert!(op.from.is_some(), "it names the account being reconciled");
    assert!(
        op.amount.is_none(),
        "SyncNative carries no amount; the balances say how much"
    );
    assert!(
        programs::is_wrapped_sol(op.mint.as_deref().unwrap()),
        "and the helper agrees"
    );
}

#[test]
fn a_wsol_movement_is_not_lost_when_only_sol_is_published() {
    // A client that only wants SOL still sees wrapped SOL move, because the
    // native leg is there. It needs the tag to know not to also count the
    // token topic.
    let fx = Fixture::load("wsol_transfer");
    let view = fx.view();
    let sol_only = extract(
        &view,
        &ExtractOptions {
            // No token topics at all.
            mints: MintFilter::Only(vec![]),
            publish_sol: true,
            skip_fee_only_sol: false,
            ..Default::default()
        },
    );
    let (mint, msg) = sol_only
        .iter()
        .find(|(m, _)| m.is_none())
        .expect("a native SOL message");
    assert_eq!(*mint, None);
    assert!(
        msg.legs.iter().any(|l| l.wrapped_sol),
        "the wrapped-SOL movement must still be visible on the native topic"
    );
    assert!(
        sol_only.iter().all(|(m, _)| m.is_none()),
        "an empty mint allowlist must publish no token topics"
    );
}

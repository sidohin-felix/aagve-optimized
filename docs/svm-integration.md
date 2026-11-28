# Serving accounts to the SVM

The design note names this the largest remaining risk:

> **No integration with the SVM.** Nothing serves accounts to a replayer
> through `AccountLoadCallback` yet.

This is what now exists, what it proves, and — at greater length, because it
is the more useful part — what it does not.

## What is proven

`crates/svm-runtime` puts `StateStore` behind the interface the Solana VM pulls
accounts through, and `crates/svm-runtime/tests/execute.rs` executes real
transactions against it. Four tests, all passing:

| Test | What it establishes |
| --- | --- |
| `a_transfer_executes_against_the_store_and_the_result_lands_back_in_it` | A signed system-program transfer loads its accounts from MDBX, executes in the real runtime, and the resulting balances are committed, flushed, and still correct after closing and reopening the store |
| `a_failing_transfer_rolls_back_but_still_charges_the_fee` | An overdrawn transfer is *processed* and *fails*; only the fee payer is written, the sender is untouched, and the recipient is never created |
| `sysvars_are_served_to_the_svm_from_the_store` | The sysvar cache is filled through the store, and the `Clock` the SVM executes against is the one the store holds |
| `a_store_error_is_counted_and_not_mistaken_for_a_missing_account` | A corrupt on-disk record is detected rather than silently executed around — see "The error channel" below |

Nothing in those tests is mocked except the fork graph, and a single-fork
follower genuinely has no fork relationships to express.

So the storage layer is not the risk it was. The SVM will execute against a
colored-pointer index over MDBX, and the numbers come out right.

## The whole adapter is one method

`solana_svm_callback::TransactionProcessingCallback` asks for exactly this:

```rust
fn get_account_shared_data(&self, pubkey: &Pubkey) -> Option<AccountSharedData>;
```

That is the entire account-loading surface. The design's worry was the size of
this interface; the interface is one function.

## Version skew, measured

The follower targets Agave `5.0.0-alpha.1` (the Alpenglow line). The newest
*published* `solana-svm` is `4.4.2`. The trait is **not the same in both**:

| | published 4.4.2 | Agave 5.0.0-alpha.1 tree |
| --- | --- | --- |
| traits | `TransactionProcessingCallback` | `AccountLoadCallback` + `TransactionProcessingCallback: AccountLoadCallback` |
| required method | `get_account_shared_data` | `get_account_shared_data` (on `AccountLoadCallback`) |
| also present | `inspect_account`, `AccountState` | `get_account_shared_data_if` (default body) |

Both need the same single method from us. That is why `StoreAccounts::load` is
the real adapter and the trait `impl` blocks are two lines each: moving to the
5.0 line means deleting `inspect_account` and adding an `AccountLoadCallback`
impl, and `load` does not change.

This crate builds against 4.4.2 because 5.0.0-alpha.1 is not published. 4.4.2's
`rust-version` is `1.98.1` — exactly this workspace's pinned toolchain, so no
toolchain move is needed.

## The error channel the trait does not have

`get_account_shared_data` returns `Option`, not `Result`. A failed read from
MDBX and an account that genuinely does not exist are therefore
indistinguishable to the SVM — and the second is a normal, valid answer, since
it is how account creation works.

A replayer that swallowed a disk error here would execute against a silently
wrong world and **diverge from consensus with no error surfacing anywhere**.
That is the worst class of bug this system can have: wrong, quiet, and
authoritative.

So `StoreAccounts` counts load failures, `results_are_trustworthy()` is the
check a caller must make after every batch, and `commit` refuses outright once
the count is non-zero. The fourth test induces a real corrupt record (a
truncated value written into the `accounts` table behind the store's back) and
asserts the whole chain: the SVM is told `None`, the counter reads 1, a genuine
miss does *not* increment it, and the commit is rejected.

## A cost worth knowing about

`to_shared_data` copies the account data on every load. `AccountSharedData`
owns an `Arc<Vec<u8>>`; `AccountRecord` owns a `Box<[u8]>`. There is no way to
hand the bytes across without a copy.

Storing `Arc<Vec<u8>>` in the record would make the handover free. It is not
done here because it changes the in-memory side of the on-disk codec and every
caller of `AccountRecord` — a change worth making deliberately, before anyone
measures replay throughput, not as a side effect of this crate.

## What this is not

A replayer. The gap between "the SVM executes against our store" and "this node
follows mainnet" is still most of the work:

1. **No block loop.** No slot advance, no blockhash queue, no per-slot sysvar
   update. The processor is built once at a fixed slot.
2. **One builtin.** Only the system program is registered. A replayer needs the
   BPF loaders (v1–v4), compute budget, stake, vote, config and
   address-lookup-table builtins, plus the BPF program cache loading on-chain
   programs out of the store with the full syscall registry.
3. **Precompiles are stubbed.** `is_precompile` and `process_precompile` use the
   trait defaults, so ed25519 / secp256k1 / secp256r1 instructions would be
   mishandled. For a store adapter the defaults are right; for a replayer they
   are wrong.
4. **The feature set is `all_enabled()`.** It must instead be derived from the
   on-chain feature accounts at each epoch, or execution diverges from the
   cluster on any feature not yet active on mainnet.
5. **Fees and limits are supplied by the caller.** `CheckedTransactionDetails`
   is constructed in the test. A replayer must compute compute-budget limits and
   fees from the transaction's own compute-budget instructions, and check nonce
   and blockhash age — which needs the blockhash queue and `SlotHashes`.
6. ~~**No accounts lattice hash.**~~ Since added: see
   [accounts-lattice-hash.md](accounts-lattice-hash.md). The store now
   maintains it incrementally, bit-identically to Agave, and `svm-runtime`'s
   `an_executed_transaction_leaves_a_verifiable_state_hash` checks that a
   transfer executed here leaves a hash matching a full rescan. What is still
   missing is anything to *compare* it with: nothing fetches the cluster's
   hash, and the store holds no mainnet state. `inspect_account` remains empty
   — the hash is computed in the store's flush, not fed from this hook.
7. **No account locking and no parallelism.** Agave replays batches in parallel
   under account locks. This executes one batch on one thread.
8. **No bootstrap.** The store starts empty. Nothing loads mainnet state from an
   Agave snapshot, so there is nothing real to replay against yet.
9. **`alpenglow_migration_succeeded: false`.** Set that way because the test is
   pre-migration; a real Alpenglow follower must track it.

Item 8 is partly addressed: `crates/snapshot-reader` loads an Agave snapshot's
accounts into the store, verified against bytes Agave wrote — but it has not
been run against a real mainnet snapshot, and the snapshot's bank is not
parsed, so the cluster's own hash is still not in hand. See
[snapshot-bootstrap.md](snapshot-bootstrap.md). The rest is assembly.

## Running it

```bash
source scripts/dev-env.sh    # macOS only
cargo test -p svm-runtime
```

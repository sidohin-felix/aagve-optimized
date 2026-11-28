# Solana follower node with ZMQ transfer stream — design notes

As of 28 Nov 2026

> **Corrections found while implementing this.** See [../README.md](../README.md)
> for the built result. Everything below is the original note, unedited.
>
> 1. **The USDT mint is wrong.** `Es9vMFrzaCERmJfrF4H2FXD4QFKZpXUh7wXbbTGkEyLT`
>    is not an account that exists on mainnet. The real one is
>    `Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB`. USDC is correct. Both are
>    SPL Token with 6 decimals, as the note says.
> 2. **The Geyser callback names differ.** In
>    `agave-geyser-plugin-interface` 8.0.0 the bank-scoped slot-status hook is
>    `update_bank_status(slot, parent, status, bank_id)`, not
>    `update_slot_status_for_bank`. `notify_transaction_for_bank` is correct.
>    `ReplicaTransactionInfoV5` has no `is_vote` field — `V0_0_4` kept it,
>    `V0_0_5` dropped it — so a follower cannot filter votes by flag on the
>    current payload.
> 3. **A third message version is live.** `VersionedMessage` now has
>    `Legacy`, `V0` and `V1`; mainnet block 475,040,468 was 18% legacy, 38% v0
>    and 44% v1. A `getBlock` call needs
>    `maxSupportedTransactionVersion: 1`, and anything walking account keys has
>    to handle `V1` (which carries no address lookup tables).
> 4. **Two Tier 1 flags have changed.** `--limit-ledger-size` is now
>    `--limit-blockstore-size`; the old name survives as a legacy alias with a
>    different minimum. And with `--no-incremental-snapshots`, Agave *ignores*
>    `--full-snapshot-interval-slots` and takes the full-snapshot interval from
>    `--snapshot-interval-slots` instead, so the Tier 1 invocation as written
>    would log a warning and keep the default interval.
> 5. **Failed transactions need care.** The note is right that their token
>    balances are unchanged, but it does not follow that they are harmless to
>    publish: their *instructions* are still present, so decoding them emits
>    transfers that never happened. The plugin suppresses decoded ops and memos
>    for failed transactions and keeps only the fee leg.
> 6. **`xfer/sol/` and `xfer/spl/<MINT>/` are not disjoint.** The topic design
>    here implies native SOL and SPL tokens are separate worlds. Wrapped SOL
>    (`So11111111111111111111111111111111111111112`) breaks that: a wSOL token
>    account's token balance *is* its lamport balance less the rent-exempt
>    reserve, so one movement publishes on both topics with the same `delta`.
>    Measured over three mainnet blocks, 71% of lamport changes that no System
>    instruction explained were wSOL token accounts. Legs on both sides are
>    tagged `wrapped_sol` so a client does not sum them, and `SyncNative` — the
>    wrap step, which this note does not mention — is decoded.

## Goal

Build a Solana mainnet node that verifies the chain, keeps only current account state, and streams every finalized transfer over ZMQ without storing it. It never votes and never produces blocks.

- **Base client:** Agave (Anza, Rust), `master` at commit `27e36ed` (28 Nov 2026).
- **Output:** a Geyser plugin publishing transfers (SOL, SPL, Token-2022) on a ZMQ PUB socket, fire-and-forget.
- **Kept on disk:** current accounts state, one snapshot, a pruned ledger window. No transaction history, no Bigtable.
- **First target client:** detecting USDC and USDT transfers.

The bottom line so far: this design reaches roughly half a validator's RAM (about 128–192 GB, estimate). Going much lower needs a reworked accounts store, not just dropped features.

## Solana client landscape

Solana has four independent implementations, and only Agave and Firedancer carry real stake. The rest are Agave forks that change block building for MEV. In early November about 82% of stake ran Agave-based clients and about 16–18% Firedancer-based ([Guardian](https://guardian.security/blog/is-solana-secure/), [Solana Teams](https://www.solanateams.com/blog/solana-validators-sfdp-changes-staking-teams-jobs-2026)).

| Client | Built by | Language | Type | Status (Nov 2026) | Approx. stake |
| --- | --- | --- | --- | --- | --- |
| Agave | Anza | Rust | Reference implementation | Mainnet | ~1% plain, base of ~80% |
| Jito-Solana / Jito BAM | Jito Labs | Rust | Agave fork + MEV auction | Mainnet | ~58% combined |
| Harmonic | Harmonic | Rust | Agave fork + block-builder marketplace (also on Firedancer) | Mainnet | ~22% Agave, ~11% Firedancer |
| Rakurai | Rakurai | Rust | Agave/Jito fork, new scheduler | Mainnet | ~2% (Jan) |
| Paladin | Paladin | Rust | Jito fork, anti-sandwich | Appears inactive | ~0 |
| Firedancer | Jump Crypto | C | Fully independent | Mainnet since 12 Dec 2025 | ~16–18% (all variants) |
| Frankendancer | Jump Crypto | C + Rust | Hybrid: Firedancer networking, Agave execution | Fading | ~2% |
| Sig | Syndica | Zig | Fully independent, read-optimized | Not on mainnet | — |
| Mithril | Overclock | Go | Independent verifying full node | Test cluster only | — |
| Tinydancer | Tinydancer team | Rust | Light client | Stalled since Dec 2023 | n/a |

Stake split per [valscope](https://valscope.app/). Alpenglow (Votor consensus) went live on mainnet on 21 Oct 2026 at slot 459,653,000; Rotor is not yet scheduled ([Chainstack](https://docs.chainstack.com/docs/solana-alpenglow-consensus)).

## Hardware and pruning by client

Every full client prunes the ledger, and only Mithril targets small hardware. An unpruned ledger is on the order of 400 TB, so on Solana "pruned vs full" just means how large a window you keep.

| Client | CPU | RAM | Disk | Network | Pruning |
| --- | --- | --- | --- | --- | --- |
| Agave and its forks | 12 cores / 24 threads, ≥2.8 GHz, SHA + AVX2 | 256 GB+ (512 GB for RPC with indexes) | NVMe: accounts 1 TB+, ledger 1 TB+, snapshots 500 GB+ | 2 Gbit/s staked, 10 recommended | `--limit-ledger-size` (shreds); unset = keep until disk full |
| Firedancer / Frankendancer | 24 cores min, 32 recommended (AVX-512), cores pinned per tile | 256 GB min, 512 GB recommended | Same as Agave | 300 Mbps min, 1 Gbit/s recommended | `ledger.limit_size`, default 200M shreds ≈ 400 GB |
| Sig | Not published | Not published | Not published | Not published | Unknown |
| Mithril | 6–8 fast cores (Zen 4, ≥3.5 GHz) | Under 8 GB reported (16–32 GB target) | 1 TB+ PCIe 4.0 NVMe | Home internet | No pruning settings documented |

Production operators run well above Agave's minimums: 24+ cores at 3.5+ GHz, 384–512 GB ECC RAM, 10 Gbps ([Everstake](https://everstake.one/resources/blog/solana-validator-node-hardware-vs-cloud-2026)). Sources: [Anza requirements](https://docs.anza.xyz/operations/requirements), [Firedancer hardware](https://www.mintlify.com/firedancer-io/firedancer/getting-started/hardware-requirements), [Firedancer ledger config](https://www.mintlify.com/firedancer-io/firedancer/config/ledger), [Mithril README](https://github.com/Overclock-Validator/mithril).

## Mithril: realistic status

Mithril is alpha software: usable for self-verifying mainnet on cheap hardware, not ready to secure stake. Repo: [Overclock-Validator/mithril](https://github.com/Overclock-Validator/mithril), active branch `alpenglow-dev` (`dev` = pre-Alpenglow full node).

**Works**

- Alpha released 15 Jan 2026: follows and verifies mainnet on modest hardware.
- Own Go rewrite of the SVM, tested against Firedancer's conformance suite.
- v0.1.0-frodo (Jul 2026) votes and produces blocks on the Alpenglow community testnet.

**Limits**

- README: "not yet considered production-ready".
- Validator mode is experimental; block production fails closed around epoch-transition slots and partitioned-reward slots; versioned transactions are dropped.
- Repair serving and Rotor relay are not implemented.
- Still needs an external RPC's `getBlock` for catch-up; rare bankhash mismatches under investigation.
- Audit stalled: PR #352 (opened 11 Nov, merged 18 Nov 2026) adds a README notice that Mithril "has gone without a security audit for at least a year".
- Missed Alpenglow's mainnet activation; no mainnet validator date announced.

**RPC methods supported:** `getAccountInfo`, `getBankHash` (Mithril extension), `getBlockHeight`, `getEpochInfo`, `getInflationReward`, `getLatestBlockhash`. Planned: transaction simulation, send transaction, leader schedule. Nothing else (no `getBalance`, `getProgramAccounts`, `getTransaction`, WebSockets).

Why it matters here: it proves a state-only verifying node can run in under 8 GB RAM, by using its own accounts store.

## Agave internals: what still runs without voting

`--no-voting` only clears the vote keypairs (`core/src/validator.rs`); every service is still constructed. The biggest costs (accounts index, replay) are needed regardless.

| Component | Cost | Needed for a follower? |
| --- | --- | --- |
| Accounts index (`--accounts-index-limit`, default `unlimited` = all in RAM) | Biggest RAM consumer | Yes, but can live on disk |
| Account storage (mmap'd files, ~495 GB in Jul 2026) | Disk + page cache | Yes |
| Write cache (default 15 GB), read cache (~3 GB) | RAM | Yes, can be smaller |
| Replay (`replay_transactions_threads` = all cores) | Main CPU cost | Yes, this is the verification |
| Shred receive, sigverify, erasure recovery | CPU + bandwidth | Yes |
| Snapshot creation (incremental every 200 slots, full every 200k) | CPU + I/O spikes | Only one snapshot for restarts |
| TPU (2 QUIC servers, sigverify, banking, forwarding, broadcast) in `core/src/tpu.rs` | Threads; CPU if sent traffic | No |
| `BlockCreationLoop` + `PohRecorder` | Mostly idle off-leader | No |
| Votor server, BLS sigverify, `BLSVotingService` | Idle for unstaked nodes | Mostly no |
| `ServeRepairService` | CPU + outbound bandwidth | No (less helpful peer) |
| Retransmit | ~0 for unstaked nodes | — |
| Gossip | ~1–2 cores + bandwidth (estimate) | Yes, can be restricted |

**Key code findings**

1. **Finality is carried in blocks.** `BlockFooterV1` (`entry/src/block_component.rs`) holds `block_final_cert`; `runtime/src/block_component_processor.rs` validates it on replay and sends it to the consensus pool. A replay-only node learns finality one block late, with no vote traffic.
2. **Unstaked nodes receive no votes.** `votor/src/peer_list_updater.rs`: staked nodes push only to the staked set plus `--votor-peer-overrides`.
3. **Unstaked nodes are Turbine leaves.** `DATA_PLANE_FANOUT = 200` (`turbine/src/cluster_nodes.rs`) gives 200 + 40,000 slots; unstaked nodes have no children.
4. **`--restricted-repair-only-mode` is a trap.** It calls `remove_tvu()`, so the node gets no Turbine shreds and must repair every block.
5. **Thread pools default to all cores:** rayon global, replay transactions, TPU sigverify, TVU shred and BLS sigverify (`validator/src/cli/thread_args.rs`).

## Follower mode plan

Start with config only, then a small patch set; the accounts-index rework is the only path to small hardware.

**Tier 1: config only**

```bash
agave-validator \
  --no-voting --private-rpc \
  --geyser-plugin-config zmq-transfers.json \
  --accounts-index-limit 25GB \
  --accounts-db-write-cache-limit 4GB \
  --no-incremental-snapshots --full-snapshot-interval-slots 500000 \
  --limit-ledger-size 50000000 \
  --log-messages-bytes-limit 1024 \
  --gossip-validator <a few trusted staked identities> \
  --replay-transactions-threads <N> \
  --tpu-sigverify-threads 1 --tvu-bls-shred-sigverify-threads 1
  # no --enable-rpc-transaction-history, no bigtable
```

- The 4 GB write cache is a guess to tune.
- Keep one full snapshot instead of `--no-snapshots`, so restarts don't need a download.
- `--gossip-validator` cuts gossip work but makes you depend on those peers.

**Tier 2: small patches (a `--follower` flag)**

1. Don't build `Tpu`: make it an `Option` in `validator.rs`, call `remove_tpu()` and `remove_tpu_forwards()`, skip its join. RPC `sendTransaction` doesn't need it.
2. Skip `BlockCreationLoop`; check what replay still reads from `PohRecorder` (it calls reset), a stub may be needed.
3. Votor networking off: `remove_alpenglow()`, no vote QUIC endpoint, no BLS verifier, no `BLSVotingService`; rely on footer certificates.
4. Separate opt-in flag to stop serving repair: `remove_serve_repair()`, no `ServeRepairService`.
5. Size thread pools for a follower instead of all cores.

**Tier 3: deeper ideas**

- Replay only blocks that are notarized in a later footer; never waste work on skipped forks (+1–2 slots latency).
- Rework the accounts index for a node that never switches forks quickly: about one entry per account. This is the real RAM win (Mithril's approach).
- Fetch blocks via a trusted RPC's `getBlock` instead of Turbine: removes Turbine, repair and most gossip, but adds a trust dependency.

## ZMQ transfer publisher (Geyser plugin)

Build the publisher as a Geyser plugin, not a fork: Agave already hands plugins full per-transaction data and stores none of it when RPC history is off.

**Data source.** After replay, `rpc/src/transaction_status_service.rs` builds a `TransactionStatusMeta` (status, fee, `pre_balances`/`post_balances`, `pre_token_balances`/`post_token_balances`, inner instructions, logs, `loaded_addresses`) and calls `notify_transaction_for_bank(tx, slot, bank_id)` on each plugin, with the full transaction.

**No history.** `validator.rs` starts the pipeline when a plugin is loaded (`is_plugin_transaction_history_required`), but the database write batch exists only if `enable_rpc_transaction_history`. Only block time, height and epoch rewards are written (`write_block_meta`).

**Finality: buffer until rooted (recommended).** Hold each bank's events keyed by `bank_id`; publish on `SlotStatus::Rooted` (= finalized under Alpenglow), drop on `Dead`. Clients never see a reorg; latency ≈ 150 ms finality plus replay. Alternative: publish immediately with `(slot, bank_id)` plus slot events, and make clients roll back.

**Message format**

```
PUB tcp://*:5556, multipart [topic, header, payload]
topic   = "xfer/sol/" | "xfer/spl/<MINT>/" | "slot/"
header  = seq (u64 per publisher), slot, block_time, schema version
payload = protobuf/msgpack: signature, tx index, status, fee, fee payer,
          legs[{account, owner, mint, program, pre, post, delta, decimals}],
          decoded[{kind, from, to, amount, ix_path}]
```

- Mint in the topic lets ZMQ prefix filtering deliver only the mints a client wants.
- PUB drops on `SNDHWM` and late joiners miss messages: `seq` + `slot/` markers let clients detect gaps.
- Gap recovery options: refresh balances via minimal RPC `getAccountInfo`, or a small in-memory ring of the last N finalized slots behind a ZMQ request socket.
- The pruned ledger window is the re-emit window: roll back to an older snapshot and replay to re-publish.

**Plugin rules**

1. Never block: the transaction-status channel is `unbounded()`. Callback pushes to a bounded queue; a separate thread encodes and sends with `DONTWAIT`, dropping and counting on overflow.
2. Never panic: the plugin runs in-process.
3. Build against `agave-geyser-plugin-interface = "=8.0.0"` and the same Rust toolchain; rebuild on every Agave upgrade.
4. Enable transaction notifications only; account notifications are the most expensive hook.

**Sketch** (method names taken from `geyser-plugin-manager` call sites; verify against the 8.0.0 crate)

```rust
impl GeyserPlugin for ZmqTransfers {
    fn transaction_notifications_enabled(&self) -> bool { true }
    fn account_data_notifications_enabled(&self) -> bool { false }

    fn notify_transaction_for_bank(&self, tx: ReplicaTransactionInfoVersions, slot: u64, bank_id: u64) -> Result<()> {
        let ReplicaTransactionInfoVersions::V0_0_5(info) = tx else { return Ok(()) };
        if let Some(ev) = extract_transfers(info, slot) {
            self.pending.entry(bank_id).or_default().push(ev);
        }
        Ok(())
    }

    fn update_slot_status_for_bank(&self, slot: u64, _parent: Option<u64>, status: &SlotStatus, bank_id: u64) -> Result<()> {
        match status {
            SlotStatus::Rooted => if let Some(evs) = self.pending.remove(&bank_id) {
                let _ = self.tx_queue.try_send(Batch { slot, evs }); // bounded; drop if full
            },
            SlotStatus::Dead(_) => { self.pending.remove(&bank_id); }
            _ => {}
        }
        Ok(())
    }
}
// separate thread: tx_queue -> encode -> zmq PUB send(DONTWAIT), seq += 1
```

## Detecting USDC and USDT transfers

Yes: every USDC and USDT balance change, including ones inside swaps and other program calls, shows up in `pre_token_balances`/`post_token_balances` with mint, owner and amount. Both are classic SPL Token mints (not Token-2022), so there are no transfer fees or hooks to handle.

| Token | Mint | Program |
| --- | --- | --- |
| USDC | `EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v` | SPL Token |
| USDT | `Es9vMFrzaCERmJfrF4H2FXD4QFKZpXUh7wXbbTGkEyLT` | SPL Token |

Mint addresses are from memory; confirm them on an explorer before hard-coding.

**How Agave collects token balances** (`svm/src/transaction_balances.rs`, `collect_balances`):

- Runs only if the transaction's account keys include a known token program (`is_known_spl_token_id`). Any CPI into the token program must list it, so CPI transfers are covered.
- Walks every account key (static and lookup-table keys, writable or not). An entry is recorded if the account is owned by a token program, unpacks as a token account, and its mint account unpacks under the same program.
- Each entry carries `account_index`, `mint`, `owner` (the wallet), `program_id`, `ui_token_amount` (amount + decimals).

**Handle these in the extractor**

- **Accounts created in the tx** appear only in post; **closed accounts** only in pre. Treat the missing side as 0.
- **Mint and burn** (Circle/Tether issuance, CCTP) change balances without a transfer: classify via instructions (`MintTo`, `Burn`, `*Checked`).
- **Delegated transfers:** the signer is a delegate, not the `owner`; balance deltas still attribute to the owner.
- **Failed transactions** leave token balances unchanged but still charge SOL fees.
- **Memos** (used for exchange deposit tags) are in the transaction's instructions: decode the Memo program alongside.
- **Frozen accounts** (both issuers can freeze) show no change; `FreezeAccount`/`ThawAccount` only visible via instructions.

**Not exposed by this hook:** pending/unexecuted transactions (only executed ones are notified), and anything that changes balances outside a transaction (not a factor for these two tokens).

## Realistic resource expectations

Dropping history takes you from RPC-class to below validator-class hardware, not to small hardware. A staked validator already keeps no history and still needs 256 GB.

| Setup | RAM | CPU | Disk |
| --- | --- | --- | --- |
| Agave RPC with history | 512 GB+ | 16–32 cores | Several TB |
| Agave validator | 256–512 GB | 24–32 cores | 2–3 TB |
| **Our follower** (tier 1 + tier 2 + ZMQ plugin) | **~128–192 GB**, index on disk | **12–16 fast cores** | **~1.5 TB** |
| Follower with reworked accounts store (Mithril approach) | 32–64 GB | 8 fast cores | 1–2 TB NVMe |

All follower figures are estimates to be measured.

**What doesn't shrink**

- **State:** AccountsDB storage files were about 495 GB in Jul 2026 ([Solana](https://solana.com/news/rent-reduction-deep-dive)), and Agave 4.2's 90% rent cut will speed up growth ([crypto.news](https://crypto.news/solana-agave-42-rent-cut-larger-transactions-200ms-slots/)).
- **Accounts index:** even 64 bytes per account was 32 GB at 500M accounts ([toly via TechFlow](https://techflowpost.com/en-US/article/18251)); the count and Agave's entry size are larger now.
- **Replay CPU:** every mainnet transaction, in real time; slot times are moving from 400 ms toward 200 ms.
- **Turbine bandwidth:** unchanged.

**What fire-and-forget does buy:** steady I/O (accounts only, so one fast NVMe instead of three or four), a recovery window set by `--limit-ledger-size`, and a node simple enough that an accounts-store rework becomes feasible. The extra cost of the plugin is token-balance collection (one extra account read and parse per token account touched) plus inner-instruction recording.

## Idea: replace AccountsDB with MDBX, Erigon-style

Partly right. An MDBX (or LMDB) B+tree would remove Agave's in-RAM accounts index and plausibly bring RAM to the 32–64 GB range or below. But on Solana's write load the binding limit moves from RAM to NVMe write volume, and Erigon itself no longer keeps its main state in MDBX alone.

**What Erigon actually did.** Erigon's original win was a flat key-value state layout on MDBX instead of storing Ethereum's Merkle trie node by node. Erigon 3 went further: it stores most data in immutable segment files, with state in four domains (account, storage, code, commitment), and MDBX `chaindata` holds only recent blocks, state and recent history ([Erigon README](https://cdn.jsdelivr.net/gh/erigontech/erigon@main/README.md)). Recommended RAM is 32 GB or more.

**Where the argument holds**

- **The index disappears from RAM.** In a B+tree the "index" is the tree's interior pages. Those are a small fraction of the data (a rough estimate is around 1%, so a few GB), and the OS page cache keeps them hot. Leaves are read from NVMe on demand.
- **No commitment trie to maintain.** Solana hashes state with an accounts lattice hash that is updated per account, not a Merkle trie. Erigon's hardest domain (commitment) has no equivalent here; you only need the old value of each account at write time, which you read anyway.
- **Readers fit replay.** MDBX readers are lock-free and memory-mapped, which suits parallel transaction execution.
- **Housekeeping goes away.** Agave's clean, shrink and ancient-append-vec machinery is replaced by page reuse inside the tree.
- **Instant restarts.** The node reopens its own database instead of rebuilding the index from a snapshot.

**Where it breaks: write amplification**

Pubkeys are random, so updates scatter across the tree. Each updated account rewrites at least its 4 KB leaf page, plus branch pages up to the root (copy-on-write). The libmdbx author put the cost at roughly 8 pages for a trivial write ([openldap-technical](https://lists.openldap.org/hyperkitty/list/openldap-technical@openldap.org/message/OEYPDS5F6P6H4BCJ5LMTAL2MUR52JLAK)); batching many updates into one transaction shares the branch pages, but each scattered account still costs a leaf.

Illustrative, with an assumed (unmeasured) 50,000 distinct accounts written per slot:

| Slot time | Leaf writes | Sustained write rate | Per day |
| --- | --- | --- | --- |
| 400 ms | 50,000 × 4 KB = 200 MB/slot | ~500 MB/s | ~43 TB |
| 200 ms | 200 MB/slot | ~1 GB/s | ~86 TB |

If the real number is near this, it exceeds the endurance of most NVMe drives within weeks. Agave's append-only files write close to the actual bytes changed. The per-slot write count is the first thing to measure.

**Other costs**

- **Long read transactions block page reuse.** An open MDBX reader pins old pages, so the file grows. Replay reads must be short; no long scans.
- **Bootstrapping from a snapshot.** Loading ~495 GB of state that isn't sorted by pubkey needs an external sort first (for MDBX's fast append mode), otherwise it's slow random inserts.
- **Big values.** Program accounts up to 10 MB go to overflow pages; fine, but worth testing.
- **Integration size.** Replacing `accounts-db` inside Agave touches a very large API. The cleaner route is a new minimal replayer on Agave's standalone `solana-svm` crate, providing accounts through its callback interface (`svm-callback`), with MDBX underneath.

**Recommended design: hybrid, like Erigon 3**

1. **In-RAM overlay** for unrooted banks and hot accounts. Only rooted (finalized) state is written down.
2. **Commit every N slots,** not every slot. Hot accounts (AMM pools, oracles, market-maker token accounts) are written once per batch instead of once per slot. Accounts touched once still cost a leaf each.
3. **Cold state in immutable sorted files** merged in the background, with MDBX holding only recent and hot state. This turns random page rewrites into sequential writes, which is why Erigon 3 moved this way.

**Measure before building**

- Distinct writable accounts per slot, and how many repeat across 10, 100 and 1,000 slots (from replay on the follower, or from the plugin stream).
- Bytes written per slot by Agave today, for comparison.
- A prototype MDBX load with mainnet-shaped keys and value sizes: write rate and drive wear at 400 ms and 200 ms slots.

## Next steps

Build the plugin first, run it on mainnet, and measure before deciding on the accounts-index rework.

- [ ] Fetch `agave-geyser-plugin-interface` 8.0.0 and confirm the trait method names and `ReplicaTransactionInfoV5` fields
- [ ] Scaffold the plugin crate: extractor, bounded queue, ZMQ sender thread, config JSON
- [ ] Write a small ZMQ subscriber that filters `xfer/spl/<USDC mint>/` for testing
- [ ] Unit-test the extractor on real mainnet transactions (swaps, CPI transfers, account create/close, failed txs, lookup tables)
- [ ] Run Tier 1 config + plugin on mainnet; record RSS, CPU per thread pool, disk I/O
- [ ] Draft the Tier 2 `--follower` patch against commit `27e36ed`
- [ ] Decide on the accounts-index rework from the measurements

**Open questions**

- Do clients need from/to pairs (instruction decoding), or are per-account balance deltas enough?
- Wire format: protobuf or msgpack?
- Gap recovery: accept loss and refresh via RPC, or keep an in-memory ring of recent slots?
- Publish on `Rooted` only, or also offer an unconfirmed stream?
- Is serving repair to peers acceptable to turn off?

## Code pointers and sources

All paths are in [anza-xyz/agave](https://github.com/anza-xyz/agave) at commit `27e36ed`.

| Path | What's there |
| --- | --- |
| `core/src/validator.rs` | Service construction; `voting_disabled`; `initialize_rpc_transaction_history_services`; plugin-required check |
| `core/src/tpu.rs` | TPU: QUIC servers, sigverify, banking, forwarding, broadcast |
| `core/src/tvu.rs` | TVU: shred fetch, retransmit, sigverify, Votor, replay |
| `votor/src/peer_list_updater.rs` | Who sends votes to whom; unstaked behaviour |
| `entry/src/block_component.rs` | `BlockFooterV1` with `block_final_cert` |
| `runtime/src/block_component_processor.rs` | Footer validation; finalization certs to the pool |
| `rpc/src/transaction_status_service.rs` | Builds `TransactionStatusMeta`; plugin notify; blockstore writes gated on RPC history |
| `svm/src/transaction_balances.rs` | Native and token balance collection |
| `transaction-status-client-types/src/lib.rs` | `TransactionStatusMeta`, `TransactionTokenBalance` |
| `geyser-plugin-manager/src/transaction_notifier.rs` | `ReplicaTransactionInfoV5`, `notify_transaction_for_bank` |
| `geyser-plugin-manager/src/slot_status_notifier.rs` | Slot statuses incl. `Rooted`, `Dead` |
| `validator/src/commands/run/execute.rs` | Flag wiring; `restricted_repair_only_mode` |
| `validator/src/cli/thread_args.rs` | Thread-pool defaults |
| `validator/src/commands/run/args/accounts_db_config.rs` | Index limit, read/write cache flags |
| `turbine/src/cluster_nodes.rs` | `DATA_PLANE_FANOUT = 200` |

**Sources**

- [Anza: Agave validator requirements](https://docs.anza.xyz/operations/requirements)
- [Firedancer hardware requirements](https://www.mintlify.com/firedancer-io/firedancer/getting-started/hardware-requirements) and [ledger config](https://www.mintlify.com/firedancer-io/firedancer/config/ledger)
- [Mithril repo](https://github.com/Overclock-Validator/mithril), [PR #352](https://github.com/Overclock-Validator/mithril/pull/352), [Solana Compass on Mithril block production](https://solanacompass.com/news/mithril-produces-blocks-on-alpenglow-test-cluster-making-solanas-fourth-validator-client-a-reality)
- [valscope stake by client](https://valscope.app/), [Guardian: client shares 6 Nov 2026](https://guardian.security/blog/is-solana-secure/)
- [Chainstack: Alpenglow status](https://docs.chainstack.com/docs/solana-alpenglow-consensus)
- [Solana: rent reduction deep dive (state size)](https://solana.com/news/rent-reduction-deep-dive)
- [Erigon README](https://cdn.jsdelivr.net/gh/erigontech/erigon@main/README.md), [libmdbx author on LMDB write amplification](https://lists.openldap.org/hyperkitty/list/openldap-technical@openldap.org/message/OEYPDS5F6P6H4BCJ5LMTAL2MUR52JLAK)
- [Syndica: Sig](https://syndica.io/open-source/sig), [Solana Compass: Tinydancer](https://solanacompass.com/projects/tinydancer)

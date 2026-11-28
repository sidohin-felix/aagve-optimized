# Tier 2 `--follower` patch set — what landed and what did not

As of 28 Nov 2026, against [anza-xyz/agave](https://github.com/anza-xyz/agave) at
`27e36ed` — which is still the tip of `master`, so the design note's code
pointers are current rather than stale.

The patch series is in [../patches/tier2-follower](../patches/tier2-follower).
Four commits, applying cleanly to `27e36ed`:

```bash
git clone https://github.com/anza-xyz/agave.git && cd agave
git checkout 27e36ed && git am /path/to/patches/tier2-follower/*.patch
```

**It has not been compiled.** See [Not verified](#not-verified) below.

## Result

Two of the five Tier 2 items are implemented. The other three turn out to be
either wrong, actively dangerous, or worth nothing — in each case for a reason
that is visible in the source and that the design note did not account for.

| Tier 2 item | Outcome |
| --- | --- |
| 1. Don't build `Tpu` | **Done.** The one substantial win. |
| 2. Skip `BlockCreationLoop` | **Rejected.** Saves a thread that wakes once a second, and costs the PoH initialization replay needs. |
| 3. Votor networking off, no BLS verifier | **Rejected.** Dropping the BLS sigverifier kills the validator. |
| 4. Opt-in: stop serving repair | **Done.** |
| 5. Size thread pools for a follower | **Rejected as specified.** Replaced with a startup summary. |

## What the flags do

`--follower` implies `--no-voting` and, in `core/src/validator.rs`:

* does not construct `Tpu` — `FetchStage`, `SigVerifyStage`, `BankingStage`,
  the forwarding stage, `BroadcastStage`, two stake-weighted QUIC servers, the
  TPU entry notifier and the staked-nodes updater service;
* does not publish the TPU, TPU-forwards or Alpenglow ports in gossip, so peers
  do not send transactions or consensus messages here in the first place;
* logs one line naming what was and was not built, and tags the
  `validator-new` datapoint with `follower_mode`.

`--follower-no-serve-repair` additionally skips `ServeRepairService` and
unpublishes the repair port. It is deliberately not implied by `--follower`:
declining to answer repair makes this node a worse peer for everyone else.
Requesting repair for itself is a separate path inside the TVU's
`RepairService` and is untouched.

The TVU ports stay published. That is the entire difference from
`--restricted-repair-only-mode`, which removes them (`execute.rs:633-637`) and
so forces the node to repair every block instead of receiving it over Turbine.

Two halves are needed and the design note only described one. `node.info
.remove_tpu()` and friends are `ContactInfo` methods
(`gossip/src/contact_info.rs:219-228`) that only drop a socket from this node's
gossip advertisement; they do not stop a service from being constructed.
Skipping the service while still advertising the port would black-hole
transactions that peers forward here.

## Why item 2 was rejected

The design note asks to skip `BlockCreationLoop` and wonders whether
"a stub may be needed" for `PohRecorder`. Both halves of the answer are in
`core/src/block_creation_loop.rs`:

* **A stub is needed, and specifically this one.** `start_loop` opens with
  `w_poh_recorder.enable_alpenglow()` followed by `reset_poh_recorder(...)`,
  under the comment *"BlockCreationLoop is the sole modifier of
  poh_recorder"* (lines 313-319). Skip the loop and the `PohRecorder` is never
  put into Alpenglow mode and never gets its initial reset — which replay
  depends on.
* **There is nothing to save.** The main loop blocks in a `select_biased!`
  with `default(Duration::from_secs(1)) => continue` (line 349). Off-leader it
  wakes once per second and does nothing. The note's own table already says
  "Mostly idle off-leader"; the measurement confirms it is not worth a patch.

A secondary entanglement, had it been worth pursuing: `BlockCreationLoop::new`
returns the `reward_aggregates` sender and owns `RewardCertsService`, the only
consumer of that channel, which the BLS sigverifier writes into
(`core/src/tvu.rs:338`, `votor/src/votor.rs:151`). That one is survivable —
both producers use `try_send` and handle `Disconnected` with a warning
(`bls-sigverify/src/utils.rs:43-64`) — so it would have cost log noise rather
than a hang.

## Why item 3 was rejected

The note says to turn off Votor networking, drop the BLS verifier and
`BLSVotingService`, and "rely on footer certificates". The premise about the
data path is right; the conclusion is not.

**Footer certificates do not go through the BLS sigverifier.** On replay,
`runtime/src/block_component_processor.rs:626` calls
`ValidatedBlockFinalizationCert::try_from_footer`, which verifies the BLS
aggregate *inline on the replay thread* against the bank's epoch stakes
(`runtime/src/validated_block_finalization.rs:88-170`). Replay then sends the
already-validated certificates straight to the consensus pool over
`footer_certs_sender` (`core/src/replay_stage.rs:284`, channel created at
`core/src/tvu.rs:455`, received at
`votor/src/consensus_pool_service.rs:706`). So a replay-only node really does
learn finality from footers without receiving a single vote.

**But removing the BLS sigverifier shuts the validator down.** The consensus
pool service selects over three channels, one of which is
`consensus_message_receiver` — fed by the BLS sigverifier. On a disconnect
`receive_consensus_msgs` returns `Err("consensus_message_receiver")`
(`consensus_pool_service.rs:648-650`), `main_loop` returns that error, and the
thread holds `ExitOnDrop::new(ctx.validator_exit.clone())`
(`consensus_pool_service.rs:170`) — so the whole validator exits. Worse, a
disconnected crossbeam channel is permanently ready, and `select_biased!` puts
that arm ahead of the footer-cert arm, so it would fire immediately and starve
the very path a follower depends on.

The honest reduced scope would be: keep `Votor` and the BLS sigverifier, keep a
live clone of every sender the consensus pool selects on, and skip only
`BLSVotingService` (purely outbound — vote and standstill transmission,
`votor/src/voting_service.rs:307-313`) and the inbound votor server sockets.
That is a change inside Votor rather than a service you decline to build, and
for an unstaked node the saving is one mostly-idle thread, because staked nodes
push consensus messages only to the staked set
(`votor/src/peer_list_updater.rs`). Not attempted here.

## Why item 5 was rejected as specified

The note's claim is correct: `rayon-global-threads` and
`replay-transactions-threads` default to `num_cpus::get()`, and
`tpu-sigverify-threads`, `tvu-shred-sigverify-threads` and
`tvu-bls-shred-sigverify-threads` to `get_thread_count()`
(`validator/src/cli/thread_args.rs:259-378`). The conclusion does not follow.

* `rayon-global` and `replay-transactions-threads` are both spent on replay,
  which **is** the verification this node exists to do. Shrinking them makes
  the node slower at its only job.
* The TPU pools are not resized; they are never created, because the TPU is
  not built.
* `tvu-receive-threads` and `tvu-retransmit-threads` size *sockets* as well as
  threads and have hard minimums (`DEFAULT_/MINIMUM_NUM_TVU_*_SOCKETS`), so
  they are not free to lower.
* **`tvu-bls-shred-sigverify-threads` must not be pinned to 1 on a follower**,
  which the note's Tier 1 invocation does. That pool verifies certificates
  recovered from the blockstore — see `Blockstore::set_certificate_sender`,
  documented as wiring certificates "to the BLS sigverifier"
  (`ledger/src/blockstore.rs:731-747`). Starving it starves the node's
  understanding of what is final.

So no pool is resized automatically. Instead the node logs the pools that still
matter, which is more useful than a guess baked into a flag.

> This corrected a real defect in the Tier 1 script: it passed
> `--tvu-bls-shred-sigverify-threads 1`, copied from the design note.
> [../config/follower-tier1.sh](../config/follower-tier1.sh) now leaves that
> pool at its default.

## Not verified

The patch has **not been compiled**, because this machine has 0.8 GB of free
disk and an Agave build needs tens of gigabytes. What was checked:

* Every changed file parses and is `rustfmt`-clean — `rustfmt` rejects invalid
  syntax, so a clean run means the file at least parses.
* All four patches apply to a pristine `27e36ed` worktree with `git am`.
* `Validator::tpu` and `Validator::serve_repair_service` have no uses anywhere
  in the workspace other than the two in `join()` that this series changes.
* Every exhaustive `ValidatorConfig` struct literal was found and updated —
  `execute.rs:443` and `local-cluster/src/validator_configs.rs`
  (`safe_clone_config`). Every other literal uses `..default_for_test()`.
* The crate is edition 2024, so moving `node.sockets.serve_repair` into the
  `.then(|| ...)` closure is a disjoint field capture and sound.

What is therefore still unproven: types, borrows and lifetimes. The likely
failure points, in order, are the `Some(Tpu::new_with_client(...))` wrapping
(a long argument list, moved values) and the `serve_repair_service` closure's
captures.

To finish:

```bash
cargo build --bin agave-validator 2>&1 | tail -40
```

```bash
./target/debug/agave-validator --help | grep -A3 -- '--follower'
```

Then start a node with `--follower` and confirm the startup line reports the
skipped services, and that no `solQuicTpu`, `solSigVerify`, `solBanking` or
`solBroadcast` threads exist.

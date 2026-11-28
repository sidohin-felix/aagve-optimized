#!/usr/bin/env bash
#
# Tier 1 follower: config only, no Agave patches.
#
# Runs a non-voting Agave node that verifies mainnet, keeps current account
# state and a pruned blockstore window, stores no transaction history, and
# publishes finalized transfers through the zmq-transfers Geyser plugin.
#
# Flags were checked against anza-xyz/agave master on 28 Nov 2026. Two of them
# differ from the original design note:
#
#   * `--limit-ledger-size` is now `--limit-blockstore-size`. The old name is
#     still accepted as a legacy alias with a different minimum, so use the
#     current one.
#   * With `--no-incremental-snapshots`, Agave *ignores*
#     `--full-snapshot-interval-slots` and reads the full-snapshot interval
#     from `--snapshot-interval-slots` instead. Passing the former logs a
#     warning and has no effect.
#
# Everything below that is marked "tune" is a starting guess to be replaced by
# a measurement, not a recommendation.
set -euo pipefail

LEDGER="${LEDGER:-/mnt/ledger}"
ACCOUNTS="${ACCOUNTS:-/mnt/accounts}"
SNAPSHOTS="${SNAPSHOTS:-/mnt/snapshots}"
IDENTITY="${IDENTITY:-$HOME/validator-keypair.json}"
PLUGIN_CONFIG="${PLUGIN_CONFIG:-/opt/solana/etc/zmq-transfers.json}"
LOG="${LOG:-/mnt/log/agave-validator.log}"

# Replay is the CPU cost that cannot be avoided: it is the verification. Leave
# headroom for the plugin's sender thread and for shred sigverify.
REPLAY_THREADS="${REPLAY_THREADS:-8}"

# One full snapshot, kept so a restart does not need a download. 50_000 slots
# is roughly 5.5 hours at 400 ms.
SNAPSHOT_INTERVAL_SLOTS="${SNAPSHOT_INTERVAL_SLOTS:-50000}"

# Blockstore retention, in shreds. This window is also the re-emit window: to
# republish a transfer, roll back to an older snapshot and replay forward, so
# keep at least as much as the downstream client may need to recover.
BLOCKSTORE_SHREDS="${BLOCKSTORE_SHREDS:-50000000}"

# Known-good staked peers to take gossip from. Restricting gossip cuts work but
# makes the node depend on these identities staying reachable, so an empty list
# means "gossip with everyone".
GOSSIP_PEERS=(
  # "7Np41oeYqPefeNQEHSv1UDhYrehxin3NStELsSKCT4K2"
)

args=(
  --identity "$IDENTITY"
  --ledger "$LEDGER"
  --accounts "$ACCOUNTS"
  --snapshots "$SNAPSHOTS"
  --log "$LOG"

  # Never vote, never produce. --no-voting only clears the vote keypairs; every
  # service is still constructed. Dropping those services is Tier 2.
  --no-voting

  # Bind RPC to loopback and expose nothing publicly. The plugin, not RPC, is
  # the interface.
  --private-rpc
  --rpc-bind-address 127.0.0.1
  --rpc-port 8899

  # The transfer stream.
  --geyser-plugin-config "$PLUGIN_CONFIG"

  # Accounts index on disk above this threshold instead of entirely in RAM
  # (the default is `unlimited`, meaning all of it in memory). Permitted values
  # are an enumerated set: minimal, 25GB, 50GB, 100GB, 200GB, 400GB, 800GB.
  --accounts-index-limit 25GB

  # Write cache before flushing more aggressively. Default is 15GB; tune.
  --accounts-db-write-cache-limit 4GB

  # One full snapshot, no incrementals. With incrementals off, this is the
  # *full* snapshot interval.
  --no-incremental-snapshots
  --snapshot-interval-slots "$SNAPSHOT_INTERVAL_SLOTS"
  --maximum-full-snapshots-to-retain 1

  # Prune the blockstore to a fixed window.
  --limit-blockstore-size "$BLOCKSTORE_SHREDS"

  # Cap program log capture. The plugin does not read logs, and uncapped logs
  # are pure cost.
  --log-messages-bytes-limit 1024

  # Thread pools default to every core. A follower does not need the TPU path
  # at all and cannot be given zero threads without the Tier 2 patch, so give
  # the TPU the minimum.
  --replay-transactions-threads "$REPLAY_THREADS"
  --tpu-sigverify-threads 1

  # NOT set to 1, despite the design note suggesting it. This pool verifies the
  # certificates recovered from the blockstore — Blockstore::set_certificate_sender
  # is documented as wiring them "to the BLS sigverifier" — which is how a
  # non-voting node learns what is final. Starving it starves finality. Left at
  # the default; see docs/tier2-follower-notes.md.
  # --tvu-bls-shred-sigverify-threads <leave default>

  # Not set, deliberately:
  #   --enable-rpc-transaction-history  (this is the whole point: no history)
  #   --enable-bigtable-ledger-upload
  #   --enable-extended-tx-metadata-storage
  #   --restricted-repair-only-mode     (calls remove_tvu(), so the node gets
  #                                      no Turbine shreds and must repair
  #                                      every block — far more expensive)
)

for peer in "${GOSSIP_PEERS[@]}"; do
  args+=(--gossip-validator "$peer")
done

exec agave-validator "${args[@]}"

# Solana follower node: ZMQ transfer stream

A Geyser plugin for [Agave](https://github.com/anza-xyz/agave) that publishes
finalized SOL, SPL Token and Token-2022 transfers on a ZMQ `PUB` socket and
stores none of them, plus the Tier 1 validator configuration for running it on
a non-voting follower node.

This is step one of [docs/solana-follower-plan.md](docs/solana-follower-plan.md):
build and test the plugin, then measure on mainnet before deciding whether the
accounts-index rework is worth it.

## What is here

| Path | What it is |
| --- | --- |
| [crates/zmq-transfers](crates/zmq-transfers) | The plugin: a `cdylib` the validator loads in-process |
| [crates/zmq-subscriber](crates/zmq-subscriber) | `zmq-xfer-sub`, a test subscriber that prints the stream as JSON |
| [config/](config) | Example plugin configs and the Tier 1 `agave-validator` invocation |
| [scripts/make_fixtures.py](scripts/make_fixtures.py) | Pulls test fixtures from real mainnet blocks |
| [patches/tier2-follower](patches/tier2-follower) | The Tier 2 `--follower` patch series for Agave |
| [docs/tier2-follower-notes.md](docs/tier2-follower-notes.md) | What that patch does, and which Tier 2 items turned out to be wrong |
| [crates/colored-index](crates/colored-index) | 8-byte-per-entry colored-pointer index over the in-RAM active set |
| [crates/mdbx-bench](crates/mdbx-bench) | Measures MDBX page structure and write amplification |
| [scripts/measure_account_churn.py](scripts/measure_account_churn.py) | Measures distinct accounts written per slot from mainnet |
| [docs/colored-pointers-mdbx-design.md](docs/colored-pointers-mdbx-design.md) | The MDBX + colored-pointer store design |
| [docs/colored-pointers-measurements.md](docs/colored-pointers-measurements.md) | Measured numbers, and which design claims survived |
| [docs/solana-follower-plan.md](docs/solana-follower-plan.md) | The original design note |

## Building

Requires Rust 1.98.1 (pinned in `rust-toolchain.toml`) — the plugin interface
crate is edition 2024. libzmq is built from vendored C++ sources and linked
statically, so the validator host needs no libzmq package, only the C++ runtime
(`libstdc++` on Linux) that libzmq itself pulls in. Building needs a working
C++ toolchain.

```bash
cargo build --release
```

On macOS, if the build fails with `fatal error: 'string' file not found`, the
Command Line Tools libc++ headers are incomplete. Source the workaround first:

```bash
source scripts/dev-env.sh && cargo build --release
```

The plugin is `target/release/libzmq_transfers.so` on Linux,
`libzmq_transfers.dylib` on macOS. A validator only loads the Linux build;
macOS is for development and tests.

Rebuild the plugin on every Agave upgrade. It is pinned to
`agave-geyser-plugin-interface = "=8.0.0"` and loaded into the validator's own
process, so a mismatched build is undefined behaviour, not a version error.

## Running

```bash
cargo test
```

```bash
LEDGER=/mnt/ledger PLUGIN_CONFIG=/opt/solana/etc/zmq-transfers.json \
  ./config/follower-tier1.sh
```

Then watch the stream:

```bash
./target/release/zmq-xfer-sub --mint EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v
```

## The stream

Each message is three ZMQ frames:

```text
frame 0  topic    "xfer/sol/" | "xfer/spl/<MINT>/" | "slot/"
frame 1  header   32 bytes, fixed little-endian layout
frame 2  payload  msgpack (default) or JSON
```

The mint sits in the topic so a subscriber can let ZMQ do the filtering:
`SUB` with prefix `xfer/spl/EPjFWdd.../` delivers only USDC, at the publisher.

The header is deliberately not part of the payload codec, so a client in any
language can read `seq` and `slot` without a msgpack library:

| offset | size | field |
| --- | --- | --- |
| 0 | 4 | magic, `ZXF1` |
| 4 | 2 | schema version |
| 6 | 2 | flags — `1` slot marker, `2` unconfirmed, `4` messages were dropped before this one |
| 8 | 8 | `seq`, monotonic per publisher, from 1 |
| 16 | 8 | slot |
| 24 | 8 | block time, unix seconds, `i64::MIN` when unknown |

A transaction that moves two mints produces one message per mint, each holding
only that mint's legs; `signature` plus `index` ties them together.

Payloads carry both views of a transfer, because neither is sufficient alone:

* **`legs`** — the net balance change of every account the transaction touched,
  from the balances the runtime itself collected. Authoritative: a swap routed
  through four AMMs still shows up here, CPI or not.
* **`decoded`** — the from/to pair and the operation kind, from the
  instructions. Balances cannot tell a transfer from issuance or a burn, which
  matters for USDC and USDT: Circle and Tether mint and burn constantly, and
  CCTP burns on one chain to mint on another.

Raw amounts are decimal **strings**. An SPL `u64` amount does not survive a
round trip through JSON's double, and some clients read the payload as JSON.

### Delivery

There is none, by design. `PUB` drops at its high-water mark and has no replay
for late joiners, and the queue between the validator callback and the socket is
bounded and also drops. Replay is never blocked for a subscriber's sake.

What a client gets instead is the means to notice:

* `seq` is monotonic, so a gap is visible.
* Every slot ends with a `slot/` marker carrying that slot's `seq` range and
  how many messages were dropped. A client filtering one mint still receives
  every marker, so it can tell "no USDC in this slot" from "I lost it".
* The `AFTER_DROP` flag is set on the first message after any drop.

To recover, refetch the affected accounts over RPC, or replay: the blockstore
window set by `--limit-blockstore-size` is the re-emit window.

### Finalization

Transfers are buffered against the `bank_id` that produced them and published
when that bank is reported `Rooted` — finalized, under Alpenglow — and dropped
when it is reported `Dead`. A subscriber never sees a transaction from an
abandoned fork. Latency is finality plus replay.

Set `publish_unconfirmed` to publish at `Processed` instead. Messages then carry
the `UNCONFIRMED` flag and the client is responsible for rollback.

### Failed transactions

A failed transaction's instructions describe intent, not effect: the runtime
rolled the state back, so its token balances are identical before and after.
Reporting its decoded instructions would announce transfers that never
happened, so for a failure only the balance legs survive — and those are just
the fee. `publish_failed` is off by default.

## Configuration

See [config/zmq-transfers.json](config/zmq-transfers.json). Unknown fields are
rejected at startup: a typo in a flag should stop the node, not silently
publish nothing for a week.

| Field | Default | Notes |
| --- | --- | --- |
| `endpoint` | `tcp://127.0.0.1:5556` | `tcp://`, or `ipc://` for a local consumer |
| `wire_format` | `msgpack` | or `json` for debugging |
| `mints` | `[]` (all) | base58 mints; validated at startup |
| `publish_sol` | `false` | almost every transaction moves lamports |
| `publish_failed` | `false` | fee-only messages |
| `decode_instructions` | `true` | off leaves only balance legs |
| `collect_memos` | `true` | exchange deposit tags |
| `skip_fee_only_sol` | `true` | suppress the payer's leg when the fee is its only change |
| `publish_unconfirmed` | `false` | publish at `Processed` rather than `Rooted` |
| `queue_capacity` | 65536 | callback → sender queue; full means drop |
| `sndhwm` | 100000 | `ZMQ_SNDHWM`; `PUB` drops here |
| `max_pending_banks` | 512 | evict if finalization notifications stop arriving |
| `stats_every_slots` | 0 (off) | log a counter line every N slots |

## Tokens

| Token | Mint | Program | Decimals |
| --- | --- | --- | --- |
| USDC | `EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v` | SPL Token | 6 |
| USDT | `Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB` | SPL Token | 6 |
| Wrapped SOL | `So11111111111111111111111111111111111111112` | SPL Token | 9 |

All verified on mainnet. Note the USDT mint: the design note had
`Es9vMFrzaCERmJfrF4H2FXD4QFKZpXUh7wXbbTGkEyLT`, which is not an account that
exists. None of the three is Token-2022, so there are no transfer fees or hooks
to handle.

## Native SOL, and wrapped SOL

Native SOL is published on `xfer/sol/` when `publish_sol` is set: lamport legs
from the transaction's balance arrays, with System program `Transfer`,
`CreateAccount` and `CreateAccountWithSeed` decoded into from/to pairs. Over
1,586 mainnet transactions those three cover every System instruction that
moves lamports; `TransferWithSeed` and `WithdrawNonceAccount` never appeared,
and the other System instructions present (`AdvanceNonce`, `Allocate`,
`Assign`, and their `WithSeed` forms) move no lamports.

**Wrapped SOL is the case that needs care.** A wSOL token account's token
balance *is* its lamport balance less the rent-exempt reserve, so moving wSOL
moves native SOL at the same time. The same movement therefore appears twice:

```text
xfer/spl/So11111111111111111111111111111111111111112/   token delta +58812426
xfer/sol/                                               lamport delta +58812426
```

Both legs carry `wrapped_sol: true`. **Do not add them** — it is one movement.
Their `delta` is identical; their `pre` and `post` are not, because the native
side includes the rent-exempt reserve and the token side does not.

This matters more than it sounds. Measured over three mainnet blocks, 17% of
accounts whose lamports changed were not named by any System instruction, and
**71% of those were wSOL token accounts** — value moving as a token rather than
as a lamport transfer. Tagging them takes explanation of lamport movement from
83% to 95% of changed accounts.

`SyncNative` is decoded too. It is how a wrap becomes visible: lamports are
sent into a wSOL account with an ordinary System transfer, which leaves the
token balance stale, and `SyncNative` then reconciles it. Without decoding it,
a wrap is a lamport change with no explaining instruction. Because it is valid
only on a native token account, its mint is known to be wrapped SOL even when
the account's net balance over the transaction is zero and so produces no leg.

[config/zmq-transfers-sol.json](config/zmq-transfers-sol.json) is a starting
config for watching SOL and wrapped SOL together.

What this stream does **not** cover for SOL: anything that changes a lamport
balance outside a transaction — epoch staking and voting rewards, and the
leader's per-block fee credit. Those arrive in block metadata rather than on
the transaction hook and are deliberately not published.

## Tests

```bash
cargo test
```

Extractor tests run against real mainnet transactions in
`crates/zmq-transfers/tests/fixtures/`, one per case that breaks a naive
implementation: CPI transfers inside swaps, accounts created or closed within
the transaction, issuance and burns, unchecked transfers that name no mint,
address lookup tables, failed transactions, and all three live message versions
(legacy, v0, v1).

Each fixture declares the mint its case is about, so a fixture named `burn` is
checked as a burn of *that* mint rather than of some other token the same
transaction happened to touch.

To refresh them from current mainnet:

```bash
python3 scripts/make_fixtures.py
```

The wire tests pin the header layout byte for byte and run the publisher and
the `zmq-xfer-sub` binary against each other over a real socket.

## Plugin constraints

The plugin runs inside the validator's process. It must not block and must not
panic:

* The callback does bounded work and pushes to a bounded queue; a separate
  thread encodes and sends with `ZMQ_DONTWAIT`.
* Every fallible path logs and returns `Ok(())` to the validator.
* Poisoned locks are recovered rather than propagated.
* Account notifications are declined — the most expensive hook, and balance
  changes already arrive with the transaction.

## Not done yet

* Measurement on mainnet: RSS, CPU per thread pool, disk I/O, and the
  distinct-writable-accounts-per-slot figure the accounts-store decision turns
  on. Needs a Linux node.
* Compiling the Tier 2 `--follower` patch series in
  [patches/tier2-follower](patches/tier2-follower). It is written against
  Agave `27e36ed` and applies cleanly, but an Agave build needs tens of
  gigabytes of disk and has not been run. Two of the five Tier 2 items are
  implemented; [docs/tier2-follower-notes.md](docs/tier2-follower-notes.md)
  explains why the other three were rejected — one of them would shut the
  validator down.
* Gap recovery beyond `seq` and markers — no request socket, no in-memory ring
  of recent slots.
* Protobuf wire format. The encode step is isolated in
  `publisher::encode_payload`, so adding one is a local change.

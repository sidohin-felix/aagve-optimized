# Answering `getTokenAccountBalance` for USDC and USDT

Written 2026-12-08 on branch `token-account-rpc-eval`, as an estimate. Option A
was taken the same day; what shipped, how a host picks it up, and the addresses
to test with are at the end, under "What landed".

## The verdict

**Small — and most likely a one-flag change, not a feature.** The method is two
point lookups by pubkey and no scan, which is exactly the shape the read seam
already serves in production. Nothing new has to be indexed, parsed, or
listened on.

The work is not implementation. It is removing a prohibition this repo put in
three places on a premise that **is no longer true of the pinned Agave**, and
then deciding how much of the rest of `--full-rpc-api` is acceptable.

Estimate, assuming option A below:

| | |
| --- | --- |
| Code | ~1 line of config, ~1 test assertion to retarget |
| New crates, tables, indexes, servers | **none** |
| Store schema change | **none** — no `SCHEMA_VERSION` bump, no re-bootstrap |
| Memory cost | **zero** |
| Per-call cost | 2 MDBX point reads, ~240 us cold, far less warm |
| Risk | the surface `full_api` also turns on, not the method itself |
| Verification before shipping | one `store-query` run and one `curl` |

## What a client has today

Already served, and this needs saying because it bounds the value of the work:
`getAccountInfo`, `getMultipleAccounts` and `getBalance` are in Agave's
**`rpc_minimal::Minimal`** trait, which `rpc_service.rs` registers
**unconditionally** — no `--full-rpc-api` needed. Verified at the pinned commit
`27e36ed`, `rpc/src/rpc.rs:2315-2337`.

So a bridge gets a USDC or USDT balance today by deriving the associated token
account address client-side, calling `getAccountInfo`, and reading the `u64` at
data offset 64 itself. That is what
`patches/route2-read-seam/0013-rpc-a-node-with-no-TPU-can-still-serve-reads-and-for.patch`
means when its message says a follower serves "a token balance via a
client-derived associated token account".

**So this is a convenience and compatibility change, not a new capability.**
What it buys is that an unmodified SPL client library works against this node
without the caller knowing the token account layout. That is worth having, but
it is not the difference between answerable and unanswerable.

## The data path, verified

`get_token_account_balance` at `rpc/src/rpc.rs:2028` of the pinned commit, in
full:

1. `bank.get_account(pubkey)` — one point load.
2. `is_known_spl_token_id(account.owner())` — an owner equality check on the
   record already loaded. Not an index lookup.
3. `StateWithExtensions::<TokenAccount>::unpack(account.data())` — decodes the
   token account. Token-2022-aware; USDC and USDT are classic SPL Token with no
   extensions, so this is the base 165-byte path.
4. `get_mint_owner_and_additional_data(&bank, mint)` — a **second** point load,
   of the mint account, for `decimals`.
5. `token_amount_to_ui_amount_v3(...)` — arithmetic.
6. `new_response(&bank, balance)` — attaches `context.slot`.

**Two point loads, zero scans.** Both resolve through
`ShadowAccountSource::serve` at tier three of the read path — the same call
`store-query` makes through `StateStore::get_uncached`, and the same one
`getAccountInfo` already makes in production today. There is no code path here
that the node is not already exercising.

Two consequences worth stating:

* **The commitment semantics are already right.** The seam hooks tier three
  deliberately, not `AccountsDb::load`, precisely so that "serving does not
  answer unrooted reads out of rooted state"
  (`patches/route2-read-seam/README.md:135-138`). Unrooted writes are still in
  the bank's own tiers one and two, so a read at `processed` or `confirmed`
  gets the unrooted value and only rooted state falls through to the store.
  This needed no thought because the design already paid for it.
* **The mint read is effectively free.** Every call for a given mint reads the
  same two USDC/USDT mint accounts, so they stay in the RAM tier and in ARC.
  Only the token account itself is a cold read in the general case.

## The actual blocker

`getTokenAccountBalance` lives in **`rpc_accounts::AccountsData`**
(`rpc/src/rpc.rs:2879-2896`), and `rpc_service.rs:698` registers that module
only behind `full_api`:

```rust
io.extend_with(rpc_minimal::MinimalImpl.to_delegate());
if full_api {
    io.extend_with(rpc_bank::BankDataImpl.to_delegate());
    io.extend_with(rpc_accounts::AccountsDataImpl.to_delegate());
    io.extend_with(rpc_full::FullImpl.to_delegate());
}
```

This repo forbids `--full-rpc-api` in three places, all giving the same reason:

* `dist/DEPLOY.md:88` — "The store cannot answer `getProgramAccounts`, so
  advertising a full API would be a promise it cannot keep."
* `dist/state-store.env:107` — "getProgramAccounts STOPS WORKING."
* `crates/follower-config/src/validator.rs:598` — a test that fails if the flag
  returns: "the store cannot back a full RPC API: no indexed
  getProgramAccounts".

**That premise is stale.** At the pinned commit, `getProgramAccounts` does not
exist in Agave's validator RPC at all. Neither does any other scan-shaped
method. Grepping the pinned `rpc/src/rpc.rs` for `getProgramAccounts` and
`getTokenAccountsByOwner` returns **zero** matches, and the full method list
across all four traits contains no `getTokenAccountsByOwner`,
`getTokenAccountsByDelegate`, `getTokenLargestAccounts`, `getLargestAccounts`
or `getSupply`. The `rpc_accounts_scan` module is not registered anywhere in
`rpc_service.rs`.

`rpc_accounts::AccountsData` now holds exactly three methods, none of them a
scan: `getBlockCommitment`, `getTokenAccountBalance`, `getTokenSupply`.

So the thing the prohibition was protecting against has been deleted upstream.
The store's inability to serve an owner-keyed scan is still a real property —
`ColoredIndex` is keyed by pubkey alone, and
`docs/storage-integration-route.md:245` still describes the trade correctly —
but **no RPC method on the pinned Agave asks for one.**

This is worth recording independently of this request: three files and a test
assert a constraint whose justification no longer holds, and the next person to
read them will believe something false about why the flag is off.

## Two ways to do it

### Option A — turn on `--full-rpc-api`

Add the flag to `config.json` / `dist/config.lowmem.json`, and retarget the
test at `validator.rs:598` from "the flag must be absent" to whatever the real
remaining constraint is.

Gets `getTokenAccountBalance` and `getTokenSupply` for free, with no fork
patch. It also registers `rpc_bank::BankData` and `rpc_full::Full`, which is
the whole of the cost. What that exposes on this node:

| also exposed | behaviour here |
| --- | --- |
| `getBlock`, `getBlocks`, `getBlocksWithLimit`, `getTransaction`, `getSignaturesForAddress`, `getBlockTime` | the ledger is pruned and there is no Bigtable, so these answer only inside the retained window and error outside it. `getSignaturesForAddress` is the one with real cost — a blockstore walk on a node whose reads are already latency-bound at queue depth ~1 |
| `simulateTransaction` | executes against the bank; loads resolve through the seam as point reads, but it burns replay CPU on a node with no margin |
| `sendTransaction` | forwarding already works, by patch `0013` |
| `requestAirdrop` | no faucet; errors |
| `getInflationReward`, `getRecentPerformanceSamples`, `getClusterNodes`, `getFeeForMessage`, `getLatestBlockhash`, `getStakeMinimumDelegation`, `getRecentPrioritizationFees` | harmless |
| `rpc_bank` (`getEpochSchedule`, `getSlotLeader(s)`, `getBlockProduction`, inflation, rent exemption) | harmless |

Mitigating: the node is `--private-rpc` and bound to `127.0.0.1:8899`
(`config.json:54-56`), so this is not external attack surface. The risk is
self-inflicted load from a local caller, on a node whose convergence margin is
the known constraint — settles already consume 31% of wall clock during
catch-up (`patches/route2-read-seam/README.md`, patch `0034`).

**Effort: under an hour, most of it rewriting the three stale comments.**

### Option B — register `AccountsData` without `Full`

A small patch to the fork: a config field and a second boolean beside
`full_api`, so `rpc_accounts::AccountsDataImpl` can be registered on its own.
Roughly 20-30 lines in `rpc_service.rs` and `ValidatorConfig`, plus the
`follower-config` plumbing to emit the new flag, plus a patch file in the
series.

Gets the two token methods and nothing else. Costs a new patch to carry across
every Agave rebase, in a series that is already 52 patches deep.

**Effort: half a day.**

### Which

**Option A, unless `getSignaturesForAddress` or `simulateTransaction` reaching
a local caller is actually unacceptable.** The surface it adds is either
harmless, already working, or gated behind a pruned ledger that makes it
useless rather than dangerous, and it is reachable only from localhost. Option
B buys a narrower surface for a permanent maintenance cost on a patch series
whose size is already a stated problem.

## Expected impact

**On memory: none.** No index, no table, no RAM tier change. This is the
property that makes the whole question cheap — it is why the answer differs
from `getTokenAccountsByOwner`, which would need a secondary index on a field
*inside* account data and is a genuinely larger piece of work.

**On the store: nothing.** No new table, no `SCHEMA_VERSION` bump, so no
re-bootstrap. A 190 GB store does not have to be rebuilt.

**Per call:** two point reads. The measured cold single-threaded read on this
pool is **118 us** (`docs/the-reads-are-serial-and-the-records-are-too-big.md`),
so ~240 us cold worst case, and substantially less once the mint is warm —
which it will be after the first call. RPC threads read in parallel, and the
same measurements show per-read latency *improving* to 97 us at eight threads,
so concurrent callers are not a new serialisation point.

**On the node's margin:** negligible for the token methods themselves. The
honest risk is the rest of `full_api`, quantified above.

**On what clients must know:** this is the real deliverable. A caller stops
needing to derive the ATA and decode offset 64, and an off-the-shelf SPL client
works unmodified. `client-instructions/zmq-stream-for-a-bridge.md` currently
documents only the ZMQ stream and would want a short section on the read path.

## Does it answer like a normal node?

Yes, and in the state the nodes run today, identically — because the store is
not on the read path at all.

`prod-install/defaults.env:186` sets `SOL_SEAM_STATE:=0`, "off, stock follower,
store not opened", and `dist/state-store.env` has both
`AGAVE_STATE_STORE_SERVE=1` (line 79) and `AGAVE_STATE_STORE_AUTHORITATIVE=1`
(line 126) commented out. **In seam state 0 or 1 the method is executed by
unmodified upstream Agave against the accounts index and the append-vecs.**
Nothing of this project is in the path.

In states 2 and 3 the two loads resolve through tier three instead of the
index. The method itself is still unpatched upstream code — the same
`StateWithExtensions` unpack, the same `UiTokenAmount` shape, the same
`"Invalid param: not a Token account"` error strings — so the *response* is
identical in every seam state. What changes is only where the bytes came from.

**Commitment is not a problem, which is worth stating because it looks like
one.** All three levels resolve on a follower:

* `confirmed` → the optimistically confirmed bank, fed by
  `bank_notification_sender`, which `core/src/validator.rs:1609` of the pinned
  commit passes into `Tvu::new`. Patch `0003` skips the TPU and
  `ServeRepairService` and keeps the TVU, so the feed survives. There is no
  `ClusterInfoVoteListener` left in `validator.rs` for follower mode to have
  broken.
* `processed` → the heaviest slot from the block commitment cache, from replay.
* `finalized` → the root.

And because the seam hooks tier three rather than `AccountsDb::load`, an
unrooted read still comes from the bank's own tiers one and two rather than
being answered out of rooted state.

### The two ways it is not a normal node

**Staleness — accepted, not a defect.** The node lags, and account reads are
not health-gated: only `getHealth` itself (`rpc/src/rpc.rs:2478`) and
`sendTransaction`'s preflight (`:3360`) consult `RpcHealth`. So a follower
thousands of slots behind answers with a stale `context.slot` and never reports
`NodeUnhealthy { Behind }`, and it answers nothing at all for the ~10 minutes a
gap-watchdog restart takes.

**Verdict, 2026-12-08: this is fine and needs no work.** No node can guarantee
freshness, a public RPC node included; reading `context.slot` and deciding
whether it is fresh enough is the same thing a caller must do anywhere. Recorded
so it is not raised again as though it were a flaw peculiar to this node.

**A store gap in state 3 — a correctness issue, and a different category.** A
read miss returns `None`, which the method reports as
`"could not find account"`: a plausible-looking wrong answer for an account
that exists, indistinguishable from a closed account. Lost *writes* fail
loudly; a lost *read* does not. The accounts lattice hash is the oracle that
rules this out, and per `docs/storage-integration-route.md` the safe ordering
begins with "`diverged=0` sustained" — which has not been run. This is the only
behavioural risk here that staleness does not cover, and it does not exist in
states 0, 1 or 2.

## What to verify before believing any of this

All of it is read from source and from this repo's own measurements. None of it
had been run when this was written. Step 1 is now half done — see "What landed"
below — and the rest still stands.

1. **The method answers at all.** Enable the flag on one host, then
   `curl` `getTokenAccountBalance` for a known USDC ATA and compare against a
   public RPC at the same slot.
2. **Both accounts are in the store — seam states 2 and 3 only.** In state 0
   or 1 the store is not read and there is nothing here to check. In 2 or 3,
   run `store-query` for the token account *and* the USDC and USDT mints. A
   `MISS` on the mint is the failure mode that would make the method error
   while `getAccountInfo` still worked, and it is the one thing here that the
   existing production path does not already prove.
3. **The pinned commit is what is deployed.** Everything above is read at
   `27e36ed`. Confirm the deployed fork has not drifted, since the whole
   estimate rests on the scan methods being absent upstream.
4. **`getSignaturesForAddress` under load**, if option A is taken, against the
   gap watchdog. This is the only added surface with a plausible path to
   costing slots.


## What landed — 2026-12-08

Option A, as a config change and nothing else.

`--full-rpc-api` went into the existing `extra_args` array of `config.json`,
`dist/config.blockchain3.json`, `dist/config.deploy.json` and the config
heredoc in `prod-install/install.sh` (commit `f721cdb`). The nine stale
justifications claiming the flag breaks `getProgramAccounts` were corrected
first (`dbccd20`), and `dist/DEPLOYED.blockchain3.txt` records the change
against the deployed set (`eb29340`). No crate was touched. Nothing was
rebuilt.

Both hosts were edited the same day, and `follower-args` confirms the flag
reaches the generated argv on each. Neither had restarted at the time of
writing, so neither served the method yet.

### How a host picks it up

`follower-up` reads `config.json` at every start and `extra_args` is appended
verbatim, so the entire pickup is the next restart — which the gap watchdog
performs on its own through `restart-when-coherent`. To take it deliberately:

```
sudo /data/solana/bin/restart-when-coherent
```

Never a bare `systemctl restart`: that can land in the window where ABS is
still writing the bank and turn a ten-minute restart into an eighty-minute
rebuild. See `prod-install/README.md`.

Before that restart the node answers

```
{"jsonrpc":"2.0","error":{"code":-32601,"message":"Method not found"},"id":1}
```

which is the correct before-state and not a fault — the running validator was
launched with the previous argv and nothing rereads the config while it is up.
The full diagnosis is two counts: `follower-args` returning `1` while

```
tr '\0' '\n' < /proc/$(pgrep -x agave-validator | head -1)/cmdline \
  | grep -c -- --full-rpc-api
```

returns `0` means staged but not live. It is also the cheap half of a
before/after check, so it is worth running deliberately rather than waiting to
stumble into it.

### Addresses to test with

Real mainnet accounts, taken from `crates/zmq-transfers/tests/fixtures/` — the
fixture amounts are zeroed but the addresses are genuine — and confirmed live on
2026-12-08 against a public RPC. All are classic SPL Token
(`TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA`), `state=initialized`, 6
decimals: the base 165-byte unpack path, no Token-2022 extensions.

| mint | token account | amount, slot ~478,947,6xx |
| --- | --- | --- |
| USDC | `8jHJTVyancoXk74EdcVQuinbQjKp9XxAAuBxsVPicHCs` | 1766264.037222 |
| USDC | `1p1xy3szSNA5j2J6Xe76jGu51r43uBpjYnWHt24ouNK` | 95867.941 |
| USDT | `5S3MKEvvnmk3gP5donCrVAF7PMpVjPC7vUceEGYuHiPf` | 15364.018428 |
| USDT | `9zbWxryz7SYHdohUnVhTYtUe6ipK5cfbUTQF1DHtxyiS` | 10242.678952 |

These are live accounts and the amounts move, so the table is a starting point,
not an expected value. Query the node and a public RPC back to back and compare
`context.slot` as well; a difference the node's own ZMQ transfer stream accounts
for is the accepted staleness above, not a discrepancy.

Two error paths worth exercising, both inside the same function:

* `EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v`, the USDC **mint** →
  `"Invalid param: not a Token account"`. It is owned by the token program but
  unpacks as a `Mint`, so it reaches the second branch rather than the first.
* `AYbig1BvkYZbc227X2Qt2dJU78hXdXre5j31YENwJdmy`, a real USDC account holding
  `0` → must return `0`, **not** an error. A zero token balance is still a
  live, rent-funded account, which makes this the exact case a store gap in
  state 3 would wrongly turn into `"could not find account"`.

Mints, for the record: USDC `EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v`,
USDT `Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB` — the corrected USDT mint
per this repo's own README correction, not the one in the original plan note.

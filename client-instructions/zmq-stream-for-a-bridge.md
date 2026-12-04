# Watching transfers on the ZMQ stream, for a bridge

How to consume the `zmq-transfers` stream correctly when the consumer is a
bridge — that is, when missing a transfer loses money and inventing one loses
more.

Written against `SCHEMA_VERSION = 1`. Everything here is from
`crates/zmq-transfers/src/{event,publisher,lib,extract}.rs`; where the code and
a doc comment disagree, this follows the code and says so.

---

## 1. What this stream is, and what it is not

It is a `ZMQ_PUB` socket. That means, and you must design for all of it:

- **Fire and forget.** There is no acknowledgement and no retransmission.
- **No late-joiner replay.** Connect after a transfer and it is gone. There is
  no "from sequence N" request.
- **Lossy by design, at two independent points.** The validator's
  transaction-status channel is unbounded, so a slow plugin would grow the
  node's memory until it died rather than slowing replay. The plugin therefore
  uses a *bounded* queue and drops on overflow, and the PUB socket drops again
  at its own high-water mark.

So the stream is a fast path, not a ledger. **A bridge must have a second,
authoritative source** — RPC `getBlock` against the same node, or any archival
source — and must treat this stream as a trigger that tells it which slots to
go and confirm. Everything below is about knowing *exactly* which slots you can
trust and which you must backfill.

The contract the stream gives you in exchange is that **it always tells you when
it has lost something.** It never lies by omission. Sections 5 and 6 are how you
collect that.

---

## 2. Connecting

Defaults from `config.json`'s `plugin` section:

| | |
| --- | --- |
| endpoint | `tcp://127.0.0.1:5556` |
| wire format | `msgpack` (or `json`) |
| socket type | `ZMQ_SUB` |

Subscribe with a **prefix** filter on frame 0.

| topic | carries |
| --- | --- |
| `xfer/sol/` | native SOL movements |
| `xfer/spl/<MINT>/` | one mint's token movements, e.g. `xfer/spl/EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v/` |
| `slot/` | end-of-slot markers |
| `""` (empty) | everything |

> **Subscribe to the empty prefix unless you have a strong reason not to.**
> `seq` is assigned per *publisher*, not per topic, so with any topic filter the
> numbers you see legitimately skip and `seq`-gap detection becomes
> meaningless. The code says so itself, in `SubscriberConfig::tracks_seq`. If
> you only care about USDC, filter in your own process, not in the socket.

Raise `ZMQ_RCVHWM` well above the default 1000 and read in a tight loop that
does nothing but enqueue to your own buffer. A subscriber slow enough to hit
its receive HWM drops messages, and those drops are **invisible to the
publisher** — no `AFTER_DROP` flag, no marker count. They look exactly like a
`seq` gap with nothing to explain it, which is section 5's "unexplained gap"
case.

---

## 3. Wire shape

Every message is a **three-frame** ZMQ multipart message. A message with any
other frame count is not ours; drop it and count it.

```
frame 0   topic     ASCII, always ends in '/'
frame 1   header    exactly 32 bytes, fixed binary, little-endian
frame 2   payload   msgpack or JSON
```

The header is deliberately *not* part of the codec, so you can detect gaps and
slot boundaries without decoding the payload at all — useful if you want a
cheap fast path.

### Header, 32 bytes, all little-endian

| offset | size | field | notes |
| --- | --- | --- | --- |
| 0 | 4 | magic | ASCII `ZXF1`. **Reject anything else.** |
| 4 | 2 | `schema_version` | `u16`. Currently 1. |
| 6 | 2 | `flags` | `u16`, see below |
| 8 | 8 | `seq` | `u64`, monotonic per publisher, first message is 1 |
| 16 | 8 | `slot` | `u64` |
| 24 | 8 | `block_time` | `i64` unix seconds; **`i64::MIN` (`-9223372036854775808`) means unknown** |

```python
import struct
MAGIC = b"ZXF1"
BLOCK_TIME_NONE = -(2**63)

def parse_header(buf: bytes):
    if len(buf) != 32 or buf[:4] != MAGIC:
        raise ValueError("not a ZXF1 header")
    ver, flags, seq, slot, bt = struct.unpack_from("<HHQQq", buf, 4)
    return {
        "schema_version": ver,
        "flags": flags,
        "seq": seq,
        "slot": slot,
        "block_time": None if bt == BLOCK_TIME_NONE else bt,
    }
```

### Flags

| bit | value | meaning |
| --- | --- | --- |
| 0 | `0x1` | `SLOT_MARKER` — payload is a `SlotMarker`, not a `TxTransfers` |
| 1 | `0x2` | `UNCONFIRMED` — published before finalization; **this slot may still be abandoned** |
| 2 | `0x4` | `AFTER_DROP` — the publisher dropped at least one message before this one |

**Check `schema_version` before trusting the payload.** A version you do not
know means the payload layout changed in a way you are required to notice.
Halt and alert; do not guess.

### Payload

`msgpack` is encoded with `to_vec_named`, so it is a **map with field-name
keys** — not a positional array. The same field names appear in JSON. Your
decoder should ignore unknown fields (forward compatibility) but must not
silently default away fields it expected.

---

## 4. The payloads

### `TxTransfers` — one transaction, on one topic

A transaction that moves two mints produces **two messages**, one per topic,
each carrying only that mint's legs and ops. `signature` + `index` identifies
the transaction across topics; use it to join them.

| field | type | notes |
| --- | --- | --- |
| `signature` | string | base58 |
| `slot` | u64 | same as the header's |
| `index` | u64 | transaction index within the block |
| `success` | bool | **check this** |
| `err` | string? | `Debug` of the `TransactionError`, only when failed |
| `fee` | u64 | lamports |
| `fee_payer` | string | |
| `mint` | string? | absent on `xfer/sol/`, present on a token topic |
| `legs` | `Leg[]` | balance deltas |
| `decoded` | `DecodedOp[]` | from/to pairs, empty if `decode_instructions: false` |
| `memos` | string[] | SPL Memo contents — **exchanges use these as deposit tags** |

### `Leg` — a balance change on one account

| field | type | notes |
| --- | --- | --- |
| `account` | string | token account, or the system account for SOL |
| `owner` | string? | the wallet behind a token account |
| `mint` | string? | **`None`/absent means native SOL** |
| `program` | string? | owning token program; absent for SOL |
| `pre`, `post`, `delta` | **string** | raw integer amounts as decimal strings; `delta` is signed |
| `decimals` | u8 | |
| `created` | bool | account did not exist before; `pre` is a synthetic zero |
| `closed` | bool | mirror case |
| `wrapped_sol` | bool | **see the trap in section 7** |

> **Amounts are strings on purpose.** An SPL `u64` amount does not survive a
> round trip through a JSON double, and some clients read this payload as JSON.
> Parse them as big integers or decimals. Do **not** parse them as floats, and
> do not let a JSON library coerce them for you.

### `DecodedOp` — what the balance deltas cannot tell you

Balance legs say an amount moved. They cannot say *why*, and for a bridge the
difference is everything:

| field | notes |
| --- | --- |
| `kind` | `OpKind`, see below |
| `program` | |
| `mint`, `from`, `from_owner`, `to`, `to_owner` | |
| `authority` | signer or delegate that authorized it |
| `amount` | decimal **string**, when the instruction carries one |
| `decimals` | |
| `ix_path` | `[i]` for outer instruction *i*; `[i, n]` for its *n*-th inner instruction |
| `stack_height` | 1 is top level, when the validator recorded it |

`OpKind` values: `transfer`, `transfer_checked`, `mint_to`,
`mint_to_checked`, `burn`, `burn_checked`, `close_account`, `sync_native`,
`initialize_account`, `freeze_account`, `thaw_account`, `approve`,
`approve_checked`, `revoke`, `set_authority`, `system_transfer`,
`system_create_account`.

### `SlotMarker` — published once per slot, after that slot's transactions

On `slot/`, with `SLOT_MARKER` set. **This is the backbone of gap detection.**
A subscriber filtering a single mint still sees every marker, so it can tell
"no USDC in slot N" from "I lost the message".

| field | type | meaning |
| --- | --- | --- |
| `slot` | u64 | |
| `block_time` | i64? | |
| `published` | u64 | transaction messages **queued** for this slot, across topics |
| `skipped` | u64 | transactions buffered for this slot that carried no matching transfer — **not loss** |
| `dropped` | u64 | messages the publisher **dropped** for this slot. Non-zero means your view of this slot is incomplete |
| `seq_first` | u64 | advisory, see the warning below |
| `seq_last` | u64 | advisory, see the warning below |

> **`seq_first` / `seq_last` are advisory, not authoritative.** They are
> computed on the plugin thread as `sent_counter + 1 .. sent_counter +
> published`, where `sent_counter` is advanced asynchronously by the *sender*
> thread, and where the header's `seq` counts every message pulled off the
> queue **including ones that were then dropped**. So the two drift apart as
> soon as anything is dropped, and are approximate even when nothing is.
>
> When `published == 0` the arithmetic yields `seq_last == seq_first - 1` — an
> inverted, empty range. Treat `seq_last < seq_first` as "nothing published for
> this slot". (The field's own doc comment says it equals
> `(marker_seq, marker_seq)` in that case; the code does not do that. Follow
> the code.)
>
> Use `published` and the header `seq` chain for your accounting. Use
> `seq_first`/`seq_last` only as a cross-check you are willing to see fail.

---

## 5. Detecting a gap

Four independent signals. Use all of them; they catch different losses.

### 5.1 `seq` continuity — the primary signal

`seq` starts at 1 and increments by exactly 1 for every message the sender
thread takes off the queue. Keep `expected = last_seq + 1`.

- `seq == expected` → fine.
- `seq > expected` → **you missed `seq - expected` messages.**
- `seq < expected` → **the publisher restarted** (see 5.4), not a duplicate.

Note the consequence of *where* `seq` is incremented: it is bumped **before**
encoding and sending, so a message dropped at the publisher consumes its `seq`
and never reaches the wire. That is what makes the next signal diagnostic.

### 5.2 `AFTER_DROP` — was it their fault or yours?

Set on the next message **successfully sent** after anything was dropped, and
cleared on that send. Combined with 5.1 this tells you where the loss happened:

| | meaning |
| --- | --- |
| `seq` gap **and** next message has `AFTER_DROP` | the **publisher** dropped it: its bounded queue was full, the socket was at SNDHWM, or encoding failed. Nothing was ever on the wire. |
| `seq` gap and **no** `AFTER_DROP` anywhere | the message was on the wire and **you** lost it — your `ZMQ_RCVHWM`, your slow loop, or the network. Fix your consumer. |

Both mean backfill. The distinction tells you what to fix so it stops.

### 5.3 Per-slot reconciliation — the strongest check

For each slot, count the `TxTransfers` messages you actually received whose
header `slot` matches, across every topic. Then on that slot's marker:

```
received == marker.published   and   marker.dropped == 0     →  slot is complete
received <  marker.published                                 →  you lost (published - received)
marker.dropped > 0                                           →  publisher lost that many
```

`marker.skipped` is **not** loss. Those are transactions that were buffered and
carried no transfer matching your mint filter — a slot with 3000 transactions
and no USDC reports `published: 0, skipped: 3000`, and that is a complete,
correct observation of "no USDC here".

This check is stronger than `seq` alone because it is per slot, so it tells you
exactly which slots to backfill rather than just that something went missing
somewhere.

Note `published` counts messages **queued**, and a message can still be dropped
by the socket afterwards. So `received < published` with `dropped == 0` is
possible and real — it means a socket-level drop that the marker for that slot
could not know about. `AFTER_DROP` is your corroboration.

### 5.4 Publisher restart

`seq` resets to 0 and the first message after a restart is 1. A large backwards
jump is a restart, not corruption and not a replay. On detecting it:

1. Do not treat the backwards jump as a gap of `2^64 - n`.
2. Reset your `expected` to `seq + 1`.
3. **Treat every slot between your last confirmed slot and the first slot you
   now see as unverified** and backfill it. The plugin loads during validator
   startup, after the snapshot is loaded, so a restart means a silent window
   whose length you cannot infer from the stream.

### 5.5 A minimal state machine

```python
import zmq, msgpack

SLOT_MARKER, UNCONFIRMED, AFTER_DROP = 0x1, 0x2, 0x4

ctx = zmq.Context()
s = ctx.socket(zmq.SUB)
s.setsockopt(zmq.RCVHWM, 1_000_000)      # do not be the reason you lose data
s.setsockopt(zmq.SUBSCRIBE, b"")         # empty prefix: seq stays meaningful
s.connect("tcp://127.0.0.1:5556")

expected = None
seen = {}            # slot -> count of tx messages received
need_backfill = set()

while True:
    parts = s.recv_multipart()
    if len(parts) != 3:
        continue                                  # not ours
    topic, raw, payload = parts
    h = parse_header(raw)                         # from section 3
    if h["schema_version"] != 1:
        raise SystemExit(f"unknown schema {h['schema_version']}; refusing to guess")

    seq = h["seq"]
    if expected is None:
        expected = seq                            # first message; nothing before it is knowable
    elif seq < expected:
        # publisher restarted: a silent window of unknown length preceded this
        need_backfill.add(("restart_before", h["slot"]))
        seen.clear()
        expected = seq
    elif seq > expected:
        need_backfill.add(("seq_gap", h["slot"], expected, seq - 1))
    expected = seq + 1

    if h["flags"] & AFTER_DROP:
        need_backfill.add(("publisher_dropped_before", h["slot"]))

    body = msgpack.unpackb(payload, raw=False)

    if h["flags"] & SLOT_MARKER:
        slot = body["slot"]
        got = seen.pop(slot, 0)
        if body["dropped"] or got < body["published"]:
            need_backfill.add(("incomplete_slot", slot, got, body["published"], body["dropped"]))
        else:
            commit_slot(slot)                     # your code: slot is complete
    else:
        if h["flags"] & UNCONFIRMED:
            continue                              # not final; see section 6
        seen[h["slot"]] = seen.get(h["slot"], 0) + 1
        handle(topic.decode(), body)              # your code
```

Two things this skeleton gets right that are easy to get wrong: it keys
`seen` on the **header** slot (not the payload's, though they agree) so the
marker's bookkeeping lines up, and it sets `expected` from the *first* message
rather than assuming 1 — you almost never connect before the publisher starts.

---

## 6. Finality: when is a transfer safe to act on?

| | |
| --- | --- |
| `UNCONFIRMED` set | the slot was flushed at `SlotStatus::Processed`. **It may still be abandoned.** Never credit a bridge deposit from one of these. |
| `UNCONFIRMED` clear | the slot was flushed at `SlotStatus::Rooted`. Under Alpenglow a rooted slot is a **finalized** one, carried by the block footer's finalization certificate. |

With the default `publish_unconfirmed: false`, nothing is published until the
slot roots, so every message you see is final and the flag never appears. That
is the right setting for a bridge. If you turn it on for latency, you take on
reorg handling yourself: a `Dead` bank's buffer is discarded without
publishing, so you get **no retraction message** for an abandoned slot — you
would have to notice its absence.

---

## 7. Correctness traps

These are the ones that silently produce wrong numbers rather than errors.

**Wrapped SOL is reported twice. Do not add the two.** A wSOL token account's
token balance is its lamport balance less the rent-exempt reserve, so a wSOL
transfer moves native lamports too. You get a token leg on
`xfer/spl/So111.../` and a native leg on `xfer/sol/` with the **same `delta`
for the same account**. The token leg carries `wrapped_sol: true`. Pick one
side and ignore the other. Their `pre`/`post` genuinely differ — the native
side includes the rent reserve, the token side does not — so do not use those
to reconcile either.

**A balance delta is not a transfer.** For USDC and USDT especially: Circle and
Tether mint and burn constantly, and CCTP burns on one chain to mint on
another. A `+1,000,000` delta from `mint_to` is **issuance, not an incoming
transfer**, and crediting it is how a bridge mints value from nothing. Read
`decoded[].kind` and act only on the kinds you mean. If `decoded` is empty
because `decode_instructions` is off, you cannot make this distinction at all —
turn it on.

**Check `success`.** A failed transaction still charges the fee, so it still
produces SOL movement. `success: false` carries `err`.

**Fee-only SOL legs are filtered out by default.** `skip_fee_only_sol: true`
drops native legs whose only change is the fee the payer paid. Real transfers
are unaffected. If you set it to `false` to see everything, expect one leg per
transaction and mostly noise.

**One transaction, several messages.** Join on `signature` + `index`. Do not
assume a transaction arrives on one topic only, and do not assume the messages
for one transaction are adjacent in `seq`.

**`created` means `pre` is a synthetic zero,** not that the account had a zero
balance. Same for `closed` in reverse.

**Memos are user-supplied.** Exchanges use them as deposit tags, which makes
them attacker-supplied input to your routing logic. Validate and bound them;
do not interpolate them anywhere.

**`block_time` can be absent** (`i64::MIN` in the header, omitted in the
payload). Do not key anything on it. `slot` is always present and is the
ordering you want.

**Nothing arrives until the node is replaying.** The plugin loads during
validator startup, which happens after the snapshot is downloaded and loaded.
During a bootstrap the socket is silent and healthy. Do not use "no messages"
as a health signal — use the `slot/` markers, which arrive even for slots with
nothing in them.

---

## 8. Operational checklist

- [ ] Subscribe to the empty prefix; filter mints in your own process.
- [ ] `ZMQ_RCVHWM` raised; receive loop does nothing but enqueue.
- [ ] Reject frames that are not 3 parts, or whose magic is not `ZXF1`.
- [ ] Halt on an unknown `schema_version` rather than guessing.
- [ ] Track `seq`; handle gap, and handle the backwards jump as a restart.
- [ ] Treat `AFTER_DROP` as a loss notification.
- [ ] Reconcile every slot against its marker's `published` and `dropped`.
- [ ] Never treat `skipped` as loss.
- [ ] Parse all amounts as big integers, never floats.
- [ ] Ignore the `xfer/sol/` side of `wrapped_sol` legs, or the token side — one, not both.
- [ ] Gate on `decoded[].kind`; do not credit `mint_to` / `burn` as transfers.
- [ ] Ignore `UNCONFIRMED` messages, or implement reorg handling knowing there are no retractions.
- [ ] Have a backfill path (RPC `getBlock`) and exercise it — a gap is a matter of when.
- [ ] Alert on the plugin's own counters in the validator log: `sent`,
      `dropped_queue`, `dropped_socket`, `dropped_encode`, `dropped_overflow`,
      `evicted_banks`. Any non-zero drop counter is your warning that the
      bounded queue or SNDHWM needs raising.

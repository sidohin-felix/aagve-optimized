#!/usr/bin/env python3
"""Turn mainnet transactions into extractor test fixtures.

Fetches finalized blocks over JSON-RPC, picks transactions that exercise the
cases the extractor has to get right, and writes one JSON file per case into
``crates/zmq-transfers/tests/fixtures/``.

The fixture layout mirrors ``zmq_transfers::view::TxView``: account keys are
already flattened into the order every index refers to (static message keys,
then loaded writable, then loaded readonly), and instructions are flattened
into outer-then-inner order with ``ix_path`` set, exactly as
``adapter::to_view`` does at runtime. A fixture is therefore what the plugin
would hand the extractor for that transaction.

Settings come from the ``churn`` section of ``config.json`` (``rpc``, ``slot``,
and ``fixture_blocks`` for how many blocks to scan); this script takes no flags.
Pass a config path as the single optional argument.

Usage:
    python3 scripts/make_fixtures.py
    python3 scripts/make_fixtures.py path/to/config.json
"""

import collections
import http.client
import json
import os
import time
import sys
import urllib.error
import urllib.request

USDC = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
USDT = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB"
STABLES = {USDC, USDT}
# Wrapped SOL: native SOL in token form. Its token balance is its lamport
# balance less the rent-exempt reserve, so it is the one mint where the SPL and
# native views of a transfer overlap.
WSOL = "So11111111111111111111111111111111111111112"
# Mints a fixture may be "about". Wrapped SOL is included so the wSOL cases get
# a wSOL focus rather than an incidental token's.
PREFERRED = (USDC, USDT, WSOL)
TOKEN_PROGRAMS = {
    "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
    "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
}
OUT_DIR = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "crates",
    "zmq-transfers",
    "tests",
    "fixtures",
)


def rpc(url, method, params, attempts=4):
    """One JSON-RPC call, retried on transport errors.

    Public RPC endpoints truncate large `getBlock` responses often enough that
    a single attempt regularly fails partway through a multi-megabyte block.
    """
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    last = None
    for attempt in range(attempts):
        req = urllib.request.Request(
            url,
            data=body.encode(),
            headers={"Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, timeout=180) as resp:
                out = json.load(resp)
        except (urllib.error.URLError, http.client.HTTPException, ValueError) as e:
            last = e
            time.sleep(1.5 * (attempt + 1))
            continue
        if "error" in out:
            # A protocol-level error will not improve on retry.
            raise RuntimeError(f"{method}: {out['error']}")
        return out["result"]
    raise RuntimeError(f"{method}: {attempts} attempts failed, last was {last}")


def flatten_keys(tx):
    """Static keys, then loaded writable, then loaded readonly."""
    keys = list(tx["transaction"]["message"]["accountKeys"])
    loaded = tx["meta"].get("loadedAddresses") or {}
    keys += list(loaded.get("writable") or [])
    keys += list(loaded.get("readonly") or [])
    return keys


def flatten_instructions(tx):
    """Outer instructions, each followed by its inner instructions."""
    out = []
    outer = tx["transaction"]["message"]["instructions"]
    inner_groups = tx["meta"].get("innerInstructions") or []
    for i, ix in enumerate(outer):
        out.append(
            {
                "program_id_index": ix["programIdIndex"],
                "accounts": ix["accounts"],
                "data_b58": ix["data"],
                "ix_path": [i],
                "stack_height": 1,
            }
        )
        for group in inner_groups:
            if group["index"] != i:
                continue
            for n, nested in enumerate(group["instructions"]):
                out.append(
                    {
                        "program_id_index": nested["programIdIndex"],
                        "accounts": nested["accounts"],
                        "data_b58": nested["data"],
                        "ix_path": [i, n],
                        "stack_height": nested.get("stackHeight"),
                    }
                )
    return out


def token_balances(entries):
    return [
        {
            "account_index": b["accountIndex"],
            "mint": b["mint"],
            "owner": b.get("owner", ""),
            "program_id": b.get("programId", ""),
            "amount": b["uiTokenAmount"]["amount"],
            "decimals": b["uiTokenAmount"]["decimals"],
        }
        for b in entries
    ]


def to_fixture(tx, slot, index, name, note, focus_mint):
    meta = tx["meta"]
    return {
        "name": name,
        "note": note,
        # The mint this case is about. Tests filter on it, so that a fixture
        # named "burn" is a burn of this mint and not of some other token the
        # same transaction happened to touch.
        "focus_mint": focus_mint,
        "signature": tx["transaction"]["signatures"][0],
        "slot": slot,
        "index": index,
        "version": str(tx.get("version")),
        "err": json.dumps(meta["err"]) if meta.get("err") else None,
        "fee": meta["fee"],
        "account_keys": flatten_keys(tx),
        # Number of keys that came from the message itself. Indices at or past
        # this point were resolved through an address lookup table.
        "static_key_count": len(tx["transaction"]["message"]["accountKeys"]),
        "pre_balances": meta["preBalances"],
        "post_balances": meta["postBalances"],
        "pre_token_balances": token_balances(meta.get("preTokenBalances") or []),
        "post_token_balances": token_balances(meta.get("postTokenBalances") or []),
        "instructions": flatten_instructions(tx),
    }


def mints_of(tx):
    out = set()
    for key in ("preTokenBalances", "postTokenBalances"):
        for b in tx["meta"].get(key) or []:
            out.add(b["mint"])
    return out


def indexed(entries):
    """{(account_index, mint): raw_amount}"""
    return {
        (b["accountIndex"], b["mint"]): int(b["uiTokenAmount"]["amount"])
        for b in entries or []
    }


def mint_at(tx, index):
    """The mint of the token account at this transaction account index."""
    for key in ("preTokenBalances", "postTokenBalances"):
        for b in tx["meta"].get(key) or []:
            if b["accountIndex"] == index:
                return b["mint"]
    return None


def classify(tx):
    """Properties of this transaction, each mapped to the mints it holds for.

    Keyed by mint so a case can be required to be *about* a stablecoin rather
    than merely to occur in a transaction that happens to touch one. Early
    versions of this script matched on the transaction as a whole, and happily
    produced a "USDC burn" fixture whose burn was of an unrelated token.

    The empty string is used for properties that are not about one mint.
    """
    meta = tx["meta"]
    props = collections.defaultdict(set)
    pre, post = indexed(meta.get("preTokenBalances")), indexed(
        meta.get("postTokenBalances")
    )
    changed = {
        k: (pre.get(k, 0), post.get(k, 0))
        for k in set(pre) | set(post)
        if pre.get(k, 0) != post.get(k, 0)
    }
    keys = flatten_keys(tx)
    static = len(tx["transaction"]["message"]["accountKeys"])

    if meta.get("err"):
        props["failed"].add("")
    else:
        props["ok"].add("")
    if tx.get("version") == "legacy":
        props["legacy_message"].add("")
    if tx.get("version") == 1:
        props["v1_message"].add("")

    # Lamport changes, so a wSOL case can require that the native side moved
    # too rather than only the token side.
    lamports_changed = set()
    pre_lam = meta.get("preBalances") or []
    post_lam = meta.get("postBalances") or []
    for i in range(min(len(pre_lam), len(post_lam), len(keys))):
        if pre_lam[i] != post_lam[i]:
            lamports_changed.add(i)

    for (index, mint), (before, after) in changed.items():
        props["moved"].add(mint)
        if mint == WSOL and index in lamports_changed:
            # The token leg and the native leg both moved: the overlap case.
            props["wsol_dual_leg"].add(mint)
        # Only counts as created/closed if the balance actually moved, so the
        # extractor has a leg to report.
        if (index, mint) not in pre:
            props["created_account"].add(mint)
        if (index, mint) not in post and before > 0:
            props["closed_account"].add(mint)
        if index >= static:
            props["lookup_tables"].add(mint)

    if len({m for m in props["moved"]}) >= 2:
        for mint in props["moved"]:
            props["multi_mint"].add(mint)

    # Instruction-level properties, attributed to the mint each one acts on.
    for ix in flatten_instructions(tx):
        if ix["program_id_index"] >= len(keys):
            continue
        if keys[ix["program_id_index"]] not in TOKEN_PROGRAMS:
            continue
        data = b58decode(ix["data_b58"])
        if not data:
            continue
        tag = data[0]
        accounts = ix["accounts"]

        def account_mint(position):
            if position >= len(accounts):
                return None
            return mint_at(tx, accounts[position])

        def named_mint(position):
            """The mint the instruction names directly, as a key."""
            if position >= len(accounts) or accounts[position] >= len(keys):
                return None
            return keys[accounts[position]]

        mint = None
        prop = None
        if tag in (7, 14):  # MintTo / MintToChecked: [mint, destination, ..]
            prop, mint = "mint_to", named_mint(0)
        elif tag in (8, 15):  # Burn / BurnChecked: [account, mint, ..]
            prop, mint = "burn", named_mint(1)
        elif tag == 12:  # TransferChecked: [source, mint, destination, ..]
            prop, mint = "transfer_checked", named_mint(1)
        elif tag == 3:  # Transfer: [source, destination, ..] — no mint named
            prop, mint = "transfer_unchecked", account_mint(0) or account_mint(1)
        elif tag == 9:  # CloseAccount
            prop, mint = "close_ix", account_mint(0)
        elif tag == 17:  # SyncNative: the wrap step, wSOL only
            prop, mint = "sync_native", account_mint(0)

        if prop and mint:
            props[prop].add(mint)
            if len(ix["ix_path"]) == 2:
                props["cpi"].add(mint)

    return props


# Cases to collect. Each is (fixture name, required properties, note). A
# transaction matches when every required property holds for one single mint
# (or is mint-independent), and that mint becomes the fixture's focus_mint.
WANTED = [
    (
        "simple_transfer",
        {"ok", "moved", "no_cpi"},
        "Plain stablecoin transfer with no CPI: the baseline case.",
    ),
    (
        "cpi_swap",
        {"ok", "moved", "cpi", "multi_mint"},
        "Swap routed through programs that CPI into the token program; the "
        "stablecoin leg must still be found inside the inner instructions.",
    ),
    (
        "lookup_tables",
        {"ok", "moved", "lookup_tables"},
        "A balance change on an account index that reaches past the static "
        "message keys into addresses loaded from a lookup table.",
    ),
    (
        "failed_tx",
        {"failed"},
        "Failed transaction: token balances unchanged, fee still charged, and "
        "its instructions must not be reported as effects.",
    ),
    (
        "account_created",
        {"ok", "created_account"},
        "Token account created inside the transaction: it appears only in "
        "post, so pre is a synthetic zero.",
    ),
    (
        "account_closed",
        {"ok", "closed_account"},
        "Token account drained and closed inside the transaction: it appears "
        "only in pre.",
    ),
    (
        "mint_to",
        {"mint_to", "moved"},
        "Issuance rather than a transfer: supply rises with no counterparty.",
    ),
    (
        "burn",
        {"burn", "moved"},
        "Redemption or a CCTP burn: supply falls with no counterparty.",
    ),
    (
        "transfer_unchecked",
        {"ok", "transfer_unchecked", "moved"},
        "Unchecked Transfer, which names no mint account: the mint can only "
        "come from the balance legs.",
    ),
    (
        "wsol_transfer",
        {"ok", "moved", "wsol_dual_leg"},
        "A wrapped SOL transfer. The token balance and the lamport balance of "
        "the same account both move by the same amount, so the SPL leg and the "
        "native leg are one movement seen twice and must not be summed.",
    ),
    (
        "wsol_sync_native",
        {"ok", "sync_native"},
        "SyncNative: lamports were transferred into a wSOL account and the "
        "token balance is being reconciled with them. This is how a wrap "
        "becomes visible; without decoding it the lamport change has no "
        "explaining instruction.",
    ),
    (
        "v1_message",
        {"ok", "moved", "v1_message"},
        "A version 1 transaction message, live on mainnet since Alpenglow.",
    ),
    (
        "legacy_message",
        {"ok", "moved", "legacy_message"},
        "A legacy transaction message.",
    ),
]

# Properties that hold when another one is absent.
NEGATED = {"no_cpi": "cpi"}


def match_case(props, required):
    """Return the focus mint if every requirement holds for one mint.

    Prefers a stablecoin when several mints satisfy the case, so the common
    fixtures are about USDC or USDT rather than an incidental token.
    """
    mint_specific = set()
    for prop in required:
        if prop in NEGATED:
            continue
        if prop not in props:
            return None
        mint_specific |= {m for m in props[prop] if m}

    candidates = mint_specific or {""}
    for prop in required:
        if prop in NEGATED:
            # Holds for a mint when the negated property does not.
            candidates = {m for m in candidates if m not in props.get(NEGATED[prop], set())}
            continue
        allowed = props[prop]
        if allowed == {""}:
            continue
        candidates = {m for m in candidates if m in allowed}
    if not candidates:
        return None
    for preferred in PREFERRED:
        if preferred in candidates:
            return preferred
    return sorted(candidates)[0]


B58_ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"


def b58decode(s):
    num = 0
    for ch in s:
        idx = B58_ALPHABET.find(ch)
        if idx < 0:
            return b""
        num = num * 58 + idx
    out = num.to_bytes((num.bit_length() + 7) // 8, "big") if num else b""
    pad = len(s) - len(s.lstrip("1"))
    return b"\x00" * pad + out
def load_config(argv):
    """The ``churn`` section of the one config file."""
    explicit = argv[1] if len(argv) > 1 else None
    if explicit in ("-h", "--help"):
        print(__doc__)
        raise SystemExit(0)
    path = explicit or os.environ.get("FOLLOWER_CONFIG") or "config.json"
    try:
        with open(path) as f:
            doc = json.load(f)
    except FileNotFoundError:
        raise SystemExit(f"error: no config at {path!r}; pass one as the first argument")
    except ValueError as e:
        raise SystemExit(f"error: cannot parse {path!r}: {e}")
    churn = doc.get("churn") or {}
    return {
        "rpc": churn.get("rpc", "https://api.mainnet-beta.solana.com"),
        "slot": churn.get("slot"),
        # Fixture hunting wants fewer blocks than a churn measurement.
        "blocks": int(churn.get("fixture_blocks") or 20),
    }


def main():
    cfg = load_config(sys.argv)

    start = cfg["slot"]
    if start is None:
        start = rpc(cfg["rpc"], "getSlot", [{"commitment": "finalized"}]) - 40

    os.makedirs(OUT_DIR, exist_ok=True)
    found = {}
    scanned = 0

    slot = start
    while scanned < cfg["blocks"]:
        try:
            block = rpc(
                cfg["rpc"],
                "getBlock",
                [
                    slot,
                    {
                        "encoding": "json",
                        "transactionDetails": "full",
                        "maxSupportedTransactionVersion": 1,
                        "rewards": False,
                    },
                ],
            )
        except RuntimeError as e:
            print(f"slot {slot}: {e}", file=sys.stderr)
            slot -= 1
            continue
        scanned += 1
        if block is None:
            slot -= 1
            continue

        for index, tx in enumerate(block["transactions"]):
            if not mints_of(tx) & (STABLES | {WSOL}):
                continue
            props = classify(tx)
            for name, required, note in WANTED:
                have = found.get(name)
                # Keep looking after a match whose focus mint is some
                # incidental token, so that e.g. the `burn` fixture is a
                # stablecoin burn (a redemption or a CCTP leg) when one turns
                # up rather than whatever burned first.
                if have is not None and (
                    have["focus_mint"] in PREFERRED or not have["focus_mint"]
                ):
                    continue
                focus = match_case(props, required)
                if focus is None:
                    continue
                if have is not None and focus not in PREFERRED:
                    continue
                found[name] = to_fixture(tx, slot, index, name, note, focus)
                print(
                    f"{name}: slot {slot} index {index} "
                    f"mint={focus or '-'} {tx['transaction']['signatures'][0]}"
                )
        slot -= 1

    for name, fixture in found.items():
        path = os.path.join(OUT_DIR, f"{name}.json")
        with open(path, "w") as f:
            json.dump(fixture, f, indent=2, sort_keys=True)
            f.write("\n")
    missing = [n for n, _, _ in WANTED if n not in found]
    print(f"\nwrote {len(found)} fixtures to {OUT_DIR}")
    if missing:
        print(f"not found in {scanned} blocks: {', '.join(missing)}", file=sys.stderr)


if __name__ == "__main__":
    main()

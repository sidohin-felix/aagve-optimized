#!/usr/bin/env python3
"""Measure how many distinct accounts mainnet actually writes per slot.

This is the first item on the "Measure first" list in
``docs/colored-pointers-mdbx-design.md``, and the number the whole write-volume
risk turns on. The design illustrates its worst case with an *assumed* 50,000
distinct accounts per slot; this measures the real figure from finalized
mainnet blocks.

Three numbers are reported per slot, because RPC cannot see data-only writes
and so cannot give an exact answer:

``writable_declared``
    Distinct accounts any transaction declared writable. A hard upper bound:
    a transaction lists every account it *may* write, and most of them it
    does not.

``writable_effective``
    Distinct accounts declared writable by a transaction that succeeded, plus
    the fee payers of transactions that failed (a failed transaction is rolled
    back, but its fee is still charged, so its payer is still written). The
    tighter upper bound, and the closest proxy for what AccountsDB stores.

``lamports_changed``
    Distinct accounts whose lamport balance actually moved. A lower bound: it
    misses writes that changed only account data, which ``getBlock`` does not
    expose.

The true number of accounts written per slot lies between ``lamports_changed``
and ``writable_effective``.

It also reports the union of accounts across growing windows of consecutive
slots, which is what sets the flush interval: if accounts repeat heavily, a
longer interval writes each leaf page once instead of many times; if they do
not, a longer interval buys nothing.

Settings come from the ``churn`` section of ``config.json``; this script takes
no flags. The one thing it cannot read from the config is which config to read,
so that is an optional positional argument, falling back to ``$FOLLOWER_CONFIG``
and then to ``./config.json``.

Usage:
    python3 scripts/measure_account_churn.py
    python3 scripts/measure_account_churn.py path/to/config.json
"""

import collections
import http.client
import json
import os
import sys
import time
import urllib.error
import urllib.request

DEFAULT_RPC = "https://api.mainnet-beta.solana.com"


def rpc(url, method, params, attempts=5):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    last = None
    for attempt in range(attempts):
        req = urllib.request.Request(
            url, data=body.encode(), headers={"Content-Type": "application/json"}
        )
        try:
            with urllib.request.urlopen(req, timeout=180) as resp:
                out = json.load(resp)
        except (urllib.error.URLError, http.client.HTTPException, ValueError) as e:
            last = e
            # Public endpoints rate-limit and truncate large responses; back off.
            time.sleep(1.0 * (attempt + 1))
            continue
        if "error" in out:
            code = out["error"].get("code")
            # -32005 is "node is behind / rate limited" on most providers.
            if code in (-32005, 429):
                last = RuntimeError(out["error"])
                time.sleep(2.0 * (attempt + 1))
                continue
            raise RuntimeError(f"{method}: {out['error']}")
        return out["result"]
    raise RuntimeError(f"{method}: {attempts} attempts failed, last was {last}")


def slot_accounts(block):
    """Return (writable_declared, writable_effective, lamports_changed) key sets."""
    declared = set()
    effective = set()
    changed = set()

    for tx in block["transactions"]:
        meta = tx["meta"]
        keys = tx["transaction"]["accountKeys"]
        failed = bool(meta.get("err"))

        writable = [k["pubkey"] for k in keys if k["writable"]]
        declared.update(writable)

        if failed:
            # Rolled back; only the fee payer (first key) is still written.
            if keys:
                effective.add(keys[0]["pubkey"])
        else:
            effective.update(writable)

        pre = meta.get("preBalances") or []
        post = meta.get("postBalances") or []
        for i in range(min(len(pre), len(post), len(keys))):
            if pre[i] != post[i]:
                changed.add(keys[i]["pubkey"])

    return declared, effective, changed


def pct(values, p):
    if not values:
        return 0
    s = sorted(values)
    k = max(0, min(len(s) - 1, int(round((p / 100.0) * (len(s) - 1)))))
    return s[k]


def summarize(name, values):
    return {
        "metric": name,
        "slots": len(values),
        "min": min(values) if values else 0,
        "p50": pct(values, 50),
        "mean": round(sum(values) / len(values), 1) if values else 0,
        "p90": pct(values, 90),
        "p99": pct(values, 99),
        "max": max(values) if values else 0,
    }


def load_config(argv):
    """The ``churn`` section of the one config file.

    Kept deliberately dumb: the Rust side validates the whole document, so this
    only needs to read it and fall back to the same defaults.
    """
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
        "rpc": churn.get("rpc", DEFAULT_RPC),
        "blocks": int(churn.get("blocks", 150)),
        "slot": churn.get("slot"),
        "out": churn.get("out", "measurements/churn-mainnet.json"),
        "sample_sizes": int(churn.get("sample_sizes", 400)),
        "fixture_blocks": churn.get("fixture_blocks"),
    }


def main():
    cfg = load_config(sys.argv)

    start = cfg["slot"]
    if start is None:
        start = rpc(cfg["rpc"], "getSlot", [{"commitment": "finalized"}]) - 40

    per_slot = []           # (slot, declared, effective, changed) counts
    effective_sets = []     # ordered per-slot sets, for the window analysis
    tx_counts = []
    skipped = 0
    slot = start

    while len(per_slot) < cfg["blocks"]:
        try:
            block = rpc(
                cfg["rpc"],
                "getBlock",
                [
                    slot,
                    {
                        "encoding": "json",
                        "transactionDetails": "accounts",
                        "maxSupportedTransactionVersion": 1,
                        "rewards": False,
                    },
                ],
            )
        except RuntimeError as e:
            print(f"slot {slot}: {e}", file=sys.stderr)
            skipped += 1
            slot += 1
            continue
        if block is None:
            # Skipped slot: no block was produced. Real and worth counting.
            skipped += 1
            slot += 1
            continue

        declared, effective, changed = slot_accounts(block)
        per_slot.append(
            {
                "slot": slot,
                "txs": len(block["transactions"]),
                "writable_declared": len(declared),
                "writable_effective": len(effective),
                "lamports_changed": len(changed),
            }
        )
        effective_sets.append(effective)
        tx_counts.append(len(block["transactions"]))
        if len(per_slot) % 10 == 0:
            print(
                f"  {len(per_slot)}/{cfg["blocks"]} slots "
                f"(latest: {len(effective)} effective writes, {len(block['transactions'])} txs)",
                file=sys.stderr,
            )
        slot += 1

    # Window analysis: union of effective-write sets over k consecutive slots.
    # The ratio union(k) / (k * mean_per_slot) is the repeat factor that decides
    # whether a longer flush interval saves anything.
    windows = {}
    for k in [1, 2, 5, 10, 20, 50, 100, 150, 300]:
        if k > len(effective_sets):
            continue
        unions = []
        # Non-overlapping windows, so each sample is independent.
        for i in range(0, len(effective_sets) - k + 1, max(1, k)):
            u = set()
            for s in effective_sets[i : i + k]:
                u |= s
            unions.append(len(u))
        if not unions:
            continue
        mean_union = sum(unions) / len(unions)
        per_slot_mean = sum(len(s) for s in effective_sets) / len(effective_sets)
        windows[k] = {
            "slots_per_window": k,
            "windows_sampled": len(unions),
            "mean_distinct_in_window": round(mean_union, 1),
            "naive_sum": round(per_slot_mean * k, 1),
            # 1.0 = no repeats at all; lower means accounts recur, which is
            # exactly what a longer flush interval exploits.
            "dedup_ratio": round(mean_union / (per_slot_mean * k), 3),
            "mean_distinct_per_slot_amortized": round(mean_union / k, 1),
        }

    # Value sizes of accounts that are actually written, for shaping the MDBX
    # prototype. dataSlice length 0 keeps the response tiny while still
    # returning `space`.
    sizes = []
    if cfg["sample_sizes"]:
        pool = []
        for s in effective_sets:
            pool.extend(s)
        # Deterministic spread across the sample rather than the first N, which
        # would be biased toward whatever one slot touched.
        uniq = sorted(set(pool))
        step = max(1, len(uniq) // cfg["sample_sizes"])
        picks = uniq[::step][: cfg["sample_sizes"]]
        print(f"  sizing {len(picks)} accounts...", file=sys.stderr)
        for i in range(0, len(picks), 100):
            chunk = picks[i : i + 100]
            try:
                res = rpc(
                    cfg["rpc"],
                    "getMultipleAccounts",
                    [chunk, {"encoding": "base64", "dataSlice": {"offset": 0, "length": 0}}],
                )
            except RuntimeError as e:
                print(f"  size sample failed: {e}", file=sys.stderr)
                continue
            for acct in res["value"]:
                if acct is not None:
                    sizes.append(acct["space"])

    declared_counts = [p["writable_declared"] for p in per_slot]
    effective_counts = [p["writable_effective"] for p in per_slot]
    changed_counts = [p["lamports_changed"] for p in per_slot]

    out = {
        "rpc": cfg["rpc"],
        "start_slot": start,
        "slots_measured": len(per_slot),
        "slots_skipped_or_failed": skipped,
        "transactions": {
            "total": sum(tx_counts),
            "mean_per_slot": round(sum(tx_counts) / len(tx_counts), 1) if tx_counts else 0,
        },
        "per_slot_distinct_accounts": [
            summarize("writable_declared (upper bound)", declared_counts),
            summarize("writable_effective (tight upper bound)", effective_counts),
            summarize("lamports_changed (lower bound)", changed_counts),
        ],
        "windows_effective": windows,
        "account_sizes": {
            "sampled": len(sizes),
            "min": min(sizes) if sizes else 0,
            "p50": pct(sizes, 50),
            "mean": round(sum(sizes) / len(sizes), 1) if sizes else 0,
            "p90": pct(sizes, 90),
            "p99": pct(sizes, 99),
            "max": max(sizes) if sizes else 0,
            "histogram": dict(
                sorted(
                    collections.Counter(
                        # Bucket by power-of-two size class.
                        (1 << (s.bit_length() - 1)) if s > 0 else 0 for s in sizes
                    ).items()
                )
            ),
        },
        "slots": per_slot,
        "sampled_sizes": sizes,
    }

    with open(cfg["out"], "w") as f:
        json.dump(out, f, indent=2)
    print(f"\nwrote {cfg["out"]}", file=sys.stderr)

    for row in out["per_slot_distinct_accounts"]:
        print(
            f"{row['metric']:<42} p50={row['p50']:>6}  mean={row['mean']:>8}  "
            f"p99={row['p99']:>6}  max={row['max']:>6}"
        )


if __name__ == "__main__":
    main()

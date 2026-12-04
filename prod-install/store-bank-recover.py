#!/usr/bin/env python3
"""Recover the one failure that cannot hide: the store's checkpoint and the
newest loadable bank snapshot disagreeing.

In authoritative mode the store is the durable tier and advances on every
flush, while the bank's capitalization, lattice hash and blockhash queue come
only from a snapshot. If the two describe different slots, Agave refuses to
start -- and because this store is one collapsed view keyed by pubkey, it
*cannot be rolled back* to the bank's slot. `docs/authoritative-restart.md`
is blunt about it: running ahead of the bank "is not something to recover from
-- it has to not happen."

`0015`, `0026` and `0033` exist to make it not happen, and `follower-up`
refuses an incoherent pair up front rather than after a four-minute bank
rebuild. So this should never fire. When it does, the only recovery is to
rebuild the store from an archive, which is mechanical: empty the store and let
`boot-follower` do what it already does on an empty store.

That is all this script automates. It does not guess, it does not repair
anything in place, and it reproduces `follower-up`'s own rule rather than
scraping a log: the newest **loadable** bank snapshot's slot must EQUAL the
checkpoint. Not "at or after" -- a bank from any other slot disagrees with the
store in one direction or the other.

Run with --check to print the diagnosis and change nothing. That is the only
safe mode to run against a node that is busy.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time

# Two attempts, then stop and leave it for a human. A rebuild takes about
# eighty minutes; a script that keeps starting them would burn a day and hide
# whatever is actually wrong.
MAX_ATTEMPTS = 2
UNIT = "solana"


def say(tag: str, *msg: object) -> None:
    print(f"store-bank-recover [{tag}]", *msg, flush=True)


def run(*cmd: str) -> tuple[int, str]:
    p = subprocess.run(cmd, capture_output=True, text=True)
    return p.returncode, (p.stdout + p.stderr).strip()


def read_config(path: str) -> dict[str, str]:
    with open(path) as fh:
        d = json.load(fh)
    return {
        "store": d["shadow"]["store_path"],
        "archives": d["shadow"]["snapshot_archives_dir"],
        "snapshots": d["validator"]["snapshots"],
    }


def checkpoint(store: str, binaries: str) -> int | None:
    """The store's checkpoint, or None.

    Only a NUMBER counts. `store-meta` prints `checkpoint_slot ABSENT` for a
    store that has none -- including one mid-load -- and treating that string
    as a slot was a real bug in `boot-follower` before it was caught by
    running --check against a live host.
    """
    rc, out = run(os.path.join(binaries, "store-meta"), "--store", store)
    if rc != 0:
        return None
    m = re.search(r"checkpoint_slot\s+(\d+)\b", out)
    return int(m.group(1)) if m else None


def newest_loadable_bank(snapshots: str) -> tuple[int | None, list[int]]:
    """The newest bank snapshot Agave could actually boot, and all slots seen.

    Loadability is the **version file**, not the accounts: `0033` shipped
    twenty-six bank snapshots that existed, looked right, and could not be
    loaded by any of them, because `is_bank_snapshot_loadable` returns false
    without it. Counting directories here would reproduce that mistake.
    """
    root = os.path.join(snapshots, "snapshots")
    loadable, seen = [], []
    try:
        entries = os.listdir(root)
    except OSError:
        return None, []
    for name in entries:
        if not name.isdigit():
            continue
        seen.append(int(name))
        if os.path.isfile(os.path.join(root, name, "version")):
            loadable.append(int(name))
    return (max(loadable) if loadable else None), sorted(seen)


def archives(archives_dir: str) -> tuple[str | None, str | None]:
    full = incr = None
    try:
        names = os.listdir(archives_dir)
    except OSError:
        return None, None
    for n in sorted(names):
        if re.fullmatch(r"snapshot-\d+-[A-Za-z0-9]+\.tar\.zst", n):
            full = n
        elif re.fullmatch(r"incremental-snapshot-\d+-\d+-[A-Za-z0-9]+\.tar\.zst", n):
            incr = n
    return full, incr


def unit_failed() -> bool:
    rc, _ = run("systemctl", "is-failed", "--quiet", UNIT)
    return rc == 0


def unit_state() -> str:
    _, out = run("systemctl", "is-active", UNIT)
    return out or "unknown"


def validator_running() -> bool:
    # `pgrep -x` on the exact name. A `-f` pattern would match this script's
    # own command line, which has been the bug rather than the fix more than
    # once in this project.
    rc, _ = run("pgrep", "-x", "agave-validator")
    return rc == 0


def dataset_of(path: str) -> str | None:
    rc, out = run("zfs", "list", "-H", "-o", "name", path)
    return out if rc == 0 and out and "\n" not in out else None


def follower_up_error(store: str) -> str | None:
    try:
        with open(os.path.join(store, "follower-up.state")) as fh:
            for line in fh:
                if line.startswith(("error=", "phase=")):
                    k, _, v = line.strip().partition("=")
                    if k == "error" and v:
                        return v
    except OSError:
        pass
    return None


def diagnose(cfg: dict[str, str], binaries: str) -> tuple[bool, str, dict[str, object]]:
    cp = checkpoint(cfg["store"], binaries)
    bank, seen = newest_loadable_bank(cfg["snapshots"])
    full, incr = archives(cfg["archives"])
    facts: dict[str, object] = {
        "unit": unit_state(),
        "failed": unit_failed(),
        "validator_running": validator_running(),
        "checkpoint": cp,
        "newest_loadable_bank": bank,
        "bank_slots_present": seen,
        "full_archive": full,
        "incremental_archive": incr,
        "follower_up_error": follower_up_error(cfg["store"]),
    }

    if not facts["failed"]:
        return False, f"the unit is {facts['unit']}, not failed -- nothing to recover", facts
    if facts["validator_running"]:
        return False, "a validator process is still running", facts
    if cp is None:
        # No checkpoint means boot-follower's own empty-store path applies and
        # it will rebuild or fetch by itself. Not this script's business.
        return False, "the store has no checkpoint; boot-follower handles that case", facts
    if bank is not None and bank == cp:
        return False, f"checkpoint {cp} already equals the newest loadable bank {bank}; the failure is something else", facts
    if bank is None and not seen:
        # A freshly bootstrapped store legitimately has no bank yet -- the
        # validator builds the first one from the archive. Refusing to act here
        # is what stops this script from wiping a good store that simply has
        # not started yet.
        return False, "no bank snapshots at all, which is normal before the first start; refusing to act", facts

    where = "above" if bank is None or cp > bank else "below"
    return True, (
        f"checkpoint {cp} is {where} the newest loadable bank "
        f"{bank if bank is not None else 'none loadable'} -- follower-up requires them equal"
    ), facts


def recover(cfg: dict[str, str], facts: dict[str, object], state_path: str) -> int:
    n = 0
    try:
        with open(state_path) as fh:
            n = int(fh.read().strip() or 0)
    except (OSError, ValueError):
        pass
    n += 1
    os.makedirs(os.path.dirname(state_path), exist_ok=True)
    with open(state_path, "w") as fh:
        fh.write(str(n))
    if n > MAX_ATTEMPTS:
        say("refuse", f"attempt {n} exceeds MAX_ATTEMPTS={MAX_ATTEMPTS}; leaving this for a human.")
        say("refuse", f"clear {state_path} to reset.")
        return 1
    say("recover", f"attempt {n} of {MAX_ATTEMPTS}")

    if not facts["full_archive"]:
        say("recover", "no archive on disk, so boot-follower will fetch one (hours, not minutes)")

    # Keep the evidence. A ZFS snapshot is instant whatever the size, which is
    # the only reason this is affordable at all -- `dist/DEPLOY.md` still says
    # to `mv` the store aside, which stopped being a rename once the store got
    # its own dataset and became a 200 GB copy.
    ds = dataset_of(cfg["store"])
    if ds:
        snap = f"{ds}@bank-mismatch-{time.strftime('%Y%m%d-%H%M%S')}"
        rc, out = run("zfs", "snapshot", snap)
        if rc == 0:
            say("recover", f"evidence kept as {snap} (destroy it when done)")
        else:
            say("recover", f"could not snapshot {ds}: {out}")
    else:
        say("recover", f"{cfg['store']} is not a dataset root; no evidence snapshot")

    # Empty the store. boot-follower's empty-store path takes over from here
    # and rebuilds from the archive, so nothing else needs doing.
    rc, out = run("find", cfg["store"], "-mindepth", "1", "-delete")
    if rc != 0:
        say("fatal", f"could not empty {cfg['store']}: {out}")
        return 1
    say("recover", f"emptied {cfg['store']}")

    # The unit has exhausted its start limit by now; without this the start is
    # refused outright.
    run("systemctl", "reset-failed", UNIT)
    rc, out = run("systemctl", "start", "--no-block", UNIT)
    if rc != 0:
        say("fatal", f"could not start {UNIT}: {out}")
        return 1
    say("recover", f"started {UNIT}; boot-follower will rebuild the store from the archive")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("config", nargs="?", default="/data/solana/config.json")
    ap.add_argument("--check", action="store_true", help="report only; change nothing")
    ap.add_argument("--binaries", default="/data/solana/bin")
    ap.add_argument("--state", default="/data/solana/store-bank-recover.state",
                    help="attempt counter; must live OUTSIDE the store, which gets emptied")
    args = ap.parse_args()

    cfg = read_config(args.config)
    act, reason, facts = diagnose(cfg, args.binaries)

    for k, v in facts.items():
        say("fact", f"{k:22} {v}")
    say("verdict", ("RECOVER: " if act else "no action: ") + reason)

    if args.check:
        return 0
    if not act:
        return 0
    return recover(cfg, facts, args.state)


if __name__ == "__main__":
    sys.exit(main())

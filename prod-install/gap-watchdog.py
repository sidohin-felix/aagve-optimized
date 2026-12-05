#!/usr/bin/env python3
"""Restart the node when it is losing ground and cannot recover on its own.

Why this exists. On 2026-12-05 blockchain2 tracked the tip for eight hours and
then slid to a 14,661-slot gap without a crash, a refusal or a lost write. The
cause was memory: the validator's anonymous footprint grew to ~81 GB (RssAnon
8.9 GB + VmSwap 72.2 GB) on a 61 GB host that also runs an Erigon node and a
JVM, and the swap thrash dragged replay from 4.67 slot/s to 1.49 -- below the
cluster's own 4.67, at which point the gap can only grow. A restart resets the
footprint and replay recovers, and since `0049` a restart is cheap (the exit no
longer settles, so the checkpoint stays coherent with its bank).

The trigger is NOT "gap > threshold". A node catching up legitimately has a
huge gap -- blockchain3 sat at 11,968 while closing at 11.8 slot/s on the same
afternoon, and a gap-only rule would have restarted it on every check and
denied it the tip forever. What distinguishes the two is whether the gap is
CLOSING, so this requires both:

  * gap above GAP_SLOTS, and
  * replay slower than the cluster, measured over a window, so the gap is
    actually growing rather than merely large.

It also refuses to act in the states where a large gap is expected and a
restart would be destructive -- a bootstrap in progress, no validator, a unit
that is not active -- and it will not restart more than once per
MIN_RESTART_INTERVAL, because a watchdog that can loop is worse than the
problem it solves.

The restart goes through `restart-when-coherent`, never `systemctl restart`
directly: restarting inside the window where ABS is still writing the bank
costs a full rebuild instead of ten minutes.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

RPC = os.environ.get("CLUSTER_RPC", "https://api.mainnet-beta.solana.com")
LOG = os.environ.get("VALIDATOR_LOG", "/data/solana/log/validator.log")
STORE = os.environ.get("STORE", "/data/solana/state-store")
BIN = os.environ.get("BIN", "/data/solana/bin")
UNIT = os.environ.get("UNIT", "solana")

# A gap this big is not normal operation even mid-catch-up on a node that was
# bootstrapped near the tip.
GAP_SLOTS = int(os.environ.get("GAP_SLOTS", "1000"))
# Measured over this long, because a single sample of the closing rate swings
# between -1.5 and +12 slot/s and would fire on noise. 20 minutes is what the
# telegram bot needed before its ETA stopped being nonsense.
WINDOW_SECS = int(os.environ.get("WINDOW_SECS", "1200"))
# How many consecutive windows must agree before acting.
CONSECUTIVE = int(os.environ.get("CONSECUTIVE", "2"))
# Never restart more often than this. A rebuild-triggering mistake costs
# eighty minutes, so the floor is deliberately high.
MIN_RESTART_INTERVAL = int(os.environ.get("MIN_RESTART_INTERVAL", "5400"))
STATE = os.environ.get("STATE", "/data/solana/gap-watchdog.state")
POLL = int(os.environ.get("POLL", "120"))


def say(tag: str, *msg: object) -> None:
    print(f"gap-watchdog [{tag}]", *msg, flush=True)


def sh(cmd: str, timeout: int = 60) -> str:
    try:
        p = subprocess.run(cmd, shell=True, capture_output=True, text=True, timeout=timeout)
        return p.stdout.strip()
    except subprocess.SubprocessError:
        return ""


def cluster_slot() -> int | None:
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "getSlot"}).encode()
    req = urllib.request.Request(RPC, data=body, headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=12) as r:
            return int(json.load(r).get("result") or 0) or None
    except Exception:
        return None


def activation_iso() -> str:
    """UTC ISO of this unit activation, for anchoring log reads.

    systemd rather than a log line, for the reason recorded in
    scripts/telegram-status.py: right after a restart the new validator has not
    yet written its own start line, and treating "no start line in the window"
    as "the whole window is current" reads the DEAD run's slots as live. That
    produced a confident 154,834-slot gap for an empty store.
    """
    raw = sh(f"systemctl show -p ActiveEnterTimestamp --value {UNIT}")
    if not raw:
        return ""
    iso = sh(f"date -u -d '{raw}' +%Y-%m-%dT%H:%M:%S")
    return iso if re.fullmatch(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}", iso or "") else ""


def frozen_slot(anchor: str) -> int | None:
    """Newest frozen bank of THIS activation.

    `bank frozen`, not `new root`: a node replaying a backlog from the
    blockstore logs no `new root` line at all, so a root-based check reads a
    hard-working node as making no progress.
    """
    if not anchor:
        return None
    out = sh(
        f"tail -c 40000000 {LOG} 2>/dev/null"
        f" | awk -v t='{anchor}' 'substr($0,2,19) >= t'"
        " | grep -aoE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+'"
    )
    return int(out) if out.isdigit() else None


def busy_reason() -> str | None:
    """Why it must not act now, or None if acting is permissible."""
    if sh(f"systemctl is-active {UNIT}") != "active":
        return "the unit is not active"
    if sh("pgrep -x follower-up"):
        return "follower-up is running (bootstrap in progress)"
    if sh("pgrep -x boot-follower"):
        return "boot-follower is running (deciding or fetching)"
    if not sh("pgrep -x agave-validator"):
        return "no validator process"
    return None


def last_restart() -> float:
    try:
        with open(STATE) as fh:
            return float(fh.read().strip() or 0)
    except (OSError, ValueError):
        return 0.0


def record_restart() -> None:
    try:
        with open(STATE, "w") as fh:
            fh.write(str(time.time()))
    except OSError as e:
        say("warn", f"could not write {STATE}: {e}")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--check", action="store_true", help="report once and exit, changing nothing")
    args = ap.parse_args()

    say("start", f"gap>{GAP_SLOTS} AND losing over {WINDOW_SECS}s, "
                 f"{CONSECUTIVE} windows, min {MIN_RESTART_INTERVAL}s between restarts")
    base: tuple[float, int, int] | None = None
    strikes = 0

    while True:
        anchor = activation_iso()
        cl = cluster_slot()
        fz = frozen_slot(anchor)
        why = busy_reason()
        now = time.time()

        if why or cl is None or fz is None:
            say("skip", why or "could not read the cluster slot or the frozen bank")
            base, strikes = None, 0
            if args.check:
                return 0
            time.sleep(POLL)
            continue

        gap = cl - fz
        if base is None:
            base = (now, fz, cl)
            say("watch", f"gap {gap:,}; baseline set")
            if args.check:
                return 0
            time.sleep(POLL)
            continue

        dt = now - base[0]
        if dt < WINDOW_SECS:
            if args.check:
                say("check", f"gap {gap:,}; window {dt:.0f}/{WINDOW_SECS}s")
                return 0
            time.sleep(POLL)
            continue

        replay = (fz - base[1]) / dt
        cluster = (cl - base[2]) / dt
        closing = replay - cluster
        say("measure", f"gap {gap:,}  replay {replay:.2f}  cluster {cluster:.2f}  "
                       f"closing {closing:+.2f} slot/s over {dt/60:.0f}m")
        base = (now, fz, cl)

        if gap <= GAP_SLOTS:
            strikes = 0
            say("ok", f"gap {gap:,} within {GAP_SLOTS:,}")
        elif closing > 0:
            strikes = 0
            say("ok", f"gap {gap:,} but closing at {closing:+.2f} slot/s -- it will recover")
        else:
            strikes += 1
            say("strike", f"{strikes}/{CONSECUTIVE}: gap {gap:,} and NOT closing ({closing:+.2f})")

        if args.check:
            return 0

        if strikes >= CONSECUTIVE:
            since = now - last_restart()
            if since < MIN_RESTART_INTERVAL:
                say("hold", f"would restart, but the last one was {since/60:.0f}m ago "
                            f"(floor {MIN_RESTART_INTERVAL/60:.0f}m)")
            else:
                say("act", f"restarting {UNIT}: gap {gap:,}, losing {closing:+.2f} slot/s")
                record_restart()
                rc = subprocess.run([f"{BIN}/restart-when-coherent"]).returncode
                say("act", f"restart-when-coherent exited {rc}")
                strikes = 0
                base = None
        time.sleep(POLL)


if __name__ == "__main__":
    sys.exit(main())

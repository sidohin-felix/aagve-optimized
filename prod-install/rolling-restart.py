#!/usr/bin/env python3
"""Restart this node on a schedule, while it is still healthy, and only when
the other node can cover for it.

The case for restarting on a schedule is in `docs/what-is-left-open.md` under
"stagger the restarts", and 2026-12-11 is the argument for it. A restart of a
node fifteen hours into its cycle is not the same operation as a restart of
one eight hours in:

    13h uptime, saturated   resident 12.4M, settle 491,272 records in 322 s
                            `systemctl stop` sent its exit request, the
                            validator was still flushing its write cache at
                            TimeoutStopSec=300, systemd killed it, a settle
                            landed during those 301 s and carried the
                            checkpoint past the newest loadable bank -- and an
                            outran checkpoint has exactly one recovery, which
                            is to rebuild the store. 527 GB, and hours.

     8h uptime, healthy     resident ~6-7M, a shorter flush, a gap of zero and
                            `restart-when-coherent` finding coherence at once.

So this is not a tidier way to do the same thing. It is a different operation,
and the schedule exists to keep every restart the cheap one.

What this does NOT do is decide when restarting is safe all over again. The
gap watchdog already models that, and every gate in `busy_reason` is there
because something went wrong without it -- `pgrep -f` rather than `-x` because
`boot-follower` is a bash script, the activation anchor because a dead run's
slots read as live, the bootstrap-versus-stall split because a fifteen-minute
read of a sixty-five minute fetch looked like a hang. This imports that module
and reuses it rather than writing a second opinion. It shares the watchdog's
restart stamp too, so the two cannot restart the node in quick succession
however they are scheduled.

Every gate fails closed: anything unknown means "do not restart", because
skipping a scheduled restart costs one period and a wrong one costs a rebuild.

Run with --check to print the decision and change nothing.
"""

from __future__ import annotations

import argparse
import importlib.machinery
import importlib.util
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

BIN = os.environ.get("BIN", "/data/solana/bin")
UNIT = os.environ.get("UNIT", "solana")

# How long this node must have been up before a scheduled restart is worth
# doing. The timer fires on a wall clock; this is what stops it restarting a
# node the watchdog restarted twenty minutes ago. Below the period, so a node
# whose cycle has drifted still gets its turn.
MIN_UPTIME = int(os.environ.get("ROLLING_MIN_UPTIME", "21600"))  # 6h

# The gap, in slots, above which this node is not healthy enough to be
# restarted on a schedule. A node further behind than this is the watchdog's
# business, not the timer's: it may be mid-catch-up, and interrupting that is
# how a ten-minute restart becomes an eighty-minute one.
MAX_GAP = int(os.environ.get("ROLLING_MAX_GAP", "500"))

# Peer cover. One of these must be set, or nothing happens -- see the module
# docstring on failing closed. The RPC form is the real check and needs port
# 8899 reachable from this host to the peer, which it is NOT by default:
# measured 2026-12-11, bc3 -> bc2 on 8899 and 8900 both time out while port 22
# connects, so the ports are filtered rather than closed. One scoped iptables
# rule per host opens it:
#
#     iptables -I INPUT -s <peer-ip> -p tcp --dport 8899 -j ACCEPT
#
# The gossip form needs no firewall change and is weaker: it asks this node's
# own RPC whether the peer is present in gossip at all. That catches the case
# that actually matters -- a peer with no validator running, mid-rebuild --
# but a peer that is up and far behind still looks present.
PEER_RPC = os.environ.get("ROLLING_PEER_RPC", "").strip()
PEER_GOSSIP_IP = os.environ.get("ROLLING_PEER_GOSSIP_IP", "").strip()
# How far behind this node the peer may be and still count as cover.
PEER_MAX_LAG = int(os.environ.get("ROLLING_PEER_MAX_LAG", "500"))

# THIS node's own RPC, for the gossip form of the peer check. Not to be
# confused with the gap watchdog's `RPC`, which is the *public cluster*
# endpoint (CLUSTER_RPC, api.mainnet-beta.solana.com) and is what makes its
# `cluster_slot()` the cluster's tip rather than ours. Both are used below,
# each from its own module, and mixing them up would turn the gap test into a
# comparison of this node against itself -- always zero, always passing.
LOCAL_RPC = os.environ.get("LOCAL_RPC", "http://127.0.0.1:8899")


def say(tag: str, *msg: object) -> None:
    print(f"rolling-restart [{tag}]", *msg, flush=True)


def load_watchdog():
    """Import the deployed gap-watchdog as a module.

    By path, because it is installed without a `.py` suffix. Importing is safe:
    the module guards its own entry point with `if __name__ == "__main__"`, so
    this runs its constants and definitions and nothing else.
    """
    for cand in (f"{BIN}/gap-watchdog", f"{BIN}/gap-watchdog.py",
                 os.path.join(os.path.dirname(os.path.abspath(__file__)), "gap-watchdog.py")):
        if not os.path.exists(cand):
            continue
        loader = importlib.machinery.SourceFileLoader("gapwd", cand)
        spec = importlib.util.spec_from_loader("gapwd", loader)
        if spec is None:
            continue
        mod = importlib.util.module_from_spec(spec)
        loader.exec_module(mod)
        return mod, cand
    return None, ""


def rpc_call(url: str, method: str, timeout: int = 12):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.load(r).get("result")
    except Exception:
        return None


def unit_uptime(wd) -> float | None:
    raw = wd.sh(f"systemctl show -p ActiveEnterTimestamp --value {UNIT}")
    if not raw:
        return None
    epoch = wd.sh(f"date -d '{raw}' +%s")
    if not re.fullmatch(r"\d+", epoch or ""):
        return None
    return time.time() - int(epoch)


def peer_can_cover(wd, my_slot: int | None) -> tuple[bool, str]:
    """Whether the other node is in a state to serve while this one restarts.

    Returns (ok, why). `ok` is False whenever the answer is not a clear yes.
    """
    if PEER_RPC:
        health = rpc_call(PEER_RPC, "getHealth")
        if health != "ok":
            return False, f"peer getHealth returned {health!r} (want 'ok')"
        peer_slot = rpc_call(PEER_RPC, "getSlot")
        if not isinstance(peer_slot, int):
            return False, "peer getSlot gave no answer"
        if my_slot is not None and my_slot - peer_slot > PEER_MAX_LAG:
            return False, (f"peer is {my_slot - peer_slot:,} slots behind this node "
                           f"(limit {PEER_MAX_LAG:,})")
        return True, f"peer healthy at slot {peer_slot:,}"

    if PEER_GOSSIP_IP:
        nodes = rpc_call(LOCAL_RPC, "getClusterNodes", timeout=20)
        if not isinstance(nodes, list):
            return False, "getClusterNodes gave no answer from this node's own RPC"
        for n in nodes:
            for field in ("gossip", "tpu", "rpc", "pubsub", "serveRepair", "tvu"):
                addr = (n or {}).get(field) or ""
                if isinstance(addr, str) and addr.split(":")[0] == PEER_GOSSIP_IP:
                    return True, f"peer {PEER_GOSSIP_IP} present in gossip"
        return False, f"peer {PEER_GOSSIP_IP} absent from gossip (no validator running?)"

    return False, ("no peer check configured -- set ROLLING_PEER_RPC or "
                   "ROLLING_PEER_GOSSIP_IP. Refusing: a scheduled restart of the "
                   "only serving node is the mistake this exists to prevent")


def decide(wd) -> tuple[bool, str]:
    busy = wd.busy_reason()
    if busy:
        return False, f"not now: {busy}"

    up = unit_uptime(wd)
    if up is None:
        return False, "cannot read this unit's activation time"
    if up < MIN_UPTIME:
        return False, (f"up {up / 3600:.1f}h, under the {MIN_UPTIME / 3600:.0f}h floor "
                       f"-- something restarted it recently")

    cluster = wd.cluster_slot()
    frozen = wd.frozen_slot(wd.activation_iso())
    if cluster is None or frozen is None:
        return False, f"cannot measure the gap (cluster={cluster}, frozen={frozen})"
    gap = cluster - frozen
    if gap > MAX_GAP:
        return False, f"gap {gap:,} is over {MAX_GAP:,} -- not healthy enough; leave it to the watchdog"

    ok, why = peer_can_cover(wd, frozen)
    if not ok:
        return False, f"peer cannot cover: {why}"

    since = time.time() - wd.last_restart()
    if since < wd.MIN_RESTART_INTERVAL:
        return False, (f"last restart was {since / 60:.0f}m ago, floor "
                       f"{wd.MIN_RESTART_INTERVAL / 60:.0f}m")

    return True, f"up {up / 3600:.1f}h, gap {gap:,}, {why}"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--check", action="store_true",
                    help="print the decision and change nothing")
    args = ap.parse_args()

    wd, path = load_watchdog()
    if wd is None:
        say("fatal", "could not import gap-watchdog; refusing to invent a second "
                     "health model. Looked beside this script and in", BIN)
        return 2
    say("init", f"reusing the gap watchdog's gates from {path}")

    go, why = decide(wd)
    if not go:
        say("skip", why)
        return 0
    if args.check:
        say("check", f"WOULD restart {UNIT}: {why}")
        return 0

    say("act", f"scheduled restart of {UNIT}: {why}")
    # The shared stamp, so the watchdog's floor counts this one too.
    wd.record_restart()
    rc = subprocess.run([f"{BIN}/restart-when-coherent"]).returncode
    say("act", f"restart-when-coherent exited {rc}")
    # It refuses rather than restarting when the checkpoint has outrun the
    # bank, which is the 2026-12-11 failure. A refusal is a success for us:
    # nothing was restarted and nothing was lost.
    if rc != 0:
        say("act", "a non-zero exit means it declined to restart -- the node is "
                   "untouched and the next period will try again")
    return 0


if __name__ == "__main__":
    sys.exit(main())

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
# How long a node may be active, with a validator running and no bootstrap in
# progress, while freezing NO banks at all before that counts as a stall.
#
# This case was invisible until 2026-12-08. The gap test needs a `bank frozen`
# line to measure progress against, so a node that has frozen *zero* banks this
# activation produced `fz is None`, which this script read as "cannot measure"
# and skipped -- every poll, for six hours, while blockchain3 sat 1.2 million
# slots behind after rebuilding from a stale archive. The worst case was the
# one case it could not see.
#
# Fifteen minutes is clear of a healthy start: the shadow source supplies the
# index in ~14 s and the first bank follows within a couple of minutes. A real
# bootstrap takes ~80 minutes with no banks at all, but that is excluded by
# `busy_reason` rather than by this timer.
NO_FROZEN_SECS = int(os.environ.get("NO_FROZEN_SECS", "900"))
# Never restart more often than this. A rebuild-triggering mistake costs
# eighty minutes, so the floor is deliberately high.
MIN_RESTART_INTERVAL = int(os.environ.get("MIN_RESTART_INTERVAL", "5400"))
# What the validator writes while bootstrapping, before any bank is frozen.
BOOTSTRAP_MARKERS = (
    "solana_file_download"
    "|downloaded [0-9]+ bytes"
    "|untar|Untarred|unpack"
    "|generate_index|Building accounts index"
    "|[Ss]earching for.*snapshot|[Dd]ownloading snapshot"
)
# How quiet both bootstrap signals must go before the bootstrap counts as
# finished -- or hung, which the stall branch should then act on. The fetch
# logs every six seconds and the index build every few, so five minutes is
# far clear of either.
BOOTSTRAP_QUIET_SECS = int(os.environ.get("BOOTSTRAP_QUIET_SECS", "300"))
SNAPSHOTS = os.environ.get("SNAPSHOTS", "/data/solana/snapshots")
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


def bootstrap_in_progress() -> bool:
    """True while a snapshot is being fetched, unpacked or indexed.

    Why the log and the archive rather than a process name: the validator
    downloads its own snapshot. During a 126 GB fetch `agave-validator` is
    running, no helper process is up, and not one bank has been frozen -- a
    state indistinguishable, by process table alone, from a node that came up
    and never replayed. On 2026-12-08 that read as a stall fifteen minutes
    into a sixty-five minute fetch, and only the restart floor stopped the
    watchdog from killing the download and starting it over, forever.

    The freshness tests are what keep this from becoming a permanent excuse: a
    hung fetch stops writing, both signals go stale, and the stall branch
    takes over as it should.
    """
    now = time.time()
    # The archive being written. Present and growing only during the fetch.
    tmp = sh(
        f"find {SNAPSHOTS} -maxdepth 2 -name 'tmp-snapshot-*'"
        f" -newermt '-{BOOTSTRAP_QUIET_SECS} seconds' -print -quit 2>/dev/null"
    )
    if tmp:
        return True
    # Unpack and index phases, which write no archive but do write the log.
    try:
        if now - os.path.getmtime(LOG) > BOOTSTRAP_QUIET_SECS:
            return False
    except OSError:
        return False
    return bool(sh(f"tail -c 200000 {LOG} 2>/dev/null | grep -aqE '{BOOTSTRAP_MARKERS}' && echo y"))


def busy_reason() -> str | None:
    """Why it must not act now, or None if acting is permissible."""
    if sh(f"systemctl is-active {UNIT}") != "active":
        return "the unit is not active"
    # -f, not -x: `boot-follower` is a bash script, so its process NAME is
    # `bash` and `pgrep -x boot-follower` never matched it. That is the bug
    # that let the stall branch fire during blockchain3's rebuild on
    # 2026-12-08. The bracketed first letter keeps the enclosing `sh -c`,
    # whose own cmdline carries this pattern, from matching itself.
    if sh("pgrep -f '[f]ollower-up'"):
        return "follower-up is running (bootstrap in progress)"
    if sh("pgrep -f '[b]oot-follower'"):
        return "boot-follower is running (deciding or fetching)"
    if not sh("pgrep -x agave-validator"):
        return "no validator process"
    if bootstrap_in_progress():
        return "a snapshot is being fetched, unpacked or indexed"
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
                 f"{CONSECUTIVE} windows; or no bank frozen for {NO_FROZEN_SECS}s; "
                 f"min {MIN_RESTART_INTERVAL}s between restarts")
    base: tuple[float, int, int] | None = None
    strikes = 0
    # When this activation was first seen with no frozen bank, or None once one
    # has been seen. Separate from `strikes`, because a node that never starts
    # produces no measurements at all and so can never accumulate one.
    no_frozen_since: float | None = None

    while True:
        anchor = activation_iso()
        cl = cluster_slot()
        fz = frozen_slot(anchor)
        why = busy_reason()
        now = time.time()

        # Three different situations that used to share one branch.
        if why:
            # Bootstrapping, no validator, unit not active: a large gap or no
            # progress is expected and restarting would be destructive.
            say("skip", why)
            base, strikes, no_frozen_since = None, 0, None
            if args.check:
                return 0
            time.sleep(POLL)
            continue

        if cl is None:
            # We cannot know the cluster slot, so we cannot judge the gap. Say
            # so and keep the no-frozen clock running: that one does not depend
            # on the cluster.
            say("skip", "could not read the cluster slot")
            base, strikes = None, 0
            if args.check:
                return 0
            time.sleep(POLL)
            continue

        if fz is None:
            # The unit is active, a validator is running, nothing is
            # bootstrapping -- and not one bank has been frozen. That is not
            # "unmeasurable", it is a node that never started replaying.
            if no_frozen_since is None:
                no_frozen_since = now
            stalled = now - no_frozen_since
            say(
                "stall",
                f"no bank frozen this activation for {stalled / 60:.0f}m "
                f"(threshold {NO_FROZEN_SECS / 60:.0f}m); validator is up and nothing "
                "is bootstrapping",
            )
            base, strikes = None, 0
            if args.check:
                return 0
            if stalled >= NO_FROZEN_SECS:
                since = now - last_restart()
                if since < MIN_RESTART_INTERVAL:
                    say("hold", f"would restart for the stall, but the last restart was "
                                f"{since / 60:.0f}m ago (floor {MIN_RESTART_INTERVAL / 60:.0f}m)")
                else:
                    say("act", f"restarting {UNIT}: no bank frozen in "
                               f"{stalled / 60:.0f}m")
                    record_restart()
                    rc = subprocess.run([f"{BIN}/restart-when-coherent"]).returncode
                    say("act", f"restart-when-coherent exited {rc}")
                    no_frozen_since = None
            time.sleep(POLL)
            continue

        # A frozen bank exists, so the stall clock is irrelevant.
        no_frozen_since = None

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

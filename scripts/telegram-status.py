#!/usr/bin/env python3
"""Telegram status updates for the authoritative-store follower.

Sends one message a minute with the metrics that actually tell you whether the
node is healthy. Which ones those are was learned the hard way:

  gap + closing rate   The only progress metric that survived scrutiny. Short
                       windows of slots/s are dominated by whether a settle
                       stalled replay (43-261 s) and by whether replay was
                       chewing locally-held blockstore slots or waiting on
                       repair, so they read 3x wrong in both directions.
  checkpoint vs bank   Must be EQUAL, and the bank must be loadable. That is
                       the invariant whose violation costs a re-bootstrap, and
                       it is compared directly. It used to be inferred from
                       settles == banks, which cannot hold: `banks` is the
                       retained set and sits at Agave's retention limit while
                       `settles` climbs all run. That read "13 / 16 MISMATCH"
                       on a healthy node on 2026-12-05.
  lost / mismatch      The two that mean stop. A lost write ends authoritative
                       mode for the life of the process.
  index_grown          0032 working: a refused insert handled by growing
                       instead of dropping out of authoritative mode.
  us/record            The throughput ceiling. ~42 warm, ~550 cold, and the
                       settle holds the store's write lock for its duration, so
                       this is also how long the node answers nothing.
  arc hit rate         Demand-data, not overall. 75% at an 8 GiB cap had the
                       node losing ground with nothing visibly wrong; 99% at
                       16 GiB had it converging.

Stdlib only, so there is nothing to install. Runs as root for the log and the
store; see solana-telegram.service.

Config, from the environment or an env file systemd passes in:
  TELEGRAM_BOT_TOKEN   from @BotFather. The only value you have to supply.
  TELEGRAM_CHAT_ID     optional. Left unset, the bot discovers it: press
                       /start in the chat and it reads the id off getUpdates
                       and caches it in CHAT_ID_FILE, so it survives restarts
                       and Telegram's ~24h update retention. Set it explicitly
                       to pin a particular chat or group.
  CHAT_ID_FILE         where the discovered id is cached
                       (default /var/lib/solana-telegram/chat_id)
  INTERVAL             seconds between updates (default 60)
  EDIT_IN_PLACE        1 (the default) keeps editing one message instead of
                       sending 1440 a day. 0 sends a new message each time.

  --get-chat-id        print the discovered chat id and exit
  --dry-run            print one report instead of sending
"""

import collections
import json
import os
import re
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

LOG = "/data/solana/log/validator.log"
STORE = "/data/solana/state-store"
BANKS = "/data/solana/snapshots/snapshots"
ARCHIVES = "/data/solana/snapshots/remote"
# How long a partial archive may go untouched before it stops counting as a
# fetch in progress. A running download writes every few seconds; five minutes
# is far clear of that and matches `gap-watchdog`'s BOOTSTRAP_QUIET_SECS, which
# exists for the same reason.
FETCH_QUIET_SECS = 300
CLUSTER_RPC = "https://api.mainnet-beta.solana.com"
# Seconds of no bank freezing before replay is called stalled.
#
# A replaying node always advances: ~2.5 slots/s at the tip, 10-18 during
# catch-up. Three minutes of nothing is not slowness, it is death.
#
# This exists because of 2026-12-04. A lost write stopped the store serving at
# 16:45, replay died with it -- authoritative mode has no accounts index to
# fall back on -- and NOTHING ELSE NOTICED. The node went on ingesting shreds,
# finalising blocks and answering RPC for 32 minutes, so every external check
# said healthy, and by the time anyone looked the gap was past what any restart
# could close. The whole cost of that day was the 32 minutes nobody knew.
REPLAY_STALL_SECS = int(os.environ.get("REPLAY_STALL_SECS", "180"))
API = "https://api.telegram.org"


def sh(cmd, timeout=25):
    """Run a shell command, return stdout or '' -- never raise."""
    try:
        return subprocess.run(
            cmd, shell=True, capture_output=True, text=True, timeout=timeout
        ).stdout.strip()
    except Exception:
        return ""


# How much of the tail of the log to read. Everything below reads at most
# this much, and nothing scans from the top.
#
# It used to find the current run by line number -- `grep -n 'Starting
# validator with'` over the WHOLE file, then `sed -n 'N,$p'` over the whole
# file again. That works on a small log and fails silently on a large one: at
# 8.7 GB both commands blew the 25 s timeout in `sh()`, which returns "" rather
# than raising, so EVERY log-derived field went quietly empty -- slot, gap,
# closing rate, settle timings, and the `lost` and `mismatch` counters that
# decide whether the message says ✅ or ⛔. The bot reported a healthy node
# because it could not read the log fast enough to find out otherwise.
#
# 400 MB of an append-only log is tens of minutes of a replaying node at
# mainnet verbosity, and reads in a couple of seconds.
WINDOW = int(os.environ.get("LOG_WINDOW_BYTES", str(400 * 2**20)))

# How long a span the replay and closing rates are measured over.
#
# Poll-to-poll was useless and actively misleading. The gap closes at
# `replay - cluster`, a difference between two similar numbers -- 8.68 against
# 4.67 slots/s on blockchain3 -- so its relative error is enormous. Measured
# minute by minute over 47 minutes on 2026-12-05 the closing rate ranged from
# -1.48 to +12.05 slots/s, five of forty-four minutes showed the gap not
# closing at all, and the ETA a single sample implied ran from 3.6 hours to 95.
# The honest figure over the whole window was 10.7 hours. A readout that swings
# by 25x on a quantity that is really steady is worse than no readout: it sent
# a perfectly healthy catch-up up as an alarm.
# 1800 was this same fix applied once already, and it has worn out. It
# averaged over about six settles when a settle took ~300s. Settles now run
# 300-1000s (max 1325s measured 2026-12-11), so 1800s covers barely two and
# the variance is straight back. Measured on blockchain3 at 16:54Z that day,
# one node, one moment, by window length:
#
#     10m  +0.83 slot/s  ETA 16.1h
#     20m  +0.29         ETA 47.2h
#     30m  -0.49         ETA never     <- what the bot was reporting
#     60m  +0.92         ETA 14.7h
#    120m  +1.39         ETA  9.7h     <- and the gap really had closed 9,958
#
# The 30m readout said a node that had clawed back ten thousand slots in two
# hours was losing ground. It was not lying; 1800s is simply shorter than the
# thing it is averaging over.
#
# Lengthening this costs no alarm latency, which is the part worth knowing:
# a genuine stall is caught by the REPLAY STALLED check below, which trips on
# no bank frozen for STALL_SECS and does not wait for a rate at all. The rate
# line answers "is it getting there", not "is it alive".
RATE_WINDOW = int(os.environ.get("RATE_WINDOW_SECS", "7200"))

# A second, short window reported alongside the long one.
#
# 7200s is right for "is it getting there" and wrong for "what is it doing
# now": it lags a recovery by up to two hours. On 2026-12-11 the long window
# read +0.69 slot/s while the nested windows read 15m +2.00, 30m +1.35,
# 60m +1.04 -- monotonic across four nested spans, which noise does not do, so
# the node was genuinely accelerating and the headline figure could not yet
# show it.
#
# Both are reported, each labelled with its own span, because the pair is the
# information: agreeing means steady, short above long means recovering, short
# below long means degrading. Neither alone says that. The short one is NOT a
# replacement -- read on its own it is the readout that cried wolf and sent a
# healthy catch-up up as an alarm.
RATE_SHORT_WINDOW = int(os.environ.get("RATE_SHORT_WINDOW_SECS", "900"))
# Below this the short window is noise even by its own standards.
RATE_SHORT_MIN_SPAN = int(os.environ.get("RATE_SHORT_MIN_SPAN_SECS", "300"))

# Where the rate history is kept so a restart does not blind the window.
#
# The history lives in a deque, so every restart of this daemon threw away up
# to RATE_WINDOW of samples and the headline fell back to "over 7m" until it
# refilled. That is self-inflicted: on 2026-12-11 this service was restarted
# three times in an evening to deploy fixes to the very line whose window the
# restarts were destroying, and the figure Felix was reading was a 7-minute
# window each time.
#
# Samples are (wall clock, frozen slot, cluster slot) and all three are
# absolute, so they survive a reload unchanged. Nothing here needs to be
# correct for safety: a corrupt or missing file just means starting empty,
# which is what used to happen every time anyway.
RATE_HISTORY_PATH = os.environ.get("RATE_HISTORY_PATH", "/data/solana/log/.telegram-rate-history.json")
# Below this the numbers are still noise, so say "measuring" instead of
# guessing. One settle is ~350 s and replay is uneven across one, so a span
# shorter than this mostly measures where in the settle cycle it landed.
RATE_MIN_SPAN = int(os.environ.get("RATE_MIN_SPAN_SECS", "420"))


def run_start_ts():
    """UTC ISO timestamp from which this unit activation's log lines begin.

    Agave appends to one log across restarts, so anything counted over the
    whole file only ever rises -- that is how nine restarts once read as one
    run making progress for three hours. Every log-derived field has to be
    bounded to the current run.

    The anchor is **systemd's** activation time, not a line in the log, and
    that is the fix for a worse version of the same bug. This used to grep the
    tail for `Starting validator with` and treat "not found" as "no restart
    inside the window, so the whole window is current". On 2026-12-05 at
    07:26 that assumption inverted itself: the store had just been wiped for a
    re-bootstrap, the old run's start line was far outside the 400 MB window,
    and the new validator had not logged its own start line yet -- it appeared
    at 07:27:02, 47 seconds later. For those seconds the function returned ""
    and every field was read from the DEAD run, so the bot reported a healthy
    154,834-slot gap and `settles 5 / banks 0 MISMATCH` for a node whose store
    was empty and which was downloading a snapshot. It raised an alarm about
    nothing while hiding what was actually happening.

    systemd knows the activation time the instant the unit starts, needs no
    log scan, and cannot lag the thing it describes. Everything in the log
    after it belongs to this activation, because the previous process is dead
    before the unit activates again.

    Returns "" only when systemd cannot be read at all, and callers must then
    report NOTHING rather than falling back to the unfiltered window -- which
    is the fail-closed half of this fix.
    """
    raw = sh("systemctl show -p ActiveEnterTimestamp --value solana")
    if not raw:
        return ""
    # systemd prints e.g. "Sat 2026-12-05 08:25:35 CET"; let date(1) do the
    # timezone, since the log is in UTC and the unit's timestamp is local.
    iso = sh(f"date -u -d '{raw}' +%Y-%m-%dT%H:%M:%S")
    return iso if re.fullmatch(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}", iso or "") else ""


def run_cmd():
    """Shell pipeline yielding only this activation's lines, or None.

    None means the anchor is unknown. Callers must treat that as "no data",
    never as "all data": reporting the whole window unanchored is precisely
    what produced a confident reading of a dead run.
    """
    ts = run_start_ts()
    if not ts:
        return None
    # String compare on ISO timestamps is chronological. substr skips the "[".
    return (
        f"tail -c {WINDOW} {LOG} 2>/dev/null"
        f" | awk -v t='{ts}' 'substr($0,2,19) >= t'"
    )


def cluster_slot():
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "getSlot"}).encode()
    req = urllib.request.Request(
        CLUSTER_RPC, data=body, headers={"Content-Type": "application/json"}
    )
    try:
        with urllib.request.urlopen(req, timeout=12) as r:
            return int(json.load(r).get("result") or 0)
    except Exception:
        return 0


def meminfo():
    out = {}
    try:
        with open("/proc/meminfo") as f:
            for line in f:
                k, _, v = line.partition(":")
                try:
                    out[k] = int(v.split()[0]) / 1048576.0
                except (ValueError, IndexError):
                    continue
    except Exception:
        pass
    return out


def arcstats():
    """Parse arcstats, skipping its two header lines.

    Per-line try, not one around the loop: arcstats opens with a version line
    and a "name type data" header, and `int()` on those threw out of the whole
    loop, so every value came back missing and ARC read as 0.0G.
    """
    out = {}
    try:
        with open("/proc/spl/kstat/zfs/arcstats") as f:
            for line in f:
                p = line.split()
                if len(p) >= 3:
                    try:
                        out[p[0]] = int(p[2])
                    except ValueError:
                        continue
    except Exception:
        pass
    return out


def human(n):
    return f"{n/1e9:.1f}G" if n >= 1e9 else f"{n/1e6:.0f}M"


class Reporter:
    def __init__(self):
        # (t, frozen, cluster) samples, newest last, trimmed to RATE_WINDOW.
        # Rates come from the oldest sample still inside the window, which is
        # what makes them steady enough to act on.
        self.history = collections.deque()
        self._load_history()
        self.prev_arc = None
        # Consecutive polls where the checkpoint and the newest loadable bank
        # disagree. One or two is the normal post-settle window; a run of them
        # is the state a node cannot restart from.
        self.incoherent_for = 0
        # When `bank frozen` last CHANGED, not when it was last read -- the
        # log keeps reporting the same slot forever once replay is dead, which
        # is exactly what made the failure invisible.
        self.frozen_val = None
        self.frozen_at = None
        # Replay rate is NOT the gap-closing rate. The cluster was measured at
        # 4.67 slots/s on 2026-12-05 -- not the 2.5 an earlier version of this
        # comment assumed -- so a node replaying at 8.7 closes at only 4.0, and
        # one replaying at 5.5 closes at 0.8. Both numbers are reported because
        # they answer different questions: the closing rate says when the gap
        # ends, and the replay rate says whether the node is winning votor's
        # ~400 ms race at all. A node replaying BELOW the cluster rate never
        # catches up however long it runs.

    def _load_history(self):
        """Restore the rate window from the last run. Best-effort by design."""
        try:
            with open(RATE_HISTORY_PATH) as f:
                raw = json.load(f)
            now = time.time()
            for item in raw:
                t, frozen, cl = float(item[0]), int(item[1]), int(item[2])
                # Drop anything already outside the window, and anything from
                # the future, which means the clock moved.
                if 0 <= now - t <= RATE_WINDOW:
                    self.history.append((t, frozen, cl))
            # A frozen slot that goes backwards means the validator restarted
            # while this daemon was down; the live code clears on that too, but
            # a reloaded run should never start from a discontinuity.
            for a, b in zip(self.history, list(self.history)[1:]):
                if b[1] < a[1]:
                    self.history.clear()
                    break
        except Exception:
            self.history.clear()

    def _save_history(self):
        try:
            tmp = RATE_HISTORY_PATH + ".tmp"
            with open(tmp, "w") as f:
                json.dump([[t, frozen, cl] for (t, frozen, cl) in self.history], f)
            os.replace(tmp, RATE_HISTORY_PATH)
        except Exception:
            pass

    def collect(self):
        m = {}
        m["active"] = sh("systemctl is-active solana") or "unknown"
        pid = sh("systemctl show solana -p MainPID --value")
        m["uptime"] = sh(f"ps -o etime= -p {pid} 2>/dev/null | tr -d ' '") if pid not in ("", "0") else ""

        # bootstrap, if one is running -- the node is not up yet and the
        # interesting numbers are different
        m["phase"] = sh(f"sed -n 's/^phase=//p' {STORE}/follower-up.state 2>/dev/null")
        m["bootstrapping"] = bool(sh("pgrep -x follower-up"))
        # boot-follower is alive for the whole boot path -- the staleness
        # decision, the fetch, and the handover -- so it is the signal that
        # covers the gap between "unit started" and "follower-up running".
        m["booting"] = bool(sh("pgrep -x boot-follower"))
        if m["bootstrapping"]:
            m["extracted"] = sh("du -s /data/solana/follower-up-extracted 2>/dev/null | cut -f1")
            m["buckets"] = sh("du -s /data/solana/follower-up-extracted.buckets 2>/dev/null | cut -f1")
            m["storesz"] = sh(f"du -s {STORE} 2>/dev/null | cut -f1")
        # At least one partial, not exactly one, and the NEWEST of them.
        #
        # `== "1"` was wrong in a way that showed nothing rather than showing
        # something wrong, which is why it survived. An interrupted fetch
        # leaves its partial behind, so `remote/` legitimately holds a stale
        # `tmp-` file beside the live one: blockchain3 carried a 95.8 GB
        # partial from 2026-12-08 for three days, so the count was 2, the test
        # was false, and the bot reported NO fetch at all while a 116 GB
        # download sat at 91%. The one state the fetch line exists for was the
        # one state it could not report.
        #
        # The size had the same shape of bug one line down: `awk` printed one
        # field per matching file, so with two partials `m["dl"]` was
        # "95811087686 106064194930" and `int()` raised -- landing in the
        # except branch that prints no figure. Relaxing the count alone would
        # have swapped a missing line for a figureless one.
        # Presence is not activity, so the partial must also be WARM.
        #
        # A completed or abandoned fetch leaves its partial behind for as long
        # as nobody sweeps it up, and the old test keyed on existence alone --
        # so blockchain2, which finished fetching at 09:23 and had been
        # replaying for an hour and a half, still had one 97.9 GB tmp- file and
        # would have been reported as "fetching archive: 91.1 GB". Counting
        # exactly one partial is what hid that: the false positive needed one
        # file and blockchain3's missing line needed two, so the same line was
        # wrong in both directions at once on the two hosts.
        #
        # `gap-watchdog` already solved this and the primitive is borrowed from
        # it: a fetch that is running writes every few seconds, so a partial
        # untouched for FETCH_QUIET_SECS is not a fetch. The same test also
        # makes a hung download stop claiming to be one.
        live = sh(
            f"find {ARCHIVES} -maxdepth 1 -name 'tmp-snapshot-*'"
            f" -newermt '-{FETCH_QUIET_SECS} seconds' -printf '%T@ %p\\n' 2>/dev/null"
            " | sort -rn | head -1 | cut -d' ' -f2-"
        )
        m["fetching"] = bool(live)
        if m["fetching"]:
            m["dl"] = sh(f"stat -c %s '{live}' 2>/dev/null")

        # Fail closed when the run cannot be anchored. Reading the window
        # unanchored is exactly how a dead run was reported as healthy at
        # 07:26 on 2026-12-05; "unknown" is the honest answer and the render
        # says so instead of inventing numbers.
        run = run_cmd()
        m["anchored"] = run is not None

        def logsh(pipeline, default=""):
            return sh(f"{run} | {pipeline}") if run else default

        m["frozen"] = logsh("grep -oE 'bank frozen: [0-9]+' | tail -1 | awk '{print $3}'")
        m["replaystage"] = logsh("grep -c 'ReplayStage has started'") == "1"
        m["settles"] = logsh("grep -c 'settled through slot'") or ("0" if run else "")
        m["lost"] = logsh("grep -c 'lost a write'") or ("0" if run else "")
        m["mismatch"] = logsh("grep -ciE 'bank hash mismatch'") or ("0" if run else "")
        m["grown"] = logsh("grep -cF 'grew to'") or ("0" if run else "")
        m["ramfull"] = logsh("grep -cF 'RAM tier full'") or ("0" if run else "")
        m["banks"] = sh(f"ls -1 {BANKS} 2>/dev/null | grep -cE '^[0-9]+$'") or "0"
        newest = sh(f"ls -1 {BANKS} 2>/dev/null | grep -E '^[0-9]+$' | sort -n | tail -1")
        m["newest_bank"] = newest
        m["bootable"] = bool(newest) and os.path.exists(f"{BANKS}/{newest}/fastboot_version")
        # No herestring: subprocess(shell=True) runs /bin/sh, not bash.
        m["checkpoint"] = sh(
            f"/data/solana/bin/store-meta --store {STORE} 2>/dev/null"
            " | grep -oE 'checkpoint_slot *[0-9]+' | grep -oE '[0-9]+'"
        )

        last = logsh("grep -oE 'flushed [0-9]+ records through slot [0-9]+ in [0-9.]+s \\([0-9.]+ us/record' | tail -1")
        mm = re.search(r"flushed (\d+) records through slot (\d+) in ([\d.]+)s \(([\d.]+) us", last or "")
        m["settle"] = (mm.group(1), mm.group(2), float(mm.group(3)), float(mm.group(4))) if mm else None

        mi = meminfo()
        m["avail"] = mi.get("MemAvailable", 0)
        m["swapfree"] = mi.get("SwapFree", 0)
        a = arcstats()
        m["arc"] = a.get("size", 0) / 2**30
        hits, misses = a.get("demand_data_hits", 0), a.get("demand_data_misses", 0)
        if self.prev_arc:
            dh, dm = hits - self.prev_arc[0], misses - self.prev_arc[1]
            m["arc_hit"] = 100.0 * dh / (dh + dm) if (dh + dm) > 0 else None
        else:
            m["arc_hit"] = None
        self.prev_arc = (hits, misses)

        m["rss"] = sh("ps -eo rss,comm --sort=-rss | awk 'NR>1 && NR<6 {printf \"%s:%.1f \", $2, $1/1048576}'")
        m["disk"] = sh("df -h /data/solana | tail -1 | awk '{print $3\" used, \"$4\" free\"}'")

        cl = cluster_slot()
        m["cluster"] = cl
        if m["active"] != "active":
            # The log still holds the last run's "bank frozen" lines, and
            # reporting a gap from them makes a stopped node look like a
            # running one losing ground.
            m["frozen"] = ""
            self.history.clear()
        if m["frozen"].isdigit() and cl:
            frozen = int(m["frozen"])
            m["gap"] = cl - frozen
            now = time.time()
            # A restart replays from the store's checkpoint, which is BEHIND
            # where the dead run had got to, so frozen goes backwards. Spanning
            # that discontinuity would average a negative rate across the
            # restart and report a healthy node as losing ground.
            if self.history and frozen < self.history[-1][1]:
                self.history.clear()
            self.history.append((now, frozen, cl))
            while len(self.history) > 1 and now - self.history[0][0] > RATE_WINDOW:
                self.history.popleft()
            self._save_history()
            t0, f0, c0 = self.history[0]
            span = now - t0
            m["span"] = span
            if span >= RATE_MIN_SPAN:
                m["rate"] = (frozen - f0) / span
                m["cluster_rate"] = (cl - c0) / span
                m["closing"] = m["rate"] - m["cluster_rate"]
                # The gap's actual change over the window. This is the robust
                # number: `closing` is a difference of two similar rates, so
                # its relative error is huge, while this is just one gap minus
                # another and cannot swing. When the two disagree, believe this.
                m["gap_delta"] = (c0 - f0) - m["gap"]
                # Oldest sample still inside the short window. The deque is in
                # time order, so the first one that qualifies is the oldest.
                for (ts, fs, cs) in self.history:
                    if now - ts <= RATE_SHORT_WINDOW:
                        sspan = now - ts
                        if sspan >= RATE_SHORT_MIN_SPAN:
                            m["short_span"] = sspan
                            m["short_rate"] = (frozen - fs) / sspan
                            m["short_closing"] = m["short_rate"] - (cl - cs) / sspan
                            m["short_gap_delta"] = (cs - fs) - m["gap"]
                        break
                if m["closing"] > 0 and m["gap"] > 0:
                    m["eta_h"] = m["gap"] / m["closing"] / 3600

        # Replay stall. Only meaningful once ReplayStage is up and no
        # bootstrap is running: during a bootstrap there is legitimately no
        # bank being frozen at all, and flagging that would cry wolf for an
        # hour and a half on every re-bootstrap.
        # `rate`, `cluster_rate`, `closing`, `eta_h` and `span` are all set
        # together above, from one windowed history, so they can never
        # disagree with each other the way two independently-sampled numbers
        # did.
        m.setdefault("rate", None)

        m["stall"] = None
        if m["active"] == "active" and m["replaystage"] and not m["bootstrapping"]:
            now = time.time()
            if m["frozen"].isdigit():
                if m["frozen"] != self.frozen_val:
                    self.frozen_val, self.frozen_at = m["frozen"], now
                elif self.frozen_at is not None:
                    m["stall"] = now - self.frozen_at
        else:
            self.frozen_val = self.frozen_at = None
        return m

    def render(self, m):
        L = []
        stalled = m.get("stall") is not None and m["stall"] >= REPLAY_STALL_SECS
        bad = m["lost"] != "0" or m["mismatch"] != "0" or stalled
        mark = "⛔" if bad else ("✅" if m["active"] == "active" else "⚠️")
        L.append(f"{mark} <b>{node_label()}</b>  <b>{m['active']}</b>" + (f"  up {m['uptime']}" if m["uptime"] else ""))
        if stalled:
            # First line after the header on purpose. Everything below it --
            # slot, gap, settles -- can look entirely healthy while this is
            # true, which is the trap it exists to spring.
            L.append(
                f"⛔ <b>REPLAY STALLED {int(m['stall'] // 60)}m</b> — no bank frozen past "
                f"{m['frozen']}, shreds still arriving. The node will look healthy from "
                f"outside. Restart it before the gap outgrows a restart."
            )

        if m["fetching"]:
            try:
                L.append(f"⬇️ fetching archive: {int(m['dl'])/2**30:.1f} GB")
            except Exception:
                L.append("⬇️ fetching archive")
        if not m.get("anchored"):
            # Say it, rather than printing numbers from an unknown run. The
            # alternative was a confident 154,834-slot gap belonging to a run
            # that had already been wiped.
            L.append("\u26a0\ufe0f cannot anchor this run (systemd gave no "
                     "activation time) \u2014 log-derived figures withheld")
        if m.get("booting") and not m["bootstrapping"]:
            # boot-follower is up but follower-up is not: the staleness
            # decision or the fetch. The node is not running, whatever the
            # unit says, so nothing below describes a replaying validator.
            L.append("\U0001f6e0 booting (boot-follower: deciding or fetching)")
        if m["bootstrapping"]:
            def g(k):
                try:
                    return f"{int(m.get(k,'0'))/1048576:.0f}G"
                except Exception:
                    return "?"
            L.append(f"\U0001f528 bootstrapping ({m['phase'] or '?'})  extracted {g('extracted')}  buckets {g('buckets')}  store {g('storesz')}")
        elif m["phase"]:
            L.append(f"store phase: {m['phase']}  checkpoint {m['checkpoint'] or '?'}")

        if m.get("gap") is not None:
            line = f"\U0001f4cd slot {m['frozen']}  cluster {m['cluster']}  <b>gap {m['gap']:,}</b>"
            L.append(line)
            if m.get("rate") is not None:
                mins = int(m["span"] / 60)
                d = m["closing"]
                # Say it once, in the words, with a POSITIVE magnitude.
                #
                # This used to read `↗️ losing <b>-0.61</b>`, which is wrong
                # twice. The arrows described what the GAP was doing -- down
                # for a shrinking gap -- while the words describe what the
                # NODE is doing, so a losing node got an up arrow and looked
                # like good news. And `{d:+.2f}` printed a sign next to a word
                # that already carries it, so "losing -0.61" literally says
                # losing a negative amount, i.e. gaining.
                #
                # ✅ / ⛔️ are what the rest of this file already uses for good
                # and bad, and they cannot be read as a direction.
                if d > 0.3:
                    trend = f"✅ closing <b>{d:.2f}</b> slot/s"
                elif d < -0.3:
                    trend = f"⛔️ losing <b>{abs(d):.2f}</b> slot/s"
                else:
                    trend = f"➡️ holding (<b>{abs(d):.2f}</b> slot/s)"
                rate_line = (
                    f"   <b>{m['rate']:.1f} slot/s</b> vs cluster {m['cluster_rate']:.1f}"
                    f"  {trend}"
                )
                if m.get("gap_delta") is not None:
                    rate_line += f"  gap <b>{-m['gap_delta']:+,}</b>"
                rate_line += f"  <i>over {mins}m</i>"
                # Only worth a second line when the long window actually saw
                # more than the short one. While this daemon is young they are
                # the same span, and printing both said the identical thing
                # twice -- which is how Felix found it.
                if (m.get("short_rate") is not None
                        and m["span"] - m["short_span"] >= RATE_SHORT_MIN_SPAN):
                    sd = m["short_closing"]
                    if sd > 0.3:
                        strend = f"✅ closing <b>{sd:.2f}</b>"
                    elif sd < -0.3:
                        strend = f"⛔️ losing <b>{abs(sd):.2f}</b>"
                    else:
                        strend = f"➡️ holding (<b>{abs(sd):.2f}</b>)"
                    rate_line += (
                        f"\n   ↳ <i>last {int(m['short_span'] / 60)}m</i>: "
                        f"<b>{m['short_rate']:.1f} slot/s</b>  {strend}"
                        f"  gap <b>{-m['short_gap_delta']:+,}</b>"
                    )
                if m.get("eta_h") is not None:
                    rate_line += f"  ⏱ ~{m['eta_h']:.1f}h to tip"
                L.append(rate_line)
            elif m.get("span") is not None:
                L.append(f"   measuring the rate — {int(m['span'] / 60)}m of "
                         f"{int(RATE_MIN_SPAN / 60)}m needed")
        elif m["replaystage"] and m["active"] == "active":
            L.append("\U0001f4cd ReplayStage up, no bank frozen yet")
        elif m["active"] != "active" and m["cluster"]:
            L.append(f"\U0001f4cd not running \u2014 cluster {m['cluster']}, store at {m['checkpoint'] or '?'}")

        # The invariant is checkpoint == newest LOADABLE bank, which is what
        # `follower-up` refuses to start without. It is NOT settles == banks,
        # which this compared until 2026-12-05 and which cannot hold: `banks`
        # counts the bank snapshots Agave RETAINS on disk, so it sits at the
        # retention limit forever (16, spaced 3,000 apart), while `settles`
        # counts log events and climbs all run. The check reported
        # "13 / 16 MISMATCH" on a node whose checkpoint and newest bank were
        # both 477725974 and bootable -- a false alarm about the one invariant
        # that was actually fine.
        #
        # A brief inequality is normal, not a fault: the seam commits MDBX and
        # ABS writes the bank just afterwards, so for a few seconds after each
        # settle the checkpoint leads. That window is the race
        # `restart-when-coherent` waits out. So this alarms only once the
        # inequality persists across polls.
        cp, nb = m.get("checkpoint") or "", m.get("newest_bank") or ""
        if not m.get("anchored"):
            inv = "⚠️ not anchored"
        elif not cp or not nb:
            inv = "⚠️ no checkpoint or no bank yet"
        elif cp == nb and m.get("bootable"):
            self.incoherent_for = 0
            inv = "✅ checkpoint == newest bank"
        else:
            self.incoherent_for += 1
            where = "ahead of" if cp.isdigit() and nb.isdigit() and int(cp) > int(nb) else "behind"
            if self.incoherent_for >= 3:
                inv = f"⛔ checkpoint {cp} is {where} the newest bank {nb} ({self.incoherent_for} polls)"
            else:
                inv = f"⚠️ settling — checkpoint {cp} {where} bank {nb}"

        L.append(f"\U0001f4be {inv}  <i>({m['settles']} settles, {m['banks']} banks retained)</i>" +
                 (f"  newest {m['newest_bank']}" + (" bootable" if m["bootable"] else " <b>NOT bootable</b>") if m["newest_bank"] else ""))

        if m["settle"]:
            recs, slot, secs, us = m["settle"]
            L.append(f"⏱ last settle: {int(recs):,} recs in {secs:.0f}s  <b>{us:.0f} µs/rec</b>  (store blocked that long)")

        flags = []
        if m["lost"] != "0":
            flags.append(f"<b>lost writes {m['lost']}</b>")
        if m["mismatch"] != "0":
            flags.append(f"<b>hash mismatches {m['mismatch']}</b>")
        if m["grown"] != "0":
            flags.append(f"index grown {m['grown']}")
        if m["ramfull"] != "0":
            flags.append(f"ram-full {m['ramfull']}")
        L.append("\U0001f6a8 " + ("  ".join(flags) if flags else "lost 0  mismatch 0"))

        arc = f"ARC {m['arc']:.1f}G"
        if m.get("arc_hit") is not None:
            arc += f" hit {m['arc_hit']:.1f}%"
        L.append(f"\U0001f9e0 avail {m['avail']:.0f}G  swapfree {m['swapfree']:.0f}G  {arc}")
        if m["rss"]:
            L.append(f"\U0001f4ca {m['rss'].strip()}")
        L.append(f"\U0001f4bd {m['disk']}")
        L.append(f"<i>{time.strftime('%H:%M:%S', time.gmtime())} UTC</i>")
        return "\n".join(L)


def node_label():
    """Which node a message is about.

    Two nodes can share one bot token. Telegram serialises only `getUpdates`
    and webhooks, and this script calls `getUpdates` solely to discover a chat
    id when TELEGRAM_CHAT_ID is unset -- so several senders on one token are
    fine, and pinning TELEGRAM_CHAT_ID avoids that call entirely.

    What is not fine is two nodes posting identical-looking reports. Before
    this existed the messages were anonymous, so with a second node there was
    no way to tell which one was behind. Every message now leads with
    NODE_LABEL, or the hostname when it is unset.
    """
    return os.environ.get("NODE_LABEL") or socket.gethostname()


def msg_id_path():
    return os.environ.get("MSG_ID_FILE", "/var/lib/solana-telegram/msg_id")


def cached_msg_id():
    """The message this node has been editing, across restarts.

    EDIT_IN_PLACE keeps one message per node updating rather than posting a new
    one every tick, but the id lived only in memory: a restart orphaned the old
    message and started another, so a chat accumulated a dead status block per
    restart. With two nodes in one chat that gets confusing fast.
    """
    try:
        with open(msg_id_path()) as f:
            return int(f.read().strip())
    except Exception:
        return None


def remember_msg_id(mid):
    try:
        os.makedirs(os.path.dirname(msg_id_path()), exist_ok=True)
        with open(msg_id_path(), "w") as f:
            f.write(str(mid))
    except Exception as e:
        print(f"could not cache message id: {e}", file=sys.stderr)


def chat_id_path():
    return os.environ.get("CHAT_ID_FILE", "/var/lib/solana-telegram/chat_id")


def cached_chat_id():
    try:
        with open(chat_id_path()) as f:
            v = f.read().strip()
            return v or None
    except Exception:
        return None


def cache_chat_id(chat):
    path = chat_id_path()
    try:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(str(chat))
        os.chmod(path, 0o600)
    except Exception as e:
        print(f"could not cache chat id: {e}", file=sys.stderr)


def discover_chat_id(token):
    """Read the chat id off the most recent update.

    Telegram will not let a bot message someone who has not written to it
    first, so there is always a /start to read. Updates are kept about 24
    hours, which is why the result is cached rather than looked up each time.

    Takes the NEWEST update, so if several people have written, the last one
    wins -- set TELEGRAM_CHAT_ID explicitly to pin a specific chat.
    """
    try:
        res = tg(token, "getUpdates", {"limit": 100, "timeout": 0})
    except Exception as e:
        print(f"getUpdates failed: {e}", file=sys.stderr)
        return None
    for upd in reversed(res.get("result") or []):
        for key in ("message", "edited_message", "channel_post", "my_chat_member"):
            chat = (upd.get(key) or {}).get("chat") or {}
            if chat.get("id") is not None:
                kind = chat.get("type", "?")
                who = chat.get("title") or chat.get("username") or chat.get("first_name") or ""
                print(f"discovered chat id {chat['id']} ({kind}{' ' + who if who else ''})",
                      file=sys.stderr)
                return chat["id"]
    return None


def resolve_chat_id(token):
    """Explicit setting, then cache, then discovery."""
    explicit = os.environ.get("TELEGRAM_CHAT_ID", "").strip()
    if explicit:
        return explicit
    cached = cached_chat_id()
    if cached:
        return cached
    found = discover_chat_id(token)
    if found is not None:
        cache_chat_id(found)
        return str(found)
    return None


def tg(token, method, params):
    data = urllib.parse.urlencode(params).encode()
    req = urllib.request.Request(f"{API}/bot{token}/{method}", data=data)
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.load(r)


def main():
    token = os.environ.get("TELEGRAM_BOT_TOKEN", "")
    interval = int(os.environ.get("INTERVAL", "60"))
    # Defaults ON: a message a minute is 1440 a day, and one that updates in
    # place says the same thing without the thread.
    edit = os.environ.get("EDIT_IN_PLACE", "1") != "0"
    dry = "--dry-run" in sys.argv

    if "--get-chat-id" in sys.argv:
        if not token:
            print("TELEGRAM_BOT_TOKEN must be set", file=sys.stderr)
            return 2
        chat = resolve_chat_id(token)
        if chat is None:
            print("no chat id yet -- press /start in the chat, then run this again",
                  file=sys.stderr)
            return 1
        print(chat)
        return 0

    if not dry and not token:
        print("TELEGRAM_BOT_TOKEN must be set "
              "(or pass --dry-run to print instead of send)", file=sys.stderr)
        return 2

    chat = None if dry else resolve_chat_id(token)

    r = Reporter()
    msg_id = cached_msg_id() if edit else None
    # Two samples before the first send, so the rate has something to measure
    # against instead of reporting a meaningless 0.
    r.collect()
    if dry:
        time.sleep(2)
        print(r.render(r.collect()))
        return 0

    while True:
        try:
            if not chat:
                # Nothing to send to yet. Keep looking rather than exiting, so
                # the unit can be enabled before the /start is pressed.
                chat = resolve_chat_id(token)
                if not chat:
                    print("waiting for /start in the chat...", file=sys.stderr)
                    time.sleep(interval)
                    continue
            text = r.render(r.collect())
            if edit and msg_id:
                try:
                    tg(token, "editMessageText", {"chat_id": chat, "message_id": msg_id,
                                                  "text": text, "parse_mode": "HTML"})
                except urllib.error.HTTPError as e:
                    # Say why, and send a replacement in the SAME tick.
                    #
                    # This used to swallow the error and skip the send, so a
                    # persistent edit failure looked identical to edit-in-place
                    # simply not working, logged nothing, and produced a new
                    # message every other minute. Telegram's reason matters:
                    # "message is not modified" is benign, "message to edit not
                    # found" means start a new one, and anything else is real.
                    try:
                        body = e.read().decode()[:200]
                    except Exception:
                        body = ""
                    print(f"edit failed ({e.code}): {body}", file=sys.stderr)
                    if "message is not modified" in body:
                        pass  # nothing changed this tick; keep the same message
                    else:
                        msg_id = None
                        res = tg(token, "sendMessage",
                                 {"chat_id": chat, "text": text, "parse_mode": "HTML",
                                  "disable_notification": "true"})
                        msg_id = res.get("result", {}).get("message_id")
                        remember_msg_id(msg_id)
                        print(f"sent replacement message {msg_id}", file=sys.stderr)
            else:
                res = tg(token, "sendMessage", {"chat_id": chat, "text": text,
                                                "parse_mode": "HTML",
                                                "disable_notification": "true"})
                if edit:
                    msg_id = res.get("result", {}).get("message_id")
                    remember_msg_id(msg_id)
                    print(f"editing message {msg_id} from now on", file=sys.stderr)
        except Exception as e:
            print(f"send failed: {e}", file=sys.stderr)
        time.sleep(interval)


if __name__ == "__main__":
    sys.exit(main())

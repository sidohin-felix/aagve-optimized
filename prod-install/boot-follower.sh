#!/usr/bin/env bash
# Bring the node up from whatever state it is in, including nothing at all.
#
# This is the unit's ExecStart. It replaces
#
#   ExecStart=/data/solana/bin/follower-up /data/solana/config.json
#
# and in the ordinary case does exactly what that did: hand straight over to
# `follower-up`, which extracts, bootstraps and execs the validator. The only
# thing it adds is the one step `follower-up` refuses to do -- fetch a snapshot
# archive when there is not one -- because that single gap is what turned a
# re-bootstrap into twenty manual steps out of `dist/DEPLOY.md`.
#
# Three paths, decided from facts on disk rather than from a flag:
#
#   store has a checkpoint   -> exec follower-up. Unchanged behaviour.
#   no checkpoint, archive   -> exec follower-up. It bootstraps from it.
#   no checkpoint, no archive-> fetch one, then exec follower-up.
#
# It is ExecStart and not ExecStartPre on purpose: ExecStartPre is bound by
# TimeoutStartSec, which defaults to 90 seconds and would kill a three-hour
# fetch at the ninety-second mark.
#
# Safety, in order of how much each would cost if it were wrong:
#
#   1. It never fetches when the store has a checkpoint. The trigger is a
#      checkpoint read out of the store, never "the directory looks empty".
#      A store with data is handed to follower-up untouched.
#   2. It never runs while a validator is running.
#   3. It counts its own attempts in a state file and gives up, so a fetch that
#      fails forever cannot re-download 134 GB on every restart. `Restart=on-
#      failure` plus `0048` makes that a real risk rather than a theoretical
#      one.
#   4. It never bootstraps from an archive too far behind the tip to catch up
#      -- checked both on what it finds on disk and on what it downloads, since
#      a bootstrap costs ~85 minutes and a stale one produces a node that never
#      recovers.
#   5. It strips every AGAVE_STATE_STORE_* variable before the fetch. The unit
#      sets them through EnvironmentFile, and a fetch that sees them creates a
#      store and writes pre-bootstrap records into the one follower-up is about
#      to load -- those get hashed with the archive's and the load fails its
#      checksum.
#
# Run with --check to see which path it would take and change nothing.
set -uo pipefail

CONFIG=/data/solana/config.json
CHECK=0
for a in "$@"; do
  case "$a" in
    --check) CHECK=1 ;;
    -*) echo "unknown flag: $a" >&2; exit 2 ;;
    *) CONFIG=$a ;;
  esac
done

BIN=${BIN:-/data/solana/bin}
# How many fetch attempts before giving up and letting the unit stay failed.
MAX_FETCH_ATTEMPTS=${MAX_FETCH_ATTEMPTS:-3}
# Hard ceiling on one fetch, in seconds. A mainnet full archive is ~134 GB.
FETCH_TIMEOUT=${FETCH_TIMEOUT:-14400}
# How long after the full archive lands to keep waiting for the incremental.
# It is worth waiting for: it carries the store tens of thousands of slots
# closer to the tip, and `follower-up` pairs it on Agave's own rule.
INCREMENTAL_GRACE=${INCREMENTAL_GRACE:-900}
POLL=${POLL:-15}

say() { echo "boot-follower [$1] ${*:2}"; }
die() { say fatal "${*}"; exit 1; }

test -s "$CONFIG" || die "no config at $CONFIG"
command -v python3 >/dev/null || die "python3 is required to read $CONFIG"

# Every path comes out of the config, so there is nothing to keep in step by
# hand and nothing that silently points at the wrong host's layout.
# Four lines, read with sed rather than `mapfile`: mapfile needs bash 4 and
# the box this was developed on has 3.2, so using it would have meant the
# decision logic could not be tested anywhere but production.
CFG_OUT=$(python3 -I -c '
import json, sys
d = json.load(open(sys.argv[1]))
print(d["shadow"]["store_path"])
print(d["shadow"]["snapshot_archives_dir"])
print(d["validator"]["accounts"])
print(d["validator"]["snapshots"])
print(d["validator"].get("log", ""))
' "$CONFIG") || die "could not read $CONFIG"
STORE=$(printf '%s\n' "$CFG_OUT" | sed -n 1p)
ARCHIVES=$(printf '%s\n' "$CFG_OUT" | sed -n 2p)
ACCOUNTS=$(printf '%s\n' "$CFG_OUT" | sed -n 3p)
SNAPSHOTS=$(printf '%s\n' "$CFG_OUT" | sed -n 4p)
VLOG=$(printf '%s\n' "$CFG_OUT" | sed -n 5p)
[ -n "$STORE" ] && [ -n "$ARCHIVES" ] || die "config is missing shadow.store_path or shadow.snapshot_archives_dir"
STATE=$STORE/boot-follower.state

# --- the three facts the decision rests on --------------------------------

# A checkpoint, read from the store itself. This is the guard that stops an
# accidental re-bootstrap: no checkpoint means there is genuinely nothing to
# lose, and anything else is handed over untouched.
checkpoint() {
  [ -x "$BIN/store-meta" ] || return 1
  # The value must be a NUMBER. `store-meta` prints `checkpoint_slot ABSENT`
  # for a store that has none -- including one being loaded right now -- and
  # taking field two unconditionally read the string "ABSENT" as a checkpoint,
  # so a genuinely empty store looked bootstrapped and the fetch never ran.
  # Found by `--check` against a real host; no fixture had produced ABSENT.
  "$BIN/store-meta" --store "$STORE" 2>/dev/null \
    | awk '/checkpoint_slot/{if ($2 ~ /^[0-9]+$/) {print $2; found=1}} END{exit !found}'
}

# A COMPLETE full archive -- the NEWEST one, when there is more than one.
# `tmp-` prefixed files are downloads in flight and are deliberately not
# counted.
#
# The sort is the point. `head -1` returned the lexicographically first name,
# and two complete fulls side by side is the ordinary state while Agave
# replaces a stale snapshot with a nearer one, so the old form handed back the
# archive being replaced rather than the replacement. On 2026-12-16 a follower
# held snapshot-481997369 and was 43.3 GB into tmp-snapshot-482197513; had that
# download been allowed to finish, this function would still have returned
# 481997369 and the node would have bootstrapped 200,000 slots behind anyway.
#
# Field two of the name is the slot, and base58 has no `-`, so `-t-` splits it
# cleanly and the grep above already guarantees the shape.
full_archive() {
  ls -1 "$ARCHIVES" 2>/dev/null \
    | grep -E '^snapshot-[0-9]+-[A-Za-z0-9]+\.tar\.zst$' \
    | sort -t- -k2,2n | tail -1
}

# The newest incremental, by its own slot -- field four, after `incremental`,
# `snapshot` and the base slot. Newest is not the same as usable: `landing_slot`
# still decides whether it pairs with the full, and an incremental based on an
# older full is not state this node can reach.
incremental_archive() {
  ls -1 "$ARCHIVES" 2>/dev/null \
    | grep -E '^incremental-snapshot-[0-9]+-[0-9]+-[A-Za-z0-9]+\.tar\.zst$' \
    | sort -t- -k4,4n | tail -1
}

# A download that is actually progressing, as opposed to one Agave abandoned
# when it found a nearer snapshot. On 2026-12-04 a stranded 586 KB tmp- file
# with no open handle sat in this directory and would have blocked the
# "nothing in flight" test indefinitely, so size alone is not the test and
# neither is the name: ask whether anything holds the file open.
live_download() {
  local f
  for f in "$ARCHIVES"/tmp-*; do
    [ -e "$f" ] || continue
    if command -v lsof >/dev/null && [ "$(lsof -t "$f" 2>/dev/null | wc -l)" -gt 0 ]; then
      return 0
    fi
  done
  return 1
}

# The slot a full archive carries, from its own name.
archive_slot() {
  printf '%s' "$1" | sed -nE 's/^snapshot-([0-9]+)-.*$/\1/p'
}

# Where the archives on disk would actually land the store.
#
# NOT the full archive's slot, when an incremental pairs with it. Agave
# downloads the newest full snapshot it can find and an incremental on top --
# this morning blockchain2 pulled full@477589692 while the tip was 477672564,
# 83,000 slots apart -- and `follower-up` applies both, so the store lands at
# the INCREMENTAL's slot. Judging staleness by the full archive alone would
# throw away a pair that lands at the tip and spend two hours re-downloading
# the same thing.
#
# The incremental only counts if it pairs: its base must be the full archive's
# slot, which is Agave's own rule and the one `follower-up` uses. An orphaned
# incremental from an older full is not state this node can reach.
landing_slot() {
  local full inc fs base islot
  full=$1; inc=$(incremental_archive)
  fs=$(archive_slot "$full")
  if [ -n "$inc" ]; then
    base=$(printf '%s' "$inc" | sed -nE 's/^incremental-snapshot-([0-9]+)-[0-9]+-.*$/\1/p')
    islot=$(printf '%s' "$inc" | sed -nE 's/^incremental-snapshot-[0-9]+-([0-9]+)-.*$/\1/p')
    if [ -n "$base" ] && [ "$base" = "$fs" ] && [ -n "$islot" ]; then
      printf '%s' "$islot"; return 0
    fi
  fi
  printf '%s' "$fs"
}

# The cluster's current slot, or nothing.
#
# Two endpoints and short timeouts, because this runs on the boot path and a
# slow RPC must not hold a node down. Nothing here is trusted beyond the
# number: a non-numeric answer is no answer.
cluster_tip() {
  local url out
  for url in https://api.mainnet-beta.solana.com https://solana-api.projectserum.com; do
    out=$(curl -s -m 8 -X POST -H 'Content-Type: application/json' \
      -d '{"jsonrpc":"2.0","id":1,"method":"getSlot"}' "$url" 2>/dev/null \
      | sed -nE 's/.*"result":([0-9]+).*/\1/p')
    if [ -n "$out" ]; then printf '%s' "$out"; return 0; fi
  done
  return 1
}

# --- decide ---------------------------------------------------------------

CP=$(checkpoint) && HAVE_CP=1 || HAVE_CP=0
FULL=$(full_archive)

# An archive too old to boot from is worse than no archive at all.
#
# On 2026-12-05 blockchain2's store was emptied by a settle-overrun death, and
# this script did exactly what it was told: it found `snapshot-477464471` on
# disk and spent 78 minutes rebuilding from it. The cluster had passed that
# slot five hours earlier, so the node came up 147,029 slots behind, where
# replay never froze a single bank and repair asked for nothing -- the wedge in
# docs/votor-skips-a-stale-backlog.md. Eighty minutes of work to produce an
# unusable node, and it would have done it again on the next restart.
#
# Agave already makes this judgement with --maximum-local-snapshot-age (2,500
# slots) and we switch it off with no_snapshot_fetch during a bootstrap, so the
# check has to live here instead.
#
# The threshold is not 2,500: a bootstrap takes about 80 minutes, during which
# the cluster moves ~12,000 slots, so even a perfectly fresh archive lands the
# node that far behind and 2,500 would reject every archive including the one
# just downloaded. What the evidence says is that the gap has to be a lot
# bigger than that to be fatal -- blockchain3 came up 108,714 slots behind on
# this same night and replayed forward normally, while blockchain2 at 147,029
# did not -- so the boundary is somewhere between. 25,000 slots (~2.8 hours of
# cluster time) sits well above the unavoidable bootstrap drift and far below
# anything observed to wedge.
MAX_ARCHIVE_AGE_SLOTS=${MAX_ARCHIVE_AGE_SLOTS:-25000}
TIP=""; ASLOT=""; AGE=""; STALE=0
if [ "$HAVE_CP" = 0 ] && [ -n "$FULL" ]; then
  ASLOT=$(landing_slot "$FULL")
  TIP=$(cluster_tip) || TIP=""
  if [ -n "$TIP" ] && [ -n "$ASLOT" ]; then
    AGE=$(( TIP - ASLOT ))
    [ "$AGE" -gt "$MAX_ARCHIVE_AGE_SLOTS" ] && STALE=1
  fi
fi

if [ "$HAVE_CP" = 1 ]; then
  PATH_TAKEN="store has checkpoint $CP -- hand over to follower-up, fetch nothing"
elif [ "$STALE" = 1 ]; then
  PATH_TAKEN="archive $FULL is $AGE slots behind the tip ($TIP), over MAX_ARCHIVE_AGE_SLOTS=$MAX_ARCHIVE_AGE_SLOTS -- discard it and fetch a current one"
elif [ -n "$FULL" ] && [ -z "$TIP" ]; then
  PATH_TAKEN="no checkpoint but archive $FULL is present -- bootstrapping from it WITHOUT an age check, because the cluster slot could not be read"
elif [ -n "$FULL" ]; then
  PATH_TAKEN="no checkpoint but archive $FULL is present and ${AGE:-?} slots behind the tip -- follower-up will bootstrap from it"
else
  PATH_TAKEN="no checkpoint and no archive -- fetch one, then bootstrap"
fi

if [ "$CHECK" = 1 ]; then
  say check "config          $CONFIG"
  say check "store           $STORE"
  say check "archives        $ARCHIVES"
  say check "checkpoint      ${CP:-none}"
  say check "full archive    ${FULL:-none}"
  say check "incremental     $(incremental_archive || echo none)"
  say check "in flight       $(live_download && echo yes || echo no)"
  say check "cluster tip     ${TIP:-unknown}"
  say check "archive lands   ${ASLOT:-n/a} (full $(archive_slot "${FULL:-}"), incremental $(incremental_archive || echo none))"
  say check "archive age     ${AGE:-n/a} slots (limit $MAX_ARCHIVE_AGE_SLOTS)"
  say check "validator log   ${VLOG:-none}"
  say check "attempts so far $(cat "$STATE" 2>/dev/null || echo 0)"
  say check "WOULD: $PATH_TAKEN"
  exit 0
fi

say decide "$PATH_TAKEN"

# Discarding is what makes the fetch path below trigger: it keys off FULL being
# empty. Only the archives go -- the store is already empty on this path, and a
# node with a checkpoint never reaches here.
if [ "$STALE" = 1 ]; then
  pgrep -x agave-validator >/dev/null \
    && die "a validator is running; refusing to delete archives beside it"
  for f in "$ARCHIVES"/snapshot-*.tar.zst "$ARCHIVES"/incremental-snapshot-*.tar.zst; do
    [ -e "$f" ] || continue
    rm -f "$f" && say archive "discarded $(basename "$f")"
  done
  FULL=$(full_archive)
  [ -z "$FULL" ] || die "archives remain after discarding them: $FULL"
fi

# --- the fetch, only when there is nothing to lose ------------------------

if [ "$HAVE_CP" = 0 ] && [ -z "$FULL" ]; then
  pgrep -x agave-validator >/dev/null \
    && die "a validator is already running; refusing to start a fetch beside it"

  mkdir -p "$STORE"
  N=$(( $(cat "$STATE" 2>/dev/null || echo 0) + 1 ))
  echo "$N" > "$STATE"
  [ "$N" -le "$MAX_FETCH_ATTEMPTS" ] || die \
    "fetch attempt $N exceeds MAX_FETCH_ATTEMPTS=$MAX_FETCH_ATTEMPTS; not downloading again. Clear $STATE to reset."
  say fetch "attempt $N of $MAX_FETCH_ATTEMPTS"

  # Clear what an earlier bootstrap left and what must be rebuilt from the
  # archive. A bank snapshot from a previous run sits ABOVE the archive's slot,
  # and the final start has to rebuild the bank at the store's checkpoint or
  # the two disagree and the node will not start.
  rm -rf "${ACCOUNTS:?}"/* "${SNAPSHOTS:?}"/snapshots/* 2>/dev/null
  rm -rf /data/solana/follower-up-extracted /data/solana/follower-up-extracted.incremental 2>/dev/null

  python3 -I -c '
import json, sys
p = sys.argv[1]
d = json.load(open(p))
d["validator"]["no_snapshot_fetch"] = False
json.dump(d, open(p, "w"), indent=2)
' "$CONFIG" || die "could not enable snapshot fetching in $CONFIG"
  say fetch "no_snapshot_fetch=false"

  ARGV=/tmp/argv-boot-fetch.txt
  "$BIN/follower-args" "$CONFIG" > "$ARGV" || die "follower-args failed"
  test -s "$ARGV" || die "follower-args produced nothing"

  # Strip the seam. These come from the unit's EnvironmentFile, so they ARE set
  # here, unlike in a hand-run fetch -- which is the whole reason this needs
  # saying explicitly rather than relying on a shell having none of them.
  say fetch "launching the validator with the seam stripped"
  env -u AGAVE_STATE_STORE_PATH \
      -u AGAVE_STATE_STORE_SERVE \
      -u AGAVE_STATE_STORE_AUTHORITATIVE \
      -u AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS \
      -u AGAVE_STATE_STORE_ACTIVE_ACCOUNTS \
      -u AGAVE_STATE_STORE_RECORD_CAPACITY \
      -u AGAVE_STATE_STORE_REPORT_EVERY \
      "$BIN/fetch-phase-run" "$ARGV" >/dev/null 2>&1 &
  FETCH_PID=$!
  # Where this run's log begins.
  #
  # The validator log is APPEND-ONLY across runs, so the index-build guard
  # below -- which greps it -- was matching lines from previous runs. On
  # 2026-12-05 that killed blockchain2's fetch in its first second: the log
  # held `generate_index` from a run hours earlier, the guard fired before a
  # byte had been downloaded, and the fetch died with "produced no full
  # archive" while the store and archive directory were both empty. The
  # comment above that guard is right that the log is the correct signal and
  # `accounts/` is not; what it missed is that the log has a history.
  #
  # Reading the size now and grepping only past it costs nothing and bounds
  # the guard to this launch. If the log is rotated under us the offset goes
  # stale, `tail -c +N` yields nothing, and the guard simply never fires --
  # which fails toward completing the fetch rather than aborting it, the right
  # direction for a 134 GB download.
  VLOG_AT=0
  [ -n "$VLOG" ] && [ -f "$VLOG" ] && VLOG_AT=$(stat -c %s "$VLOG" 2>/dev/null || echo 0)
  say fetch "watching $VLOG from byte $VLOG_AT"

  # Our own child's pid, never `pgrep -f`: a -f pattern matches this script's
  # own command line and has repeatedly been the bug rather than the fix.
  say fetch "validator pid $FETCH_PID"

  stop_fetch() {
    say fetch "stopping: $1"
    kill -TERM "$FETCH_PID" 2>/dev/null
    for _ in $(seq 1 30); do kill -0 "$FETCH_PID" 2>/dev/null || break; sleep 1; done
    kill -KILL "$FETCH_PID" 2>/dev/null
    wait "$FETCH_PID" 2>/dev/null
  }

  t0=$(date +%s); full_at=0; full_seen=""; replacing=0; done_reason=""
  while :; do
    now=$(date +%s)
    kill -0 "$FETCH_PID" 2>/dev/null || { done_reason="the validator exited on its own"; break; }
    [ $((now - t0)) -lt "$FETCH_TIMEOUT" ] || { stop_fetch "FETCH_TIMEOUT reached"; die "fetch did not finish within ${FETCH_TIMEOUT}s"; }

    F=$(full_archive); I=$(incremental_archive)

    # Both archives complete and nothing still downloading: the good exit.
    if [ -n "$F" ] && [ -n "$I" ] && ! live_download; then
      stop_fetch "full and incremental both complete"; done_reason="paired"; break
    fi
    # Past the point where the fetch phase is cheap. A 25 GB accounts index is
    # the thing this whole fork exists to avoid building.
    #
    # The signal is the LOG, not whether accounts/ has anything in it. Agave
    # populates accounts/ while it unpacks the snapshot, which is an ordinary
    # part of a fetch -- an accounts/ test fires on every healthy run and kills
    # it early. This is the test `fetch-stopper.sh` already used, and copying
    # the shape rather than the intent is how it got re-broken here once.
    if [ -n "$VLOG" ] && [ -f "$VLOG" ] \
       && tail -c +$((VLOG_AT + 1)) "$VLOG" 2>/dev/null \
          | grep -aqE "generate_index|Building accounts index"; then
      stop_fetch "Agave began building its own accounts index"; done_reason="index-build"; break
    fi
    if [ -n "$F" ]; then
      # Measure the grace from the NEWEST full rather than the first one to
      # land. A replacement restarts the clock because an incremental can only
      # pair with the full it is based on, so the wait for one has to begin
      # again when the base changes.
      if [ "$F" != "$full_seen" ]; then
        full_seen=$F; full_at=$now; say fetch "full archive complete: $F"
      fi
      # Never stop on a complete full while another archive is still coming
      # down. Agave re-downloads a snapshot it judges too old -- that is its
      # own `--maximum-local-snapshot-age`, the same judgement as the staleness
      # test in `decide` -- and the replacement is the one worth having.
      #
      # This is the 2026-12-16 wedge. The full landed at 12:45:49Z already
      # ~200,000 slots behind the tip; Agave began fetching 482197513, which
      # was current; the grace expired at 13:00Z and killed that download at
      # 43.3 GB of ~126 GB. The node then spent 85 minutes building a store it
      # could never catch up from, and a plain restart could not undo it
      # because `decide` sees a checkpoint and fetches nothing.
      #
      # The paired exit above has always asked `! live_download`. This exit
      # never did, and with `no_incremental_snapshots` set in the config the
      # paired exit is unreachable -- so this was the only exit that ever ran.
      if live_download; then
        if [ "$replacing" = 0 ]; then
          replacing=1
          say fetch "another archive is still downloading; holding $F rather than stopping on it"
        fi
      else
        if [ "$replacing" = 1 ]; then
          replacing=0
          say fetch "nothing in flight any more; the grace on $F decides from here"
        fi
        if [ $((now - full_at)) -ge "$INCREMENTAL_GRACE" ]; then
          stop_fetch "no incremental ${INCREMENTAL_GRACE}s after the full archive"
          done_reason="full-only"; break
        fi
      fi
    fi
    sleep "$POLL"
  done
  say fetch "done: ${done_reason}"

  python3 -I -c '
import json, sys
p = sys.argv[1]
d = json.load(open(p))
d["validator"]["no_snapshot_fetch"] = True
json.dump(d, open(p, "w"), indent=2)
' "$CONFIG" || die "could not restore no_snapshot_fetch in $CONFIG"
  say fetch "no_snapshot_fetch=true"

  # The fetch phase builds a bank and may write a snapshot of it, at a slot
  # above the archive's. follower-up must rebuild the bank from the archive so
  # the bank and the store's checkpoint are the same slot.
  rm -rf "${ACCOUNTS:?}"/* "${SNAPSHOTS:?}"/snapshots/* 2>/dev/null

  F=$(full_archive)
  [ -n "$F" ] || die "the fetch produced no full archive"
  INC=$(incremental_archive)
  if [ -n "$INC" ]; then
    say fetch "archives: $F + $INC"
  else
    say fetch "archives: $F (no incremental -- the store will start further back)"
  fi

  # The staleness test `decide` applies to an archive found on disk, applied
  # now to the one this fetch just produced.
  #
  # MAX_ARCHIVE_AGE_SLOTS was only ever read before the download, against
  # whatever was already there, so a fetch that came back with a stale archive
  # was accepted without a word. The cost of accepting one is not a wasted
  # download: it is 85 minutes of store building followed by a node that cannot
  # close the gap, and on 2026-12-16 that is exactly what it bought -- the
  # store came up at 481997369 against a tip of 482254330, 256,961 slots behind,
  # and sat there making no progress at all.
  #
  # Dying rather than bootstrapping is deliberate, and it is cheap: $STATE is
  # still in place, so the next start finds the stale archive in `decide`,
  # discards it and fetches again, bounded by MAX_FETCH_ATTEMPTS exactly as a
  # failing download is.
  FSLOT=$(landing_slot "$F")
  FTIP=$(cluster_tip) || FTIP=""
  if [ -n "$FTIP" ] && [ -n "$FSLOT" ]; then
    FAGE=$(( FTIP - FSLOT ))
    if [ "$FAGE" -gt "$MAX_ARCHIVE_AGE_SLOTS" ]; then
      die "the fetch produced $F, which lands the store at $FSLOT -- $FAGE slots behind the tip ($FTIP), over MAX_ARCHIVE_AGE_SLOTS=$MAX_ARCHIVE_AGE_SLOTS. Refusing to spend a bootstrap on it; the next start will discard it and fetch again (attempt $(cat "$STATE" 2>/dev/null || echo '?') of $MAX_FETCH_ATTEMPTS)."
    fi
    say fetch "lands at $FSLOT, $FAGE slots behind the tip ($FTIP), inside MAX_ARCHIVE_AGE_SLOTS=$MAX_ARCHIVE_AGE_SLOTS"
  else
    say fetch "could not read the cluster slot -- bootstrapping from $F WITHOUT an age check"
  fi
  rm -f "$STATE"
fi

# --- about to bootstrap, by either route ----------------------------------
#
# Reached whenever there is no checkpoint, so `follower-up` is about to build
# the store from an archive -- whether this run fetched that archive or found
# it already there. Both cases need the same two things, and doing them only in
# the fetch branch was a real gap: blockchain2 on 2026-12-04 was about to take
# the archive-already-present path with no_snapshot_fetch still false.
#
# `no_snapshot_fetch=true`: Agave re-downloads any local snapshot older than
# --maximum-local-snapshot-age (2500 slots). Leave fetching on and the node
# boots a bank at a NEWER slot than the store's checkpoint, which is the
# mismatch this whole procedure exists to cure.
#
# Clearing accounts/ and snapshots/snapshots/: the bank has to be rebuilt from
# the archive so that the bank and the checkpoint are the same slot. A bank
# snapshot left from an earlier run sits above the archive's slot.
#
# Guarded on HAVE_CP being 0 on purpose. On an ordinary restart the store HAS a
# checkpoint, and accounts/ and the bank snapshots are what the node boots
# from -- clearing them there would turn every restart into a re-bootstrap.
if [ "$HAVE_CP" = 0 ]; then
  python3 -I -c '
import json, sys
p = sys.argv[1]
d = json.load(open(p))
if d["validator"].get("no_snapshot_fetch") is not True:
    d["validator"]["no_snapshot_fetch"] = True
    json.dump(d, open(p, "w"), indent=2)
    print("changed")
' "$CONFIG" | grep -q changed && say prep "no_snapshot_fetch=true (it was not)"
  if [ -n "$(ls -A "$ACCOUNTS" 2>/dev/null)" ] || [ -n "$(ls -A "$SNAPSHOTS/snapshots" 2>/dev/null)" ]; then
    rm -rf "${ACCOUNTS:?}"/* "${SNAPSHOTS:?}"/snapshots/* 2>/dev/null
    say prep "cleared accounts/ and snapshots/snapshots/ so the bank is rebuilt from the archive"
  fi
fi

# --- hand over ------------------------------------------------------------
#
# follower-up extracts, loads the store, verifies it against the checksum in
# the archive's filename, and execs the validator. exec so that the validator
# is the unit's main process and ExecStop reaches it: a graceful stop is what
# writes the final fastboot bank snapshot, and without it the store ends up
# ahead of every bank a restart could load.
say boot "exec follower-up"
exec "$BIN/follower-up" "$CONFIG"

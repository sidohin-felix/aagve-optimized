#!/bin/bash
# Restart the node only at a moment when restarting is cheap.
#
# `follower-up` refuses to start when the store's checkpoint is not EQUAL to the
# newest *loadable* bank snapshot, and rebuilds from the archive instead: eighty
# minutes. That condition is transient during normal running. The seam commits
# MDBX first and Agave's ABS packages the bank afterwards, so for a window after
# every settle the checkpoint is ahead of the newest bank Agave could boot --
# the directory exists but has no `version` file yet, which is the only thing
# `is_bank_snapshot_loadable` keys on.
#
# So a restart issued at the wrong instant costs eighty minutes and one issued a
# minute later costs ten. On 2026-12-05 blockchain3 sat in exactly that window
# (checkpoint 477501671, newest loadable bank 477496671) while a restart was
# being prepared by hand. This waits for the window to close and then restarts.
#
# `0049` removes the systematic version of this -- an orderly exit no longer
# settles, so it no longer walks the checkpoint past the bank on its way out.
# What is left is this race, which is why the wait is still worth having.
set -u

CONFIG=${CONFIG:-/data/solana/config.json}
BIN=${BIN:-/data/solana/bin}
UNIT=${UNIT:-solana}
# Settles run 220-670s apart, so a window that has not closed inside twenty
# minutes is not a window: it is the real thing, and a human should look.
WAIT=${WAIT:-1200}
POLL=${POLL:-10}
DO_RESTART=1
[ "${1:-}" = "--check" ] && DO_RESTART=0

say() { echo "restart-when-coherent [$1] ${*:2}"; }

read_cfg() {
  python3 -I -c '
import json, sys
d = json.load(open(sys.argv[1]))
print(d["shadow"]["store_path"])
print(d["validator"]["snapshots"])
' "$CONFIG"
}

CFG=$(read_cfg) || { say fatal "could not read $CONFIG"; exit 1; }
STORE=$(printf '%s\n' "$CFG" | sed -n 1p)
SNAPS=$(printf '%s\n' "$CFG" | sed -n 2p)

checkpoint() {
  "$BIN/store-meta" --store "$STORE" 2>/dev/null \
    | awk '/checkpoint_slot/{if ($2 ~ /^[0-9]+$/) {print $2; f=1}} END{exit !f}'
}

# The newest bank Agave would actually load. The `version` file is the test --
# `0033` shipped twenty-six bank snapshots that existed, looked right, and could
# not be loaded by any of them, so counting directories here reproduces that bug.
newest_loadable_bank() {
  local d best=""
  for d in "$SNAPS"/snapshots/*; do
    [ -d "$d" ] || continue
    local n=${d##*/}
    case $n in ''|*[!0-9]*) continue;; esac
    [ -f "$d/version" ] || continue
    [ -z "$best" ] || [ "$n" -gt "$best" ] && best=$n
  done
  [ -n "$best" ] && printf '%s' "$best"
}

deadline=$(( $(date +%s) + WAIT ))
while :; do
  CP=$(checkpoint) || CP=""
  BK=$(newest_loadable_bank) || BK=""
  if [ -z "$CP" ]; then
    say state "no checkpoint -- an empty store bootstraps on its own; restarting is safe"
    break
  fi
  if [ -n "$BK" ] && [ "$CP" = "$BK" ]; then
    say state "coherent: checkpoint $CP == newest loadable bank $BK"
    break
  fi
  if [ "$(date +%s)" -ge "$deadline" ]; then
    say refuse "checkpoint ${CP} vs newest loadable bank ${BK:-none} after ${WAIT}s."
    say refuse "This is no longer a settle window. Restarting now means a rebuild;"
    say refuse "look before you do it."
    exit 1
  fi
  say wait "checkpoint $CP, newest loadable bank ${BK:-none} -- waiting for ABS"
  sleep "$POLL"
done

if [ "$DO_RESTART" = 0 ]; then
  say check "WOULD restart $UNIT now"
  exit 0
fi
say restart "systemctl restart $UNIT"
exec systemctl restart "$UNIT"

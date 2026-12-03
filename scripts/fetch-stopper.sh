#!/usr/bin/env bash
# Stop the snapshot-fetch phase at the right moment.
#
# "The right moment" is later than it looks, and getting it wrong has cost two
# re-bootstraps:
#
#   v1 stopped at the first complete FULL archive. But Agave fetches a full
#      snapshot and then an incremental on top of it, and follower-up uses the
#      incremental -- "the store would end up at 476134701, saving 21608 slots
#      of replay". Killing early threw that away and the store was born 28,000
#      slots behind.
#   v2 waited for a file named incremental-*, which Agave did not produce that
#      round (it fetched a second full snapshot instead), so its grace timer
#      would have killed the good download mid-flight.
#   v3 hardcoded the archive's slot prefix (4765), so when the next archive was
#      476788601 the pattern never matched and the stopper never fired at all.
#
# So: match on shape, not on slot digits. Wait for a complete full archive, then
# give the incremental a grace period, and stop early if Agave starts building
# its own accounts index -- past that point the fetch phase has stopped being
# cheap and the 25 GB index is what this project exists to avoid.
set -uo pipefail
R=${ARCHIVES:-/data/solana/snapshots/remote}
LOG=${FETCH_LOG:-/data/solana/log/fetch-phase.log}
GRACE=${GRACE:-60}        # samples to wait for an incremental after the full
EVERY=${EVERY:-15}

full()  { sudo -n ls -1 "$R" 2>/dev/null | grep -qE '^snapshot-[0-9]+-[A-Za-z0-9]+\.tar\.zst$'; }
incr()  { sudo -n ls -1 "$R" 2>/dev/null | grep -qE '^incremental-snapshot-[0-9]+-[0-9]+-[A-Za-z0-9]+\.tar\.zst$'; }
tmp()   { sudo -n ls -1 "$R" 2>/dev/null | grep -q '^tmp-'; }
# `grep -c` prints 0 AND exits 1 when there are no matches, so a `|| echo 0`
# appends a second line and the caller's [ -gt ] fails with "integer expression
# expected". Command substitution already captures the 0.
idx()   { local n; n=$(sudo -n grep -cE "generate_index|Building accounts index" "$LOG" 2>/dev/null); echo "${n:-0}"; }

stop() {
  echo "[$(date -u +%H:%M:%S)] stopping fetch: $1"
  sudo -n ls -la "$R" | sed 's/^/  /'
  # pkill -x on the exact process name: a -f pattern would match this script.
  sudo -n pkill -TERM -x agave-validator; sleep 10; sudo -n pkill -KILL -x agave-validator
  exit 0
}

since_full=0
for i in $(seq 1 800); do
  f=$(full && echo y || echo n); n=$(incr && echo y || echo n); t=$(tmp && echo y || echo n)
  sz=$(sudo -n ls -l "$R" 2>/dev/null | awk '/tmp-/{printf "%.1fG", $5/1073741824}')
  ib=$(idx)
  [ $((i % 8)) -eq 1 ] && printf '[%s] full=%s incr=%s inflight=%s idx_build=%s\n' \
    "$(date -u +%H:%M:%S)" "$f" "$n" "${sz:-no}" "$ib"

  [ "$n" = y ] && [ "$t" = n ] && stop "full + incremental both complete"
  [ "${ib:-0}" -gt 0 ] && stop "Agave began building its own accounts index"
  if [ "$f" = y ]; then
    since_full=$((since_full+1))
    [ "$since_full" -ge "$GRACE" ] && stop "full archive complete; no incremental after $((GRACE*EVERY))s"
  fi
  pgrep -x agave-validator >/dev/null 2>&1 || { echo "validator exited on its own"; sudo -n ls -la "$R" | sed 's/^/  /'; exit 3; }
  sleep "$EVERY"
done
echo "timed out"; exit 4

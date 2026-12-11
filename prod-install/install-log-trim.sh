#!/usr/bin/env bash
#
# Install hourly log trimming for the validator log, and optionally trim the
# oversized file that is already there.
#
# Idempotent. Every phase says what it did or why it skipped.
#
# Usage:
#   sudo ./install-log-trim.sh                  # install + enable, touch no existing log
#   sudo ./install-log-trim.sh --check          # verify only, change nothing
#   sudo ./install-log-trim.sh --initial-trim   # also trim the log that is already oversized
#
# The initial trim is separate and opt-in because it is the only destructive
# thing here: it keeps the newest SOL_LOG_INITIAL_KEEP of the current log and
# deletes the rest. On the reference hosts that discarded 35 GB of December
# 4-11 history. Everything the trim keeps is compressed in place.
#
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=defaults.env
. "$HERE/defaults.env"

CHECK_ONLY=0
DO_TRIM=0
for a in "$@"; do
  case "$a" in
    --check) CHECK_ONLY=1 ;;
    --initial-trim) DO_TRIM=1 ;;
    -h|--help) sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

say()  { printf '\n\033[1m== %s\033[0m\n' "$*"; }
ok()   { printf '   ok    %s\n' "$*"; }
skip() { printf '   skip  %s\n' "$*"; }
did()  { [ "$CHECK_ONLY" = 1 ] || printf '   DID   %s\n' "$*"; }
warn() { printf '   WARN  %s\n' "$*"; }
bad()  { printf '   BAD   %s\n' "$*"; FAIL=$((FAIL+1)); }
run()  { if [ "$CHECK_ONLY" = 1 ]; then printf '   would %s\n' "$*"; else "$@"; fi; }
FAIL=0

[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 2; }

LOG="$SOL_ROOT/log/validator.log"
CFG=/etc/agave-validator.logrotate
STATE=/var/lib/logrotate/agave-validator.status
human() { numfmt --to=iec-i --suffix=B "$1" 2>/dev/null || echo "$1 bytes"; }

# ---------------------------------------------------------------------------
say "preflight"
for t in /usr/sbin/logrotate /usr/bin/zstd /usr/bin/unzstd; do
  [ -x "$t" ] && ok "$t" || bad "$t missing -- apt-get install ${t##*/}"
done

# The whole rotation strategy rests on this: mv the file, signal the process,
# it reopens the path. If the binary has no USR1 handler the rename silently
# sends every later line to an unlinked inode and logging stops dead.
if [ -x "$SOL_ROOT/bin/agave-validator" ]; then
  if [ -n "$(strings "$SOL_ROOT/bin/agave-validator" 2>/dev/null | grep -F 'Received SIGUSR1, reopening')" ]; then
    ok "binary reopens its log on SIGUSR1"
  else
    bad "binary has no SIGUSR1 log-reopen handler -- do NOT install this; it would stop logging"
  fi
else
  warn "no binary at $SOL_ROOT/bin/agave-validator -- cannot verify SIGUSR1 support"
fi

if [ -n "$(systemctl list-unit-files "${SOL_LOG_UNIT}" --no-legend 2>/dev/null)" ]; then
  ok "unit ${SOL_LOG_UNIT} exists"
else
  bad "unit ${SOL_LOG_UNIT} not found -- postrotate would signal nothing"
fi

# Catch the mistake this config is shaped to avoid.
if [ -e "/etc/logrotate.d/${CFG##*/}" ] || grep -rslF "$LOG" /etc/logrotate.d/ 2>/dev/null | head -1; then
  warn "another logrotate config in /etc/logrotate.d/ also names $LOG"
  warn "two timers against two state files will double-rotate -- remove one"
fi

# ---------------------------------------------------------------------------
say "config"
TMP=$(mktemp)
sed -e "s#/data/solana#${SOL_ROOT}#g" \
    -e "s#size 1G#size ${SOL_LOG_SIZE}#" \
    -e "s#rotate 8#rotate ${SOL_LOG_KEEP}#" \
    -e "s#solana\.service#${SOL_LOG_UNIT}#" \
    "$HERE/logrotate/agave-validator.logrotate" > "$TMP"
if [ -f "$CFG" ] && cmp -s "$TMP" "$CFG"; then
  ok "$CFG current"
else
  run install -m 0644 "$TMP" "$CFG" && did "wrote $CFG"
fi
rm -f "$TMP"

if [ "$CHECK_ONLY" != 1 ]; then
  # --debug parses and reports without touching anything.
  if logrotate --debug --state "$STATE" "$CFG" >/dev/null 2>&1; then
    ok "config parses"
  else
    bad "config does not parse:"; logrotate --debug --state "$STATE" "$CFG" 2>&1 | sed 's/^/         /' | head -10
  fi
fi

# ---------------------------------------------------------------------------
say "systemd"
for u in solana-log-trim.service solana-log-trim.timer; do
  if cmp -s "$HERE/systemd/$u" "/etc/systemd/system/$u"; then
    ok "$u current"
  else
    run install -m 0644 "$HERE/systemd/$u" "/etc/systemd/system/$u" && did "wrote $u"
  fi
done
run systemctl daemon-reload
if systemctl is-enabled -q solana-log-trim.timer 2>/dev/null; then
  ok "solana-log-trim.timer enabled"
else
  run systemctl enable --now solana-log-trim.timer && did "ENABLED solana-log-trim.timer"
fi

# ---------------------------------------------------------------------------
say "initial trim"
if [ ! -f "$LOG" ]; then
  skip "no $LOG"
elif [ "$DO_TRIM" != 1 ]; then
  SZ=$(stat -c %s "$LOG")
  if [ "$SZ" -gt "$((2 * 1024 * 1024 * 1024))" ]; then
    warn "$LOG is $(human "$SZ") -- already past the budget"
    warn "the hourly timer WILL rotate it, compressing all $(human "$SZ") into one archive"
    warn "re-run with --initial-trim to keep only the newest ${SOL_LOG_INITIAL_KEEP} and drop the rest"
  else
    ok "$LOG is $(human "$SZ"), inside the budget"
  fi
elif [ "$CHECK_ONLY" = 1 ]; then
  skip "--check given, not trimming"
else
  SZ=$(stat -c %s "$LOG")
  KEEP=$(numfmt --from=iec "$SOL_LOG_INITIAL_KEEP")
  if [ "$SZ" -le "$KEEP" ]; then
    ok "$LOG is $(human "$SZ"), already under ${SOL_LOG_INITIAL_KEEP}"
  else
    echo "   trimming $(human "$SZ") -> newest ${SOL_LOG_INITIAL_KEEP}, discarding the rest"
    ROT="$LOG.rotating.$$"
    mv "$LOG" "$ROT" && did "moved live log aside"

    # The reopen. Verify it, because everything after this depends on the
    # validator writing to the path again and not to the moved inode.
    systemctl kill -s USR1 "$SOL_LOG_UNIT" && did "SIGUSR1 -> $SOL_LOG_UNIT"
    for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$LOG" ] && break; sleep 1; done
    if [ -s "$LOG" ]; then
      ok "validator reopened $LOG ($(human "$(stat -c %s "$LOG")") and growing)"
    else
      # Put it back rather than leave the node logging into a deleted file.
      mv "$ROT" "$LOG"
      bad "validator did NOT reopen the log -- restored the original, nothing trimmed"
      bad "the node is still logging to $LOG; do not retry without checking SIGUSR1 support"
      exit 1
    fi

    # Keep the newest KEEP bytes, dropping the partial first line.
    tail -c "$KEEP" "$ROT" | tail -n +2 > "$LOG.1" && did "kept newest ${SOL_LOG_INITIAL_KEEP} as $LOG.1"
    rm -f "$ROT" && did "deleted the old $(human "$SZ") file"
    zstd -9 -T4 -q --rm -f "$LOG.1" && did "compressed to $LOG.1.zst ($(human "$(stat -c %s "$LOG.1.zst")"))"
  fi
fi

# ---------------------------------------------------------------------------
say "verify"
if [ "$CHECK_ONLY" = 1 ]; then
  skip "--check: nothing was installed, so there is nothing to verify"
else
  [ -f "$CFG" ] && ok "config installed" || bad "no $CFG"
  systemctl is-enabled -q solana-log-trim.timer 2>/dev/null \
    && ok "timer enabled" || bad "timer not enabled"
fi
if [ -f "$LOG" ]; then
  TOT=0
  for f in "$LOG" "$LOG".*; do [ -f "$f" ] && TOT=$((TOT + $(stat -c %s "$f"))); done
  echo "   log set: $(human "$TOT") across $(ls -1 "$LOG" "$LOG".* 2>/dev/null | wc -l) files"
  for f in "$LOG" "$LOG".*; do [ -f "$f" ] && printf '     %12s  %s\n' "$(human "$(stat -c %s "$f")")" "${f##*/}"; done
fi
printf '\n'
[ "$FAIL" = 0 ] && echo "LOG_TRIM_OK" || { echo "LOG_TRIM_FAILED ($FAIL)"; exit 1; }

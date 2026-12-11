#!/usr/bin/env bash
#
# Swap the five binaries that link the state-store index, and restart only at
# a moment when restarting is cheap.
#
# The five are agave-validator, follower-up, store-meta, store-query and
# store-scan: every one links colored-index through state-store, so a change
# there means all five. agave-ledger-tool and boot-follower do not.
#
# The version string does NOT distinguish builds: a change confined to the
# shadow-run crates leaves the agave tree, and therefore `src:...`, identical.
# On 2026-12-11 the fixed and unfixed validators both reported src:0d4c221c.
# sha256 is the only test, which is why this script prints one for every swap
# and keeps .prev-indexfix rollbacks beside each binary.
#
# Swaps the five binaries that link the index, keeping .prev-indexfix rollback
# copies, then restarts only if the store is coherent -- CHECKED AFTER THE STOP
# AS A GATE, not as a message.
#
# That gate is the whole point. On 2026-12-11 a restart here ran
# `systemctl start` after an advisory `echo` about coherence: the stop timed
# out, systemd killed the process, a settle landed inside the window and
# carried the checkpoint past the newest loadable bank, and boot-follower then
# discarded a 527 GB store and rebuilt from scratch. An outran checkpoint
# cannot be rolled back. If this script finds one it refuses to start the node
# and says so, because a stopped node is recoverable and a wiped store is not.
#
# Usage: deploy-indexfix.sh --stage        copy binaries + rollbacks, no restart
#        deploy-indexfix.sh --restart      coherence-gated restart only
#        deploy-indexfix.sh --stage --restart
set -uo pipefail

BIN=/data/solana/bin
NEW=/data/solana/bin/.indexfix
STORE=/data/solana/state-store
SUFFIX=prev-indexfix
BINARIES="agave-validator follower-up store-meta store-query store-scan"

DO_STAGE=0; DO_RESTART=0
for a in "$@"; do case "$a" in
  --stage) DO_STAGE=1 ;;
  --restart) DO_RESTART=1 ;;
  *) echo "unknown option $a" >&2; exit 2 ;;
esac; done
[ "$DO_STAGE$DO_RESTART" = "00" ] && { echo "nothing to do; pass --stage and/or --restart" >&2; exit 2; }

say()  { printf '\n\033[1m== %s\033[0m\n' "$*"; }
ok()   { printf '   ok    %s\n' "$*"; }
did()  { printf '   DID   %s\n' "$*"; }
bad()  { printf '   BAD   %s\n' "$*"; }
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 2; }

coherent() {
  CONFIG=/data/solana/config.json BIN=$BIN "$BIN/restart-when-coherent" --check 2>&1
}

# ---------------------------------------------------------------------------
if [ "$DO_STAGE" = 1 ]; then
  say "stage"
  for b in $BINARIES; do
    [ -f "$NEW/$b" ] || { bad "$NEW/$b missing -- nothing staged, aborting"; exit 1; }
  done
  ok "all five new binaries present in $NEW"

  for b in $BINARIES; do
    if [ -f "$BIN/$b" ]; then
      if cmp -s "$BIN/$b" "$NEW/$b"; then
        ok "$b already deployed (identical)"
        continue
      fi
      cp -p "$BIN/$b" "$BIN/$b.$SUFFIX" || { bad "could not save rollback for $b"; exit 1; }
      did "rollback saved: $b.$SUFFIX"
    fi
    install -m 0755 "$NEW/$b" "$BIN/$b.incoming" || { bad "install failed for $b"; exit 1; }
    mv -f "$BIN/$b.incoming" "$BIN/$b" || { bad "swap failed for $b"; exit 1; }
    did "swapped $b -> $(sha256sum "$BIN/$b" | cut -c1-16)"
  done
  echo
  "$BIN/agave-validator" --version 2>/dev/null | sed 's/^/   /'
fi

# ---------------------------------------------------------------------------
if [ "$DO_RESTART" = 1 ]; then
  say "pre-stop coherence"
  OUT=$(coherent); echo "$OUT" | sed 's/^/   /'
  if ! echo "$OUT" | grep -q "WOULD restart"; then
    bad "not coherent before the stop -- not touching the node"
    exit 1
  fi

  say "stop"
  CP_BEFORE=$("$BIN/store-meta" --store "$STORE" 2>/dev/null | awk '/checkpoint_slot/{print $2}')
  ok "checkpoint before stop: $CP_BEFORE"
  systemctl stop solana.service
  RC=$?
  did "systemctl stop returned $RC"
  systemctl is-active solana.service >/dev/null 2>&1 && { bad "still active after stop"; exit 1; }
  ok "unit is stopped"

  say "POST-STOP COHERENCE GATE"
  CP_AFTER=$("$BIN/store-meta" --store "$STORE" 2>/dev/null | awk '/checkpoint_slot/{print $2}')
  ok "checkpoint after stop: $CP_AFTER"
  [ "$CP_BEFORE" != "$CP_AFTER" ] && bad "checkpoint MOVED during the stop ($CP_BEFORE -> $CP_AFTER) -- a settle ran on the way out"
  OUT=$(coherent); echo "$OUT" | sed 's/^/   /'
  if ! echo "$OUT" | grep -q "WOULD restart"; then
    bad "=============================================================="
    bad "NOT STARTING. The checkpoint is above the newest loadable bank."
    bad "boot-follower would discard the store and rebuild from archive."
    bad "The node is STOPPED and the store is intact. Decide by hand:"
    bad "  $BIN/store-bank-recover.py --store $STORE"
    bad "=============================================================="
    exit 1
  fi
  ok "coherent after the stop -- safe to start"

  say "start"
  systemctl start solana.service
  did "systemctl start issued"
  sleep 5
  systemctl is-active solana.service >/dev/null 2>&1 && ok "unit active" || bad "unit not active"
fi
echo
echo "DEPLOY_INDEXFIX_DONE"

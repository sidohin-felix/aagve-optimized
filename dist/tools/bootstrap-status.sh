#!/usr/bin/env bash
# Read-only. Picks the NEWEST bootstrap log rather than a hardcoded one: the
# previous version pointed at a run that had been superseded and cheerfully
# reported its RC=143 as if it were current.
LOG=$(ls -t /tmp/boot*.log 2>/dev/null | head -1)
echo "=== bootstrap ==="
echo "  log: ${LOG:-none found}"
if pgrep -x store-bootstrap >/dev/null; then
  echo "  RUNNING, elapsed $(ps -o etime= -p $(pgrep -x store-bootstrap | head -1) | tr -d " ")"
else
  echo "  not running"
fi
echo "  store:   $(du -sh /data/solana/state-store 2>/dev/null | cut -f1)"
echo "  buckets: $(du -sh /data/solana/bootstrap-buckets 2>/dev/null | cut -f1 || echo none)"
if [ -f /data/solana/state-store/.bootstrap-in-progress ]; then
  echo "  marker: PRESENT -> store incomplete, the validator will refuse it"
else
  echo "  marker: cleared -> the load finished successfully"
fi
echo
echo "=== log tail ==="
[ -n "$LOG" ] && tail -n 12 "$LOG"
echo
echo "=== autostart ==="
if ps -eo args --no-headers | grep -q "[a]s4.sh"; then echo "  watcher RUNNING"; else echo "  watcher finished"; fi
tail -n 6 /tmp/autostart.log 2>/dev/null | sed "s/^/  /"
echo
echo "=== validator ==="
echo "  service: $(systemctl is-active solana || true) / $(systemctl is-enabled solana || true)"
echo "  fastboot timer: $(systemctl is-active solana-fastboot.timer || true)"
if systemctl is-active --quiet solana; then
  grep -E "state-store source|generate_index:" /data/solana/log/validator.log 2>/dev/null | tail -6 | sed "s/^/  /"
fi
echo
echo "=== box ==="
uptime; free -g | sed -n 1,3p
echo "  erigon: $(pgrep -c erigon)  tron-java: $(pgrep -c java)"

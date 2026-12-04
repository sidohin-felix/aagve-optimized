#!/usr/bin/env bash
# The one metric: replay slots/s against the cluster's slots/s.
#
# Above the cluster rate the gap closes; below it nothing else matters, however
# good the other numbers look. Everything here is measured over a real window
# with settles running, because a window without a settle flatters the node by
# 2x and that mistake has been made twice today.
set -u
L=/data/solana/log/validator.log
W=${W:-300}

frozen() { sudo -n tail -n 80000 "$L" | grep -oE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+'; }
cluster() { curl -s -m 12 -X POST -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getSlot"}' \
  https://api.mainnet-beta.solana.com | grep -oE '"result":[0-9]+' | grep -oE '[0-9]+'; }

F1=$(frozen); C1=$(cluster); T1=$(date +%s)
S1=$(sudo -n grep -c 'state-store source: settled through' "$L")
sleep "$W"
F2=$(frozen); C2=$(cluster); T2=$(date +%s)
S2=$(sudo -n grep -c 'state-store source: settled through' "$L")
DT=$((T2-T1))

awk -v f1="$F1" -v f2="$F2" -v c1="$C1" -v c2="$C2" -v dt="$DT" -v s="$((S2-S1))" '
BEGIN {
  rr = (f2-f1)/dt; cr = (c2-c1)/dt; gap = c2-f2; net = rr-cr
  printf "window %ds, %d settle(s) inside it\n", dt, s
  printf "  replay   %6.2f slots/s\n", rr
  printf "  cluster  %6.2f slots/s\n", cr
  printf "  net      %+6.2f slots/s\n", net
  printf "  gap      %6d slots (%.1f h behind)\n", gap, gap/cr/3600
  if (net > 0.05) printf "  VERDICT  converges in %.1f h\n", gap/net/3600
  else            printf "  VERDICT  DIVERGING -- gap grows %.0f slots/h\n", -net*3600
}'
echo "--- why ---"
P=$(pgrep -x agave-validator | head -1)
sudo -n awk '/^VmRSS|^VmSwap/{printf "  agave %s %.2f GB\n", $1, $2/1048576}' /proc/$P/status
free -g | awk '/^Mem:/{printf "  mem avail %s GB   ", $7} /^Swap:/{printf "swap free %s GB\n", $4}'
vmstat 5 2 | tail -1 | awk '{printf "  swap-in %s KB/s   cpu idle %s%%\n", $7, $15}'
sudo -n grep 'state-store source: flushed' "$L" | tail -1 | sed -E 's/.*flushed ([0-9]+) records.* in ([0-9.]+)s \(([0-9.]+) us.*/  last settle: \1 recs in \2s, \3 us\/record/'

#!/usr/bin/env bash
# One line per minute. Window is 60s, so the replay figure is noisy by design --
# the point is shape over time, not a precise rate.
set -u
L=/data/solana/log/validator.log
OUT=/data/solana/log/minute.tsv
tip() { sudo -n tail -n 20000 "$L" | grep -oE 'retransmit-first-shred slot=[0-9]+' \
        | grep -oE '[0-9]+' | sort -n | tail -1; }
frozen() { sudo -n tail -n 40000 "$L" | grep -oE 'bank frozen: [0-9]+' | tail -1 | grep -oE '[0-9]+'; }

[ -s "$OUT" ] || printf 'utc\treplay\tgap\tclosing\tsettling\trss\tavail\tswapin\tarc\tidle\tsettles\n' \
  | sudo -n tee "$OUT" >/dev/null

PF=""; PG=""
while :; do
  F1=$(frozen); T1=$(date +%s)
  sleep 60
  F2=$(frozen); T2=$(date +%s); G=$(( $(tip) - F2 ))
  P=$(pgrep -x agave-validator | head -1)
  RSS=$(sudo -n awk '/^VmRSS/{printf "%.1f", $2/1048576}' /proc/"$P"/status 2>/dev/null)
  AV=$(free -g | awk '/^Mem:/{print $7}')
  ARC=$(awk '/^size /{printf "%.1f", $3/1073741824}' /proc/spl/kstat/zfs/arcstats)
  VM=$(vmstat 2 2 | tail -1); SI=$(echo "$VM" | awk '{print $7}'); ID=$(echo "$VM" | awk '{print $15}')
  NS=$(sudo -n grep -c 'state-store source: flushed' "$L")
  # "settling" = a flush line appeared in the last 90s, i.e. one just finished;
  # or the newest settle line is older than its own duration, i.e. one is running.
  SETTLING=$(sudo -n tail -n 4000 "$L" | grep -c 'state-store source: settled through')
  CLOSE=""
  if [ -n "$PG" ]; then CLOSE=$(awk -v a="$PG" -v b="$G" -v t="$((T2-T1))" 'BEGIN{printf "%+.2f",(a-b)/t}'); fi
  PG="$G"
  awk -v ts="$(date -u +%H:%M:%S)" -v f1="$F1" -v f2="$F2" -v dt="$((T2-T1))" \
      -v g="$G" -v c="${CLOSE:-}" -v s="${SETTLING:-0}" -v rss="${RSS:-0}" \
      -v av="${AV:-0}" -v si="${SI:-0}" -v arc="${ARC:-0}" -v id="${ID:-0}" -v ns="${NS:-0}" 'BEGIN{
        printf "%s\t%.2f\t%d\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n",
          ts, (f2-f1)/dt, g, c, s, rss, av, si, arc, id, ns }' \
    | sudo -n tee -a "$OUT" >/dev/null
done

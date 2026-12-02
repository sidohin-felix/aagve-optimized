#!/usr/bin/env bash
# Find the upstream Agave commit the patch series applies on top of.
#
# Usage: find-base.sh <agave-clone> <derived-dir>
#
# `git ls-tree` rather than `cat-file --batch-check` on purpose: a
# --filter=blob:none clone has the trees but not the blobs, and batch-check
# prints each object's size, which would fetch every blob one at a time.
set -uo pipefail
AGAVE="${1:?usage: find-base.sh <agave-clone> <derived-dir>}"
DERIVED="${2:?usage: find-base.sh <agave-clone> <derived-dir>}"
FP="$DERIVED/base-fingerprint.txt"
cd "$AGAVE"

mapfile -t PATHS < <(awk '{print $2}' "$FP")
# Two cheap discriminators from the series' two earliest patches, used to
# narrow before the full check.
P1=validator/src/commands/run/args.rs; B1=$(awk -v p=$P1 '$2==p{print $1}' "$FP")
P2=core/src/validator.rs;              B2=$(awk -v p=$P2 '$2==p{print $1}' "$FP")

# The series is dated 2026-11-28/29. The window is a prefilter only; widen it
# if nothing matches.
mapfile -t CANDS < <(git rev-list --all --since="${SINCE:-2026-10-15}" --until="${UNTIL:-2026-12-03}")
echo "candidates in window: ${#CANDS[@]}"

hits=()
for c in "${CANDS[@]}"; do
  out=$(git ls-tree "$c" -- "$P1" "$P2" 2>/dev/null) || continue
  a=$(awk -v p=$P1 '$4==p{print substr($3,1,7)}' <<<"$out")
  b=$(awk -v p=$P2 '$4==p{print substr($3,1,7)}' <<<"$out")
  [ "$a" = "${B1:0:7}" ] && [ "$b" = "${B2:0:7}" ] && hits+=("$c")
done
echo "matching both discriminators: ${#hits[@]}"
[ ${#hits[@]} -eq 0 ] && { echo "NO MATCH -- widen SINCE/UNTIL"; exit 3; }

best=""; bestmiss=9999
for c in "${hits[@]}"; do
  out=$(git ls-tree "$c" -- "${PATHS[@]}" 2>/dev/null)
  miss=0
  while read -r want f; do
    got=$(awk -v p="$f" '$4==p{print substr($3,1,7)}' <<<"$out")
    [ "$got" != "${want:0:7}" ] && miss=$((miss+1))
  done < "$FP"
  printf '  %s  %2d mismatched  %s\n' "${c:0:12}" "$miss" \
    "$(git log -1 --format='%ad %s' --date=short "$c" | cut -c1-64)"
  [ "$miss" -lt "$bestmiss" ] && { bestmiss=$miss; best=$c; }
done

echo
echo "best: $best ($bestmiss of $(wc -l < "$FP") mismatched)"
git log -1 --format='%H%n%ad%n%s' --date=iso "$best"
echo "version: $(git show "$best:Cargo.toml" | grep -m1 '^version')"
[ "$bestmiss" -ne 0 ] && { echo "NOT AN EXACT BASE"; exit 4; }
echo "BASE=$best" > "$DERIVED/base-found.txt"
echo "wrote $DERIVED/base-found.txt"

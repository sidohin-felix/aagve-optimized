#!/usr/bin/env bash
# Replay the series onto the recovered base and prove the result is the fork.
#
# Usage: apply-series.sh <agave-clone> <derived-dir> <repo-root>
#
# No -3 and no fuzz. `git am` matches context rather than blob SHAs, so a patch
# applied in the wrong order can report success while producing a tree that is
# not the fork -- applying these in filename order does exactly that. The
# expected-final check at the end is what catches it.
set -uo pipefail
AGAVE="${1:?usage: apply-series.sh <agave-clone> <derived-dir> <repo-root>}"
DERIVED="${2:?}"; REPO="${3:?}"
BASE=$(sed -n 's/^BASE=//p' "$DERIVED/base-found.txt")
[ -z "$BASE" ] && { echo "no base in $DERIVED/base-found.txt; run find-base.sh"; exit 2; }
cd "$AGAVE"

git am --abort 2>/dev/null
git checkout -q --force -B "${BRANCH:-fork-rebuild}" "$BASE" || exit 2
git config user.name  "aagve-optimized"
git config user.email "noreply@anthropic.com"
echo "base: $(git log --oneline -1)"

ok=0
while read -r rel; do
  if out=$(git am --keep-cr "$REPO/$rel" 2>&1); then
    ok=$((ok+1)); printf '  %2d. %s  clean\n' "$ok" "$(basename "$rel" | cut -c1-4)"
  else
    echo "  $(basename "$rel" | cut -c1-4)  FAILED:"; sed 's/^/      /' <<<"$out" | head -15
    git am --abort 2>/dev/null; exit 4
  fi
done < "$DERIVED/apply-order.txt"

echo
bad=0
while read -r want f; do
  got=$(git ls-tree HEAD -- "$f" | awk '{print substr($3,1,7)}')
  [ "${got:-x}" != "${want:0:7}" ] && { echo "  MISMATCH $f want $want got ${got:-ABSENT}"; bad=$((bad+1)); }
done < "$DERIVED/expected-final.txt"
total=$(wc -l < "$DERIVED/expected-final.txt")
echo "  $((total-bad))/$total files match their expected final blob"
[ "$bad" -ne 0 ] && { echo "TREE IS NOT THE FORK"; exit 5; }
echo
echo "HEAD: $(git log --oneline -1)"
echo "REBUILD_VERIFIED"

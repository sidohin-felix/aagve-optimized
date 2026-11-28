#!/usr/bin/env bash
#
# Tier 1 follower: runs agave-validator with the flags described by config.json.
#
# There is no flag list in this script. Everything lives in the `validator`
# section of the config file, and `follower-args` turns it into an argument
# list — so the flags can be validated and unit-tested instead of being a
# string that drifts. `--geyser-plugin-config` points back at the same file,
# so the path is never written twice.
#
# Usage:
#   ./config/follower-tier1.sh                  # ./config.json
#   ./config/follower-tier1.sh path/to/cfg.json
#   FOLLOWER_CONFIG=/etc/follower.json ./config/follower-tier1.sh
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
config="${1:-${FOLLOWER_CONFIG:-$here/config.json}}"

# Prefer a release build, fall back to debug, else build it.
args_bin="$here/target/release/follower-args"
[[ -x "$args_bin" ]] || args_bin="$here/target/debug/follower-args"
if [[ ! -x "$args_bin" ]]; then
  echo "building follower-args..." >&2
  (cd "$here" && cargo build --release -p follower-config >&2)
  args_bin="$here/target/release/follower-args"
fi

# One argument per line, so paths containing spaces survive.
argv=()
while IFS= read -r line; do
  argv+=("$line")
done < <("$args_bin" "$config")

printf 'exec:' >&2
printf ' %q' "${argv[@]}" >&2
printf '\n' >&2

exec "${argv[@]}"

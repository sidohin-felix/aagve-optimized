#!/usr/bin/env bash
# Starts the follower from config.json. No flags: everything is in the config.
#
# The argument list comes from `follower-args`, so there is no flag list in this
# script to drift out of date.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
config="${1:-${FOLLOWER_CONFIG:-$here/config.json}}"

if [[ ! -f "$config" ]]; then
  echo "error: no config at $config" >&2
  exit 2
fi

# Agave refuses to start without these. Fail early with a pointer, rather than
# letting it die on an "OS network limit test failed" that says nothing useful.
rmem="$(sysctl -n net.core.rmem_max 2>/dev/null || echo 0)"
if [[ "$rmem" -lt 134217728 ]]; then
  echo "error: kernel is not tuned for Agave (net.core.rmem_max = $rmem)." >&2
  echo "       See INSTALL.md, 'Host setup'." >&2
  exit 1
fi

if [[ "$(ulimit -n)" -lt 65536 ]]; then
  echo "note: raising the file descriptor limit for this process" >&2
  ulimit -n 524288 2>/dev/null || \
    echo "warning: could not raise it; Agave may fail. See INSTALL.md." >&2
fi

mapfile -t argv < <("$here/bin/follower-args" "$config")

# follower-args prints validator.binary first. Resolve a bundle-relative path
# against the bundle, so run.sh works from any working directory.
case "${argv[0]}" in
  ./*) argv[0]="$here/${argv[0]#./}" ;;
esac

if [[ ! -x "${argv[0]}" ]]; then
  echo "error: validator binary not found or not executable: ${argv[0]}" >&2
  echo "       Set validator.binary in $config." >&2
  exit 1
fi

printf 'exec:' >&2
printf ' %q' "${argv[@]}" >&2
printf '\n' >&2

exec "${argv[@]}"

#!/usr/bin/env bash
# Assembles the deployable bundle on the build host.
#
# $1 = bundle name, $2 = this repo's commit sha (passed in, because the build
# tree at ~/shadow-run is a copy rather than a checkout and cannot report it).
set -euo pipefail
NAME="$1"
REPO_SHA="$2"
OUT="$HOME/$NAME"
rm -rf "$OUT"
mkdir -p "$OUT/bin" "$OUT/lib"

cp "$HOME/agave/target/release/agave-validator" "$OUT/bin/"
# run.sh execs whatever follower-args prints, so a bundle without it is not
# deployable -- an earlier bundle shipped with only the validator and the
# plugin, and the systemd unit could not have started it.
cp "$HOME/shadow-run/target/release/follower-args" "$OUT/bin/"
# Without this, authoritative mode is unreachable: it is the only thing that
# puts state into the store, and the docs used to point at the `scan` example,
# which measures a snapshot and leaves no store behind.
cp "$HOME/shadow-run/target/release/store-bootstrap" "$OUT/bin/"
# The whole authoritative-mode procedure as one idempotent command. This is
# what the systemd unit should exec; store-bootstrap remains for doing a step
# by hand.
cp "$HOME/shadow-run/target/release/follower-up" "$OUT/bin/"
cp "$HOME/shadow-run/target/release/libshadow_store.so" "$OUT/lib/"

STAGE="$HOME/shadow-run/dist-staging"
cp "$STAGE/LOWMEM.md"           "$OUT/README.md"
cp "$STAGE/config.lowmem.json"  "$OUT/config.json"
cp "$STAGE/DEPLOY.md"           "$OUT/DEPLOY.md"
cp "$STAGE/INSTALL.md"          "$OUT/INSTALL.md"
cp "$STAGE/state-store.env"     "$OUT/state-store.env"
cp "$STAGE/run.sh"              "$OUT/run.sh"
cp "$STAGE/solana-follower.service" "$OUT/solana-follower.service"
# The periodic fastboot snapshot: without it an unclean shutdown costs a
# replay from the last archive.
cp "$STAGE/solana-fastboot.service" "$OUT/solana-fastboot.service"
cp "$STAGE/solana-fastboot.timer"   "$OUT/solana-fastboot.timer"
chmod +x "$OUT/run.sh" "$OUT/bin/follower-args" "$OUT/bin/store-bootstrap" "$OUT/bin/follower-up"

BIN="$OUT/bin/agave-validator"
SO="$OUT/lib/libshadow_store.so"

# The env-var literals are adjacent in the string table with no separators, so
# a bare `grep -o 'AGAVE_STATE_STORE_[A-Z_]*'` returns one run-together blob.
# The alternation is what actually splits them.
VARS=$(strings "$BIN" \
  | grep -oE 'AGAVE_STATE_STORE_(PATH|SERVE|AUTHORITATIVE|ACCEPT_NO_PROGRAM_SCANS|ACTIVE_ACCOUNTS|RECORD_CAPACITY|REPORT_EVERY)' \
  | sort -u || true)
NVARS=$(printf '%s\n' "$VARS" | grep -c . || true)

FOLLOWER_FLAGS=$("$BIN" --help 2>&1 | grep -c -- '--follower' || true)

{
  echo "built: $(date -u)"
  echo "host: $(. /etc/os-release && echo "$PRETTY_NAME")"
  echo
  echo "provenance"
  echo "  agave fork:  $(cd "$HOME/agave" && git log --oneline -1)"
  echo "  this repo:   $REPO_SHA"
  echo "  build tree:  ~/shadow-run, verified identical to the repo's crates/"
  echo "               and vendor/ by per-file sha256 before building"
  echo
  echo "agave-validator"
  echo "  size:   $(stat -c%s "$BIN") bytes"
  echo "  sha256: $(sha256sum "$BIN" | cut -d' ' -f1)"
  echo "  seam env vars present: $NVARS"
  printf '    %s\n' $VARS
  echo "  --follower flags in --help: $FOLLOWER_FLAGS"
  echo
  echo "libshadow_store.so"
  echo "  size:   $(stat -c%s "$SO") bytes"
  echo "  sha256: $(sha256sum "$SO" | cut -d' ' -f1)"
  # Agave dlopen's the plugin and looks for this exact symbol. Without it the
  # plugin loads and does nothing, which is worth catching here rather than at
  # validator startup.
  if nm -D --defined-only "$SO" | grep -q ' T _create_plugin$'; then
    echo "  entrypoint: _create_plugin present"
  else
    echo "  entrypoint: MISSING -- Agave will not be able to load this"
  fi
  echo "  shared libraries needed:"
  ldd "$SO" | grep -oE '^\s+lib[a-z_.0-9-]+' | tr -d ' ' | sort -u | sed 's/^/    /'
  echo "    (MDBX is compiled in statically -- the host needs no libmdbx)"
  echo
  echo "follower-args"
  echo "  size:   $(stat -c%s "$OUT/bin/follower-args") bytes"
  echo "  sha256: $(sha256sum "$OUT/bin/follower-args" | cut -d' ' -f1)"
  # It reads config.json and prints argv. Running it here means the manifest
  # records the exact command line this bundle will actually exec.
  echo "  argv it produces from the bundled config.json:"
  ( cd "$OUT" && ./bin/follower-args config.json 2>&1 | sed 's/^/    /' )
  echo
  echo "store-bootstrap"
  echo "  size:   $(stat -c%s "$OUT/bin/store-bootstrap") bytes"
  echo "  sha256: $(sha256sum "$OUT/bin/store-bootstrap" | cut -d' ' -f1)"
  echo "  Loads an extracted snapshot into the store. REQUIRED before"
  echo "  authoritative mode: the source refuses to serve or be the durable"
  echo "  tier from a store with no checkpoint."
  echo
  echo "follower-up"
  echo "  size:   $(stat -c%s "$OUT/bin/follower-up") bytes"
  echo "  sha256: $(sha256sum "$OUT/bin/follower-up" | cut -d' ' -f1)"
  echo "  The whole authoritative-mode procedure, idempotent: find the"
  echo "  archive, extract it, bootstrap the store, verify its hash against"
  echo "  the archive filename, hand the unpacked snapshot to Agave so it does"
  echo "  not decompress it again, then exec the validator with the seam on."
  echo
  echo "minimum host libraries"
  echo "  The highest symbol version each file needs. That maximum is what"
  echo "  decides whether a host can run it; the full list is noise, and the"
  echo "  previous manifest printed a partial list twice over."
  for f in "$BIN" "$SO"; do
    echo "  $(basename "$f"):"
    for lib in GLIBC GLIBCXX CXXABI; do
      # `|| true` because with pipefail a grep that matches nothing fails the
      # whole pipeline, and under `set -e` that aborts the assignment and the
      # script. A file legitimately needs none of a given library.
      top=$(objdump -T "$f" 2>/dev/null | grep -oE "${lib}_[0-9][0-9.]*" \
            | sort -uV | tail -1 || true)
      # Not `[ -n ... ] && echo`: under `set -e` that exits the script when a
      # file needs none of a library (libshadow_store.so has no CXXABI).
      if [ -n "$top" ]; then echo "    $top"; fi
    done
  done
  GLIBC_MAX=$(objdump -T "$BIN" 2>/dev/null | grep -oE 'GLIBC_[0-9][0-9.]*' | sort -uV | tail -1 || true)
  echo "  => needs glibc >= ${GLIBC_MAX#GLIBC_}, i.e. Ubuntu 23.10 or newer."
  echo "     Built on 24.04; it will NOT run on 22.04 (glibc 2.35)."
  echo "     dist/build-2204.sh exists for that case."
  echo
  echo "state of the switches as shipped"
  echo "  AGAVE_STATE_STORE_PATH                  unset  -> seam inactive"
  echo "  AGAVE_STATE_STORE_SERVE                 unset  -> index answers reads"
  echo "  AGAVE_STATE_STORE_AUTHORITATIVE         unset  -> append-vec + index still written"
  echo "  AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS unset"
  echo
  echo "NOT RUN. No state of this seam has executed against a validator."
  echo "diverged is unmeasured. See README.md, 'Running it'."
} > "$OUT/MANIFEST.txt"

cd "$HOME"
tar czf "$NAME.tar.gz" "$NAME"
sha256sum "$NAME.tar.gz" > "$NAME.tar.gz.sha256"
echo "=== MANIFEST ==="
cat "$OUT/MANIFEST.txt"
echo "=== bundle ==="
ls -la "$HOME/$NAME.tar.gz"

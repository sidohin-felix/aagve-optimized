#!/usr/bin/env bash
#
# Install a mainnet Solana verifying follower with the state-store seam.
#
# Idempotent: every phase says what it is doing or why it is skipping, and
# re-running does only what is left. It does NOT bootstrap the store and does
# NOT start the node -- those are dist/DEPLOY.md, because they take two hours
# and want a human watching.
#
# Usage:
#   sudo ./install.sh                 # all phases
#   sudo ./install.sh --check         # verify an existing install, change nothing
#   sudo ./install.sh zfs systemd     # named phases only
#
# Phases, in dependency order:
#   preflight sysctl limits user dirs zfs arc binaries config systemd verify
#
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=defaults.env
. "$HERE/defaults.env"

CHECK_ONLY=0
PHASES="preflight sysctl limits user zfs dirs arc binaries config systemd verify"
ARGS=()
for a in "$@"; do
  case "$a" in
    --check) CHECK_ONLY=1 ;;
    -h|--help) sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown option $a" >&2; exit 2 ;;
    *) ARGS+=("$a") ;;
  esac
done
[ ${#ARGS[@]} -gt 0 ] && PHASES="${ARGS[*]}"

FAIL=0
say()  { printf '\n\033[1m== %s\033[0m\n' "$*"; }
ok()   { printf '   ok    %s\n' "$*"; }
skip() { printf '   skip  %s\n' "$*"; }
did()  { [ "$CHECK_ONLY" = 1 ] || printf '   DID   %s\n' "$*"; }
warn() { printf '   WARN  %s\n' "$*"; }
bad()  { printf '   BAD   %s\n' "$*"; FAIL=$((FAIL+1)); }
run()  { if [ "$CHECK_ONLY" = 1 ]; then printf '   would %s\n' "$*"; else "$@"; fi; }
has()  { echo "$PHASES" | grep -qw "$1"; }

[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 2; }

# ---------------------------------------------------------------------------
say_phase_preflight() {
  say "preflight"

  # glibc. The prebuilt binaries need GLIBC_2.38 / GLIBCXX_3.4.30, which means
  # Ubuntu 23.10+. On 22.04 (glibc 2.35) they do not run and must be rebuilt
  # from source -- this fails here rather than at the first start.
  local glibc
  glibc=$(ldd --version 2>/dev/null | head -1 | grep -oE '[0-9]+\.[0-9]+$')
  if [ -n "$glibc" ] && [ "$(printf '%s\n2.38\n' "$glibc" | sort -V | head -1)" = "2.38" ]; then
    ok "glibc $glibc"
  else
    bad "glibc ${glibc:-unknown} is below 2.38; rebuild the binaries from source on this host"
  fi

  local cores mem_gb
  cores=$(nproc)
  mem_gb=$(( $(awk '/MemTotal/{print $2}' /proc/meminfo) / 1048576 ))
  [ "$cores" -ge 12 ] && ok "$cores cores" || warn "$cores cores; 12-16 fast cores is the floor"
  [ "$mem_gb" -ge 60 ] && ok "${mem_gb} GB RAM" || warn "${mem_gb} GB RAM; the seam exists to make 64 GB viable, below that is unproven"

  # Disk. A 300 GB box cannot sync mainnet: it downloads the ~134 GB archive
  # and then runs out of space unpacking it to ~186 GB. This was tried.
  if [ -d "$SOL_ROOT" ] || mkdir -p "$SOL_ROOT" 2>/dev/null; then
    local avail_gb
    avail_gb=$(df -BG --output=avail "$SOL_ROOT" 2>/dev/null | tail -1 | tr -dc '0-9')
    if [ "${avail_gb:-0}" -ge 1500 ]; then
      ok "${avail_gb} GB free under $SOL_ROOT"
    else
      bad "${avail_gb:-?} GB free under $SOL_ROOT; needs ~1500 GB (134 GB archive + 186 GB extraction + ~200 GB store + blockstore)"
    fi
  fi

  # MDBX memory-maps its database file, so the mount must allow it.
  local mnt
  mnt=$(findmnt -no OPTIONS --target "$SOL_ROOT" 2>/dev/null)
  case "$mnt" in
    *noexec*|*nodev*) bad "$SOL_ROOT is on a noexec/nodev mount; MDBX cannot map its file there" ;;
    *) ok "mount options allow a memory map" ;;
  esac

  command -v zfs >/dev/null && ok "zfs present" || bad "zfs not installed"
}

# ---------------------------------------------------------------------------
say_phase_sysctl() {
  say "sysctl  (Agave refuses to start without rmem/wmem)"
  local f=/etc/sysctl.d/21-agave-validator.conf
  local want
  want=$(cat <<EOF
# Written by prod-install/install.sh. Agave fails its "OS network limit test"
# without the rmem/wmem values, and that failure reports a number, not a cause.
net.core.rmem_default = $SOL_RMEM_MAX
net.core.rmem_max = $SOL_RMEM_MAX
net.core.wmem_default = $SOL_WMEM_MAX
net.core.wmem_max = $SOL_WMEM_MAX
# MDBX maps its database; Agave maps storage files.
vm.max_map_count = $SOL_MAX_MAP_COUNT
# The ceiling LimitNOFILE in the unit can reach.
fs.nr_open = $SOL_NR_OPEN
EOF
)
  if [ -f "$f" ] && [ "$(cat "$f")" = "$want" ]; then
    skip "$f already correct"
  else
    run bash -c "cat > '$f' <<'SYSCTL'
$want
SYSCTL"
    run sysctl -q -p "$f"
    did "$f"
  fi
  [ "$(sysctl -n net.core.rmem_max)" = "$SOL_RMEM_MAX" ] \
    && ok "net.core.rmem_max in effect" || bad "net.core.rmem_max not in effect"
}

# ---------------------------------------------------------------------------
say_phase_limits() {
  say "limits"
  # Belt and braces. The unit's LimitNOFILE is what actually matters for the
  # service -- an `ulimit -n` in a shell does not apply to a systemd unit --
  # but ledger-tool and the store tools are run by hand and need this.
  local f=/etc/security/limits.d/21-agave-validator.conf
  local want="* soft nofile $SOL_LIMIT_NOFILE
* hard nofile $SOL_LIMIT_NOFILE
root soft nofile $SOL_LIMIT_NOFILE
root hard nofile $SOL_LIMIT_NOFILE"
  if [ -f "$f" ] && [ "$(cat "$f")" = "$want" ]; then
    skip "$f already correct"
  else
    run bash -c "printf '%s\n' '$want' > '$f'"
    did "$f (applies at next login, not to this shell)"
  fi
  cat <<'NOTE'
   note  agave-ledger-tool inherits 1024 over SSH and cannot raise it itself.
         It exits with `Nofile { desired: 1000000, current: 1024 }` before it
         opens the blockstore, which reads like a broken tool. Always:
             sudo prlimit --nofile=1000000 agave-ledger-tool ...
NOTE
}

# ---------------------------------------------------------------------------
say_phase_user() {
  say "user"
  if [ "$SOL_USER" = root ]; then
    warn "SOL_USER=root; least privilege says make a user, but this is what the live host does"
    return
  fi
  if id "$SOL_USER" >/dev/null 2>&1; then
    skip "user $SOL_USER exists"
  else
    run groupadd -f "$SOL_GROUP"
    run useradd -r -g "$SOL_GROUP" -d "$SOL_ROOT" -s /usr/sbin/nologin "$SOL_USER"
    did "created $SOL_USER:$SOL_GROUP"
  fi
  cat <<'NOTE'
   note  A unit whose User= names a user that does not exist fails to start,
         and the error does not say that is why. This phase exists because
         shipping the unit file to a host without the user did exactly that.
NOTE
}

# ---------------------------------------------------------------------------
say_phase_dirs() {
  # AFTER zfs, not before. The datasets mount at $SOL_ROOT and under it, so
  # directories created first end up on the PARENT dataset and are then hidden
  # the moment ZFS mounts over them -- present on disk, invisible to everything,
  # and silently consuming the parent. Found on the second host this installed.
  say "directories"
  for d in bin lib log accounts snapshots snapshots/remote evidence; do
    if [ -d "$SOL_ROOT/$d" ]; then skip "$SOL_ROOT/$d"; else run mkdir -p "$SOL_ROOT/$d"; did "$SOL_ROOT/$d"; fi
  done
  [ "$SOL_USER" = root ] || run chown -R "$SOL_USER:$SOL_GROUP" "$SOL_ROOT"
  ok "ownership $SOL_USER:$SOL_GROUP"
}

# ---------------------------------------------------------------------------
say_phase_zfs() {
  say "zfs  (the biggest lever in this install)"

  # ashift cannot be changed after the pool is created, so this is checked and
  # never set. A pool at ashift=9 will be slow and nothing below fixes it.
  # `zpool get ashift` reports 0 when the pool was created with autodetect, so
  # fall back to the top-level vdev's own property, which is the real value.
  local ashift
  ashift=$(zpool get -Ho value ashift "$SOL_POOL" 2>/dev/null)
  if [ "$ashift" = "0" ] || [ -z "$ashift" ]; then
    ashift=$(zdb -C "$SOL_POOL" 2>/dev/null | grep -m1 -oE 'ashift: [0-9]+' | tr -dc '0-9')
  fi
  if [ "$ashift" = "$SOL_ASHIFT" ]; then
    ok "pool $SOL_POOL ashift=$ashift"
  elif [ "$ashift" = "0" ]; then
    warn "pool $SOL_POOL reports ashift=0 (autodetect); confirm it is really 4 KiB sectors"
  else
    bad "pool $SOL_POOL is ashift=$ashift, wanted $SOL_ASHIFT -- not changeable; the store will be slow"
  fi

  # Root dataset: recordsize matches the MDBX page size.
  _dataset "$SOL_POOL_ROOT" "$SOL_RECORDSIZE_ROOT" "$SOL_ROOT"
  # Blockstore: its own dataset at 16K. RocksDB reads 4 KiB blocks; on the
  # root's 32K that is 8x amplification, on 16K it is 4x. Worth 13%, measured
  # 113.3 us/read against 130.1.
  _dataset "$SOL_POOL_ROOT/ledger" "$SOL_RECORDSIZE_LEDGER" "$SOL_ROOT/ledger"
  # Store: its own dataset so primarycache is set on the dataset the data
  # actually lives on. A store written into a plain subdirectory inherits the
  # parent's properties with no error and no warning.
  _dataset "$SOL_POOL_ROOT/state-store" "$SOL_RECORDSIZE_STORE" "$SOL_ROOT/state-store"

  cat <<'NOTE'
   note  recordsize applies only to NEWLY WRITTEN data. Changing it after the
         store is bootstrapped does nothing to what is already there -- set it
         before bootstrapping, or copy the data out and back.
NOTE
}

_dataset() {
  local ds="$1" rs="$2" mnt="$3"
  if zfs list -H "$ds" >/dev/null 2>&1; then
    skip "dataset $ds exists"
  else
    run zfs create -o "mountpoint=$mnt" "$ds"
    did "created $ds at $mnt"
  fi
  local p
  for p in "recordsize=$rs" "compression=$SOL_COMPRESSION" "atime=$SOL_ATIME" "primarycache=$SOL_PRIMARYCACHE"; do
    local k=${p%%=*} v=${p#*=} cur
    cur=$(zfs get -Ho value "$k" "$ds" 2>/dev/null)
    if [ "$cur" = "$v" ]; then
      ok "$ds $k=$cur"
    else
      run zfs set "$p" "$ds"
      did "$ds $k: $cur -> $v"
    fi
  done
}

# ---------------------------------------------------------------------------
say_phase_arc() {
  say "arc cap  (a function of what else runs on this box)"
  local f=/etc/modprobe.d/zfs.conf
  local gib=$((SOL_ARC_MAX_BYTES / 1073741824))
  if grep -q "zfs_arc_max=$SOL_ARC_MAX_BYTES" "$f" 2>/dev/null; then
    skip "$f already caps ARC at ${gib} GiB"
  else
    [ -f "$f" ] && run cp -n "$f" "$f.bak-$(date +%Y%m%d)"
    run bash -c "cat > '$f' <<'ARC'
# Written by prod-install/install.sh. ARC cap: ${gib} GiB.
#
# THIS NUMBER IS NOT A CONSTANT. It is what is genuinely spare on this host,
# and it has been wrong in both directions: 8 GiB left 12+ GB of the box idle
# with the store missing cache a quarter of the time; 20 GiB was measurably
# worse than 16 because ARC grew by pushing the validator's own anonymous
# pages into swap. 24 became right only once an ~18 GB JVM was stopped.
#
# Watch for the failure mode: if agave's VmSwap climbs, or swap-in returns to
# megabytes per second, or the demand-data hit rate falls below ~99%, ARC is
# being fed from the validator's pages and this must come down. See
# dist/tools/node-diagnostics/arc.sh.
options zfs zfs_arc_max=$SOL_ARC_MAX_BYTES
ARC"
    did "$f -> ${gib} GiB"
  fi
  local live
  live=$(cat /sys/module/zfs/parameters/zfs_arc_max 2>/dev/null)
  if [ "$live" = "$SOL_ARC_MAX_BYTES" ]; then
    ok "in effect now"
  else
    warn "module parameter is $live; applies at reboot, or set it live:"
    printf '         echo %s > /sys/module/zfs/parameters/zfs_arc_max\n' "$SOL_ARC_MAX_BYTES"
  fi
}

# ---------------------------------------------------------------------------
say_phase_binaries() {
  say "binaries"
  local need="agave-validator follower-up follower-args fetch-phase-run"
  local nice="agave-ledger-tool store-meta store-query store-scan"
  local b
  for b in $need; do
    if [ -x "$SOL_ROOT/bin/$b" ]; then ok "$b"; else bad "$SOL_ROOT/bin/$b missing (required)"; fi
  done
  for b in $nice; do
    if [ -x "$SOL_ROOT/bin/$b" ]; then ok "$b"; else warn "$SOL_ROOT/bin/$b missing (diagnostics)"; fi
  done
  if [ -x "$SOL_ROOT/bin/agave-validator" ]; then
    printf '   ver   %s\n' "$("$SOL_ROOT/bin/agave-validator" --version 2>&1)"
    cat <<'NOTE'
   note  The src: field in that version string GOES STALE. cargo does not
         re-run solana-version's build script on an ordinary build, so a
         binary can name the wrong commit while carrying newer code. Build with
         `cargo clean -p solana-version` first, and verify what a binary
         actually contains by string match, not by its stamp:
             strings bin/agave-validator | grep -c "records at the boundary of"
NOTE
  fi
}

# ---------------------------------------------------------------------------
say_phase_config() {
  say "config"

  if [ -f "$SOL_ROOT/identity.json" ]; then
    skip "identity.json exists"
  else
    warn "no identity.json. A follower never votes, but Agave still requires one:"
    printf '         solana-keygen new -o %s/identity.json\n' "$SOL_ROOT"
  fi

  local cfg="$SOL_ROOT/config.json"
  if [ -f "$cfg" ]; then
    skip "config.json exists (not overwritten; compare against config.reference.json)"
  else
    run bash -c "cat > '$cfg' <<CFG
{
  \"validator\": {
    \"binary\": \"$SOL_ROOT/bin/agave-validator\",
    \"identity\": \"$SOL_ROOT/identity.json\",
    \"ledger\": \"$SOL_ROOT/ledger\",
    \"accounts\": \"$SOL_ROOT/accounts\",
    \"snapshots\": \"$SOL_ROOT/snapshots\",
    \"log\": \"$SOL_ROOT/log/validator.log\",
    \"entrypoints\": [
      \"entrypoint.mainnet-beta.solana.com:8001\",
      \"entrypoint2.mainnet-beta.solana.com:8001\",
      \"entrypoint3.mainnet-beta.solana.com:8001\",
      \"entrypoint4.mainnet-beta.solana.com:8001\",
      \"entrypoint5.mainnet-beta.solana.com:8001\"
    ],
    \"expected_genesis_hash\": \"$SOL_CLUSTER_GENESIS\",
    \"known_validators\": [],
    \"only_known_rpc\": false,
    \"gossip_validators\": [],
    \"dynamic_port_range\": \"$SOL_PORT_RANGE\",
    \"wal_recovery_mode\": \"skip_any_corrupted_record\",
    \"no_voting\": true,
    \"private_rpc\": true,
    \"rpc_bind_address\": \"$SOL_RPC_BIND\",
    \"rpc_port\": $SOL_RPC_PORT,
    \"accounts_index_limit\": \"$SOL_ACCOUNTS_INDEX_LIMIT\",
    \"accounts_db_write_cache_limit\": \"$SOL_WRITE_CACHE_LIMIT\",
    \"snapshots_on_request_only\": $SOL_SNAPSHOTS_ON_REQUEST_ONLY,
    \"no_snapshot_fetch\": $SOL_NO_SNAPSHOT_FETCH,
    \"no_incremental_snapshots\": $SOL_NO_INCREMENTAL_SNAPSHOTS,
    \"limit_blockstore_size\": $SOL_LIMIT_BLOCKSTORE_SIZE,
    \"log_messages_bytes_limit\": 1024,
    \"replay_transactions_threads\": $SOL_REPLAY_THREADS,
    \"tpu_sigverify_threads\": $SOL_SIGVERIFY_THREADS,
    \"no_xdp\": $SOL_NO_XDP,
    \"no_port_check\": $SOL_NO_PORT_CHECK,
    \"follower\": $SOL_FOLLOWER,
    \"follower_no_serve_repair\": $SOL_FOLLOWER_NO_SERVE_REPAIR,
    \"extra_args\": [\"--full-rpc-api\"]
  }
}
CFG"
    did "$cfg"
  fi

  local env="$SOL_ROOT/state-store.env"
  if [ -f "$env" ]; then
    skip "state-store.env exists (not overwritten -- it names the seam state)"
  else
    run bash -c "cat > '$env' <<ENV
# The state-store seam. Read by systemd's EnvironmentFile= and by nothing else.
#
# Written at STATE $SOL_SEAM_STATE. Move up ONE state at a time, and only after
# the previous has been clean for a long run. Each state removes a safety net
# the one before it still had. dist/state-store.env carries the full reasoning.
AGAVE_STATE_STORE_PATH=$SOL_ROOT/state-store
AGAVE_STATE_STORE_REPORT_EVERY=$SOL_REPORT_EVERY
AGAVE_STATE_STORE_ACTIVE_ACCOUNTS=$SOL_ACTIVE_ACCOUNTS
AGAVE_STATE_STORE_RECORD_CAPACITY=$SOL_RECORD_CAPACITY
$([ "$SOL_SEAM_STATE" -ge 2 ] && echo "AGAVE_STATE_STORE_SERVE=1" || echo "#AGAVE_STATE_STORE_SERVE=1")
$([ "$SOL_SEAM_STATE" -ge 3 ] && echo "AGAVE_STATE_STORE_AUTHORITATIVE=1" || echo "#AGAVE_STATE_STORE_AUTHORITATIVE=1")
$([ "$SOL_SEAM_STATE" -ge 3 ] && echo "AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS=1" || echo "#AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS=1")
ENV"
    did "$env at state $SOL_SEAM_STATE"
  fi
  cat <<'NOTE'
   note  AUTHORITATIVE without SERVE is refused, not honoured: reads would go
         to an index nothing writes, reporting every account absent -- a node
         that has lost its whole state while believing it is fine.
   note  A validator started from a SHELL has none of these set, because they
         come from EnvironmentFile. That is deliberate and useful: the fetch
         phase of a re-bootstrap runs the binary directly so that no store is
         touched. Do not edit this file to achieve that.
NOTE
}

# ---------------------------------------------------------------------------
say_phase_systemd() {
  say "systemd"
  local u=/etc/systemd/system/solana-follower.service
  if [ -f "$u" ]; then
    skip "$u exists (not overwritten)"
  else
    run bash -c "cat > '$u' <<UNIT
[Unit]
Description=Solana verifying follower, accounts served from state-store
After=network-online.target
Wants=network-online.target
# In [Unit], not [Service]: systemd moved both in v230 and ignores them where
# they used to live, which would make the bound silently absent. Without it a
# permanently-failing bootstrap retries for ever.
StartLimitBurst=5
StartLimitIntervalSec=3600

[Service]
Type=simple
User=$SOL_USER
Group=$SOL_GROUP
WorkingDirectory=$SOL_ROOT
Environment=FOLLOWER_CONFIG=$SOL_ROOT/config.json
# '-' so a missing file is not a startup failure: the node then runs as a
# stock follower, which is the right fallback.
EnvironmentFile=-$SOL_ROOT/state-store.env

# The single most common reason an Agave node dies minutes after starting. An
# ulimit in a shell does NOT apply to a unit; this is the proper fix.
LimitNOFILE=$SOL_LIMIT_NOFILE
LimitNPROC=$SOL_LIMIT_NPROC

# follower-up is the whole flow in one process: it bootstraps, verifies the
# hash against the archive filename, and execs the validator in place. So
# systemd supervises one process and an exit code is the interface -- there is
# no watcher script grepping another process's stdout.
ExecStart=$SOL_ROOT/bin/follower-up $SOL_ROOT/config.json

# Ask the validator to exit through its admin socket rather than taking
# SIGTERM mid-write: it flushes the accounts write cache on the way out and
# being killed during that costs a full snapshot reload next start. --force
# skips waiting for a leader restart window, which a follower never has, so
# without it the stop hangs indefinitely.
ExecStop=$SOL_ROOT/bin/agave-validator --ledger $SOL_ROOT/ledger exit --force --skip-health-check --skip-new-snapshot-check
# Flushing a large state takes a while; too short a timeout turns every restart
# into the SIGKILL that ExecStop exists to avoid. 300 was that mistake: 21% of
# settles on the reference hosts run longer (median 186s, max 1325s, measured
# 2026-12-11), so one stop in five was landing on a settle it could not
# outlive -- and a settle killed mid-flight is how a checkpoint outruns its
# bank and a store has to be rebuilt. See SOL_TIMEOUT_STOP in defaults.env.
TimeoutStopSec=${SOL_TIMEOUT_STOP}

Restart=on-failure
RestartSec=30
StandardOutput=journal
StandardError=journal

NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=full
ProtectHome=true
ReadWritePaths=$SOL_ROOT

[Install]
WantedBy=multi-user.target
UNIT"
    did "$u"
  fi
  run systemctl daemon-reload

  # ENABLE IT. `WantedBy=multi-user.target` above is inert on its own -- it is
  # the *instruction* for `systemctl enable`, not the effect. Without the
  # enable there is no symlink in multi-user.target.wants/, `is-enabled`
  # reports `disabled`, and the node does not come back from a reboot.
  #
  # Found on 2026-12-12: both hosts had solana.service disabled, and when
  # blockchain3's host rebooted at 08:06 after a ~6h unplanned outage, the
  # follower stayed dead for an hour until someone looked. The unit file was
  # correct the whole time. This is the easiest kind of thing to believe is
  # done, because the only evidence either way is a symlink nobody reads.
  #
  # Not --now: enabling should not start a node. Starting is dist/DEPLOY.md's
  # job, because a first start may be a two-hour bootstrap.
  local want_enabled=${SOL_UNIT_NAME:-solana.service}
  if systemctl list-unit-files 2>/dev/null | grep -q "^${want_enabled}"; then
    if systemctl is-enabled -q "$want_enabled" 2>/dev/null; then
      ok "$want_enabled enabled (survives a reboot)"
    else
      run systemctl enable "$want_enabled"
      did "ENABLED $want_enabled -- it will now start on boot"
    fi
  else
    warn "$want_enabled not installed, cannot enable it"
  fi

  # The fastboot timer. Installed for reference by some older bundles; it must
  # NOT be enabled on a node running 0041/0043.
  if systemctl list-unit-files 2>/dev/null | grep -q '^solana-fastboot.timer'; then
    if systemctl is-enabled -q solana-fastboot.timer 2>/dev/null; then
      run systemctl disable --now solana-fastboot.timer
      did "DISABLED solana-fastboot.timer"
    else
      ok "solana-fastboot.timer disabled"
    fi
  else
    ok "no fastboot timer installed"
  fi
  cat <<'NOTE'
   note  NEVER enable solana-fastboot.timer on a node running 0041/0043.
         0041 replaced it with a flush every 3,000 roots. Since 0043 the timer
         is destructive, not merely redundant: the seam cuts at the boundary of
         the slot 0041 told it to expect and holds that cut, so a timer-driven
         request names a different slot, the held cut is handed back, a fresh
         one is taken, and flush_write refuses it for reaching past the label.
         The node settles nothing and logs a discard every five minutes.
   note  OnUnitActiveSec is a systemd LIST. A drop-in ADDS a trigger rather
         than replacing one and the shortest interval wins, so a unit's own
         5min keeps firing whatever the drop-in says. Three interval
         experiments were invalidated by this before anyone noticed. Check with
         `systemctl show <unit> -p OnUnitActiveSec`, never by reading the
         drop-in.
NOTE
}

# ---------------------------------------------------------------------------
say_phase_verify() {
  say "verify"
  local z
  for z in "$SOL_POOL_ROOT:$SOL_RECORDSIZE_ROOT" "$SOL_POOL_ROOT/ledger:$SOL_RECORDSIZE_LEDGER" "$SOL_POOL_ROOT/state-store:$SOL_RECORDSIZE_STORE"; do
    local ds=${z%%:*} want=${z##*:} got
    got=$(zfs get -Ho value recordsize "$ds" 2>/dev/null)
    [ "$got" = "$want" ] && ok "$ds recordsize=$got" || bad "$ds recordsize=$got, wanted $want"
    got=$(zfs get -Ho value primarycache "$ds" 2>/dev/null)
    [ "$got" = "$SOL_PRIMARYCACHE" ] && ok "$ds primarycache=$got" || bad "$ds primarycache=$got, wanted $SOL_PRIMARYCACHE"
  done
  systemctl is-enabled -q solana-fastboot.timer 2>/dev/null \
    && bad "solana-fastboot.timer is ENABLED -- see the systemd phase" \
    || ok "fastboot timer not enabled"
  # A node that does not come back from a reboot is the failure this catches.
  systemctl is-enabled -q "${SOL_UNIT_NAME:-solana.service}" 2>/dev/null \
    && ok "${SOL_UNIT_NAME:-solana.service} enabled" \
    || bad "${SOL_UNIT_NAME:-solana.service} is NOT enabled -- it will not survive a reboot"
  [ -f "$SOL_ROOT/config.json" ] && ok "config.json" || bad "config.json missing"
  [ -f "$SOL_ROOT/identity.json" ] && ok "identity.json" || warn "identity.json missing"

  echo
  if [ "$FAIL" -eq 0 ]; then
    cat <<EOF
Host is ready. The node is NOT started and the store is NOT bootstrapped,
which is deliberate -- both are dist/DEPLOY.md and take about two hours.

Next, in order:
  1. solana-keygen new -o $SOL_ROOT/identity.json       (if not done)
  2. Open $SOL_PORT_RANGE inbound, TCP and UDP. Without it the node gets no
     Turbine shreds and must repair every block.
  3. Fetch a snapshot and bootstrap: dist/DEPLOY.md, "Re-bootstrapping from
     the tip". Keep the incremental archive -- follower-up pairs it with the
     full one and the store lands at its slot, worth tens of thousands of
     slots of replay.
  4. Raise the seam one state at a time, editing only state-store.env.
EOF
  else
    echo "$FAIL problem(s) above. Fix them before bootstrapping."
    exit 1
  fi
}

for p in preflight sysctl limits user zfs dirs arc binaries config systemd verify; do
  has "$p" && "say_phase_$p"
done

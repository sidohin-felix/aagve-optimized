#!/bin/sh
# One-shot launcher for the snapshot-fetch phase of a re-bootstrap.
#
# Why this is not `systemctl start solana`: the unit runs follower-up first,
# and follower-up refuses to start when there is no snapshot archive to
# bootstrap from -- which is exactly the situation a re-bootstrap begins in.
# It says so itself: "this tool does not download one. Start the validator
# WITHOUT authoritative mode, let it fetch a snapshot, stop it, and run this
# again."
#
# Running the validator directly also switches the seam off for free, with no
# file to edit: every AGAVE_STATE_STORE_* variable lives in state-store.env,
# which is read by systemd's EnvironmentFile= and by nothing else. A manual
# run therefore has none of them set, so no store is created and no shadow
# records are written into one that store-bootstrap is about to load. That
# matters: stray pre-bootstrap records would be hashed along with the
# archive's and the hash check would fail the load.
#
# prlimit is not optional. The unit sets LimitNOFILE=1000000; a shell does
# not, and Agave opens a file per account storage file, so it dies minutes in
# with the default 1024.
set -eu
ARGV=${1:-/tmp/argv-fetch.txt}
test -s "$ARGV" || { echo "no argv file at $ARGV" >&2; exit 2; }
ARGS=$(tail -n +2 "$ARGV" | tr '\n' ' ')
exec prlimit --nofile=1000000 --nproc=1000000 \
  /data/solana/bin/agave-validator $ARGS

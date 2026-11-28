#!/usr/bin/env bash
# Builds the bundle's binaries against Ubuntu 22.04's glibc (2.35), so they run
# on 22.04 and newer rather than 23.10 and newer.
#
# Runs inside an ubuntu:22.04 container with the sources bind-mounted read-only
# and a separate CARGO_TARGET_DIR, so it cannot collide with a build running on
# the host against the same source tree.
#
# Two things 22.04 gets wrong for Agave:
#   - its protoc is 3.12, too old for prost/tonic, so a release binary is
#     fetched instead;
#   - libclang-dev is needed for clang-sys and is not implied by clang.
set -euo pipefail

OUT=/out
mkdir -p "$OUT"

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq \
  build-essential pkg-config libssl-dev libudev-dev zlib1g-dev \
  llvm clang libclang-dev cmake curl unzip ca-certificates git >/dev/null

echo "=== base ==="
. /etc/os-release && echo "$PRETTY_NAME"
ldd --version | head -1

# 22.04 ships protoc 3.12; prost/tonic want newer.
PROTOC_VER=25.3
curl -sSLo /tmp/protoc.zip \
  "https://github.com/protocolbuffers/protobuf/releases/download/v${PROTOC_VER}/protoc-${PROTOC_VER}-linux-x86_64.zip"
unzip -q -o /tmp/protoc.zip -d /usr/local
protoc --version

curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
  | sh -s -- -y --profile minimal --default-toolchain none >/dev/null
. "$HOME/.cargo/env"

export LIBCLANG_PATH=/usr/lib/x86_64-linux-gnu

echo "=== building the plugin and tools (repo pins its own toolchain) ==="
cd /repo
CARGO_TARGET_DIR=/build/target-repo cargo build --release -j"${JOBS:-4}"
cp /build/target-repo/release/libzmq_transfers.so "$OUT/"
cp /build/target-repo/release/zmq-xfer-sub "$OUT/"
cp /build/target-repo/release/follower-args "$OUT/"
cp /build/target-repo/release/mdbx-bench "$OUT/"

echo "=== building the patched validator ==="
cd /agave
CARGO_TARGET_DIR=/build/target-agave cargo build --release -j"${JOBS:-4}" \
  --bin agave-validator --bin solana-keygen
cp /build/target-agave/release/agave-validator "$OUT/"
cp /build/target-agave/release/solana-keygen "$OUT/"

strip "$OUT"/* 2>/dev/null || true

echo "=== glibc/libstdc++ requirements of the 22.04 artifacts ==="
for f in "$OUT"/*; do
  printf '%-22s GLIBC_%s GLIBCXX_%s\n' "$(basename "$f")" \
    "$(objdump -T "$f" 2>/dev/null | grep -oE 'GLIBC_2\.[0-9]+' | sort -V | tail -1 | cut -d_ -f2)" \
    "$(objdump -T "$f" 2>/dev/null | grep -oE 'GLIBCXX_3\.4\.[0-9]+' | sort -V | tail -1 | cut -d_ -f2)"
done

ls -la "$OUT"
echo "BUILD2204_OK"

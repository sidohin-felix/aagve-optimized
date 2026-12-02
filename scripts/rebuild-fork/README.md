# Rebuilding the fork

The patch series in `patches/` is the only copy of the fork's changes this
repository holds; the checkout they came from is gone. These scripts rebuild it
from the series alone and prove the result is the fork rather than something
that resembles it.

```bash
git clone --filter=blob:none --no-checkout https://github.com/anza-xyz/agave.git ~/agave
scripts/rebuild-fork/derive.py       . /tmp/derived
scripts/rebuild-fork/find-base.sh    ~/agave /tmp/derived
scripts/rebuild-fork/apply-series.sh ~/agave /tmp/derived .
```

`find-base.sh` prints `BASE=27e36edc8ae4a2af48a75fdfdda74b5e369b15c3` and
`apply-series.sh` ends with `REBUILD_VERIFIED`. See
`patches/route2-read-seam/README.md`, "The fork's base, and the order these
apply in", for how the base is identified and why the apply order is not the
filename order.

## What proves it

`git am` matches context, not blob SHAs. A patch applied in the wrong order can
apply cleanly and leave a tree that is not the fork — applying this series in
filename order does exactly that, silently. So `apply-series.sh` finishes by
checking every file the series touches against the final blob SHAs the series
itself records. Nothing short of that check distinguishes a rebuild from a near miss.

## Building it

The fork expects a sibling checkout of this repository named `shadow-run`:
`state-store-source/Cargo.toml` reaches it as `../../shadow-run/crates/...`,
and the workspace's `[patch.crates-io]` reaches the vendored mdbx-sys as
`../shadow-run/vendor/mdbx-sys`.

```bash
git clone https://github.com/sidohin-felix/aagve-optimized.git ~/shadow-run
cd ~/agave && cargo build --release --bin agave-validator
```

Needs clang + libclang-dev, cmake, libssl-dev, libudev-dev, zlib1g-dev and a
protoc newer than any distro ships (prost/tonic); `dist/build-2204.sh` installs
the same set inside a container when the host's glibc is too new for the
target. The fork pins its own toolchain, so install rustup with
`--default-toolchain none` and let each tree choose.

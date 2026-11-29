# dist — what to ship, and what these files are

Several artifacts have accumulated here from two different tracks. This is the
index, so the wrong one does not get uploaded.

## Upload this

```
follower-lowmem-<date>-auth.tar.gz
```

The verifying follower with the **state-store seam** in its binary: colored
pointers, MDBX, the accounts lattice hash, and the three-state switch
(observe → serve → authoritative). Start with `DEPLOY.md`.

## Do not upload these

| File | Why not |
| --- | --- |
| `solana-follower-linux-x86_64-ubuntu2404-*.zip` | The earlier **ZMQ transfer-stream** track. Its binary has no state-store seam and its plugin is `libzmq_transfers.so`. Kept so that track stays reproducible. |
| `follower-lowmem-20261129.tar.gz` | Superseded. Built before authoritative mode existed, and it shipped without `bin/follower-args`, so `run.sh` and the systemd unit could not have started it. |

The archives are gitignored; only the sources, configs and manifests here are
tracked.

## The documents

| File | What it answers |
| --- | --- |
| `DEPLOY.md` | Which file to upload, how to install it, how to start it, what to watch. |
| `INSTALL.md` | Host setup: kernel tuning, file descriptors, hardware. Mandatory reading. |
| `LOWMEM.md` | Where the memory actually goes, and what this does **not** do. Ships as the bundle's `README.md`. |
| `MANIFEST.<bundle>.txt` | What was in a given bundle: checksums, provenance, which switches were set. |

## The configs

| File | What it controls |
| --- | --- |
| `config.lowmem.json` | The low-memory follower. Ships as the bundle's `config.json`. |
| `config.deploy.json` | The older ZMQ-track config. |
| `state-store.env` | Which of the three seam states the node runs in. The only file to edit to change state. |
| `solana-follower.service` | The systemd unit. |
| `run.sh` | What the unit execs. |

## The scripts

| File | What it does |
| --- | --- |
| `assemble-bundle.sh` | Builds a bundle on the build host and writes its manifest. Runs on the box, not here. |
| `build-2204.sh` | Builds from source on Ubuntu 22.04, whose glibc is too old for the shipped binaries. |

## Nothing here has run

The seam has never executed inside a validator in any of its three states, so
`diverged` is unmeasured. The store itself has been exercised through the
Geyser-plugin path — same store, no Agave changes — against a live validator
for 102 slots. That is evidence about the store, not about the seam.

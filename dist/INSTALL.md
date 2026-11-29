# Solana follower — host setup

A non-voting Agave follower that verifies mainnet. **This file covers the host:
kernel tuning, file descriptors and hardware.** Both of the first two are
mandatory — Agave refuses to start without the tuning and dies minutes in
without the descriptors.

For what to upload and how to run it, read `DEPLOY.md`. For what the thing
does and does not prove, read `README.md`.

## What is in here

| Path | What it is |
| --- | --- |
| `bin/agave-validator` | Agave 5.0.0-alpha.1 **patched** with `--follower` and the state-store seam. Release build. |
| `lib/libshadow_store.so` | The Geyser plugin: the same store, reached without patching Agave. Exports `_create_plugin`. MDBX is linked statically — no libmdbx package needed. |
| `bin/follower-args` | Turns `config.json` into the `agave-validator` command line. `run.sh` execs what it prints, so no flag list lives in a script. |
| `bin/follower-up` | **The single command for authoritative mode.** Finds the snapshot archive, extracts it, bootstraps the store, verifies the hash against the archive filename, moves the unpacked snapshot into place so Agave does not decompress it twice, then execs the validator with the seam enabled. Idempotent: a restart does only what is left. |
| `bin/store-bootstrap` | Loads an extracted snapshot into the state-store. **Required before authoritative mode**: the source refuses to serve or be the durable tier from a store with no checkpoint. Not to be confused with measuring a snapshot, which loads nothing. |
| `config.json` | **The** config. Every tool reads it; none takes flags. |
| `state-store.env` | Which of the three seam states the node runs in. The only file to edit to change state. |
| `solana-follower.service` | The systemd unit. Descriptor limits and a clean shutdown through the admin socket. |
| `run.sh` | What the unit execs. Refuses to start on an untuned kernel. |
| `DEPLOY.md` | Upload, install, start, and what to watch. |
| `MANIFEST.txt` | Checksums, provenance, and which switches are set. |

An earlier bundle shipped a ZMQ transfer-stream plugin
(`lib/libzmq_transfers.so`, `bin/zmq-xfer-sub`) and the four-commit
`--follower` patch series. That is a different track and is not in this
bundle; the `.zip` in `dist/` still has it.

## Requirements

**Ubuntu 23.10 or newer.** The binaries need `GLIBC_2.38` and `GLIBCXX_3.4.30`;
they were built on Ubuntu 24.04 (glibc 2.39). They will **not** run on Ubuntu
22.04 (glibc 2.35) — rebuild from source there.

Check before you start:

```bash
ldd --version | head -1
```

Nothing else needs installing to *run* this. `libstdc++`, `libgcc_s`, `libc`
and `libm` are all these binaries link, and Ubuntu has them.

## Host setup

Two things are mandatory. Agave refuses to start without them.

**1. Kernel tuning.** Without this the node fails its OS network limit test.

```bash
sudo tee /etc/sysctl.d/21-agave-validator.conf > /dev/null <<'EOF'
net.core.rmem_default = 134217728
net.core.rmem_max = 134217728
net.core.wmem_default = 134217728
net.core.wmem_max = 134217728
vm.max_map_count = 1000000
fs.nr_open = 1000000
EOF
```

```bash
sudo sysctl -p /etc/sysctl.d/21-agave-validator.conf
```

**2. File descriptors.** The default 1024 is far too low.

```bash
ulimit -n 524288
```

To make that stick, raise the hard limit in `/etc/security/limits.conf`.

**Inbound UDP.** The node needs its dynamic port range (default 8000-8030)
reachable from the internet, TCP and UDP, or it receives no Turbine shreds and
must repair every block. If your firewall drops inbound by default, open that
range. If you cannot, set `validator.no_port_check: true` — but understand that
makes the node slow and a poor peer, not merely quieter.

## Hardware

This is **below** what a voting validator needs, not far below.

| | |
| --- | --- |
| RAM | 128–192 GB estimated. Agave's own minimum is 256 GB. Measured figures are not in yet. |
| Disk | ~1.5 TB NVMe. Mainnet accounts alone are ~500 GB, and a snapshot archive is ~135 GB. |
| CPU | 12–16 fast cores |
| Network | 1 Gbit/s or better |

A box with 300 GB of disk **cannot** sync mainnet. It downloads the snapshot
and then runs out of space unpacking it. This was tried.

## Running

Edit `config.json`. Set `libpath`, and under `validator` set `identity`,
`ledger`, `accounts`, `snapshots` and `log`. Generate an identity with
`solana-keygen new -o identity.json` — a follower never votes, but Agave still
requires one.

See exactly what will run:

```bash
./bin/follower-args config.json
```

Start it:

```bash
./run.sh
```

Watch the stream:

```bash
./bin/zmq-xfer-sub config.json
```

Note the ordering: the plugin loads during validator startup, which happens
**after** the snapshot is downloaded and loaded. Nothing appears on the socket
until the node is replaying.

## Known-validator identities go stale

`validator.known_validators` ships **empty** on purpose. The identities in
Solana's own documentation are dead, and with `only_known_rpc: true` a dead list
blocks every snapshot source — the node hangs with nowhere to bootstrap from.

If you want that protection, pick identities yourself and check they are live:

```bash
curl -s -X POST https://api.mainnet-beta.solana.com -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getVoteAccounts","params":[{"keepUnstakedDelinquents":false}]}' | python3 -c 'import sys,json;[print(v["nodePubkey"]) for v in json.load(sys.stdin)["result"]["current"][:10]]'
```

## What the --follower patch is, and is not

It **compiles**, both flags register, and a patched node starts, joins gossip
and downloads a snapshot. All of that is verified.

What is **not** verified is behaviour: that the TPU services really are absent
from a running node, that replay works without them, that block-footer
certificates still deliver finality, and that the transfer stream publishes.
Proving those needs a node that has actually finished syncing mainnet, which
has not happened yet.

`validator.follower` is therefore **off** in the shipped config. Turn it on
deliberately, and read `docs/tier2-follower-notes.md` first.

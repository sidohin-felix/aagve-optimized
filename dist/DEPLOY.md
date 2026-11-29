# Deploying to a production-grade box

One file to upload. Everything else is in it.

## Which file

```
dist/follower-lowmem-<date>-auth.tar.gz
```

**Not** `solana-follower-linux-x86_64-ubuntu2404-*.zip`. That is the older
ZMQ-transfer-stream bundle: it has no state-store seam in its binary, and its
plugin is `libzmq_transfers.so`, a different thing entirely. It is kept only so
the earlier track can still be reproduced.

Check what you have before uploading:

```bash
sha256sum -c follower-lowmem-20261129-auth.tar.gz.sha256
```

`MANIFEST.txt` inside the archive records the binary's own sha256, the commits
it was built from, and which switches are set. If the manifest and the file you
have disagree, the file is not the one that was tested.

## Requirements

**Ubuntu 23.10 or newer.** The binaries need `GLIBC_2.38` / `GLIBCXX_3.4.30`;
they were built on 24.04 (glibc 2.39) and will **not** run on 22.04
(glibc 2.35). `ldd --version | head -1` to check. For 22.04, build from source
with `build-2204.sh`.

Nothing needs installing to run it. The plugin links only `libc` and
`libgcc_s`; MDBX is compiled in statically, so there is no libmdbx package to
find.

**RAM.** With `--accounts-index-limit 25GB`, a 2 GB write cache and a 33.6M
account RAM tier, plan on a **64 GB** host. The shipped sizing does not fit in
16 GB — see the table in `state-store.env` and lower
`AGAVE_STATE_STORE_ACTIVE_ACCOUNTS` if the box is smaller.

**Disk.** Mainnet accounts plus ledger plus the MDBX store. 2 TB NVMe is the
realistic floor; the store is additional to Agave's own accounts directory,
not a replacement for it, until state 3.

## Install

```bash
sudo useradd -r -m -d /data/solana -s /bin/bash solana 2>/dev/null || true
sudo mkdir -p /data/solana && sudo chown solana:solana /data/solana
```

```bash
tar xzf follower-lowmem-20261129-auth.tar.gz
sudo -u solana cp -r follower-lowmem-20261129-auth/* /data/solana/
```

Then the host setup in `INSTALL.md` — kernel tuning and file descriptors. Both
are mandatory; Agave refuses to start without the first and dies minutes in
without the second.

```bash
sudo cp /data/solana/solana-follower.service /etc/systemd/system/
sudo systemctl daemon-reload
```

The identity keypair is not in the bundle and must not be:

```bash
sudo -u solana solana-keygen new -o /data/solana/identity.json --no-bip39-passphrase
```

A follower never votes, so this identity holds nothing and stakes nothing. It
is a network identity, not a validator key.

## The configs, and which one does what

| File | What it controls |
| --- | --- |
| `config.json` | The validator's whole command line, as data. Paths, entrypoints, the index limit, the write cache. `bin/follower-args` turns it into argv, so no flag list exists in a script to drift. |
| `state-store.env` | **Which of the three seam states the node runs in.** Read by systemd. This is the only file to edit when changing state. |
| `solana-follower.service` | The unit. File descriptor limits, a clean `ExecStop` through the admin socket, and `EnvironmentFile=` pointing at the above. |

Two things in `config.json` worth knowing rather than discovering:

* `--accounts-index-limit 25GB` is the most aggressive value Agave accepts. The
  default is `unlimited`, meaning the entire index in RAM.
* There is **no `--full-rpc-api`**, deliberately. The store cannot answer
  `getProgramAccounts`, so advertising a full API would be a promise it cannot
  keep. `--private-rpc` is emitted by the config builder already.

## Start it

```bash
sudo systemctl enable --now solana-follower
```

```bash
sudo journalctl -u solana-follower -f
```

Then watch the seam, which logs to the validator's own log:

```bash
sudo tail -f /data/solana/logs/validator.log | grep -E "state-store source:"
```

## What you are looking for

The line to watch:

```
state-store source: serving=false authoritative=false stored=N observed=N served=0 diverged=0 trustworthy=true
```

* **`diverged` must stay 0.** It is the only number that means something is
  wrong with the store's answers. Anything else names the accounts that
  differed and which field differed on each.
* **`trustworthy=false`** means the store lost a write and stopped reporting.
  That is a bug on our side, not a consensus divergence. Do not read the two as
  the same thing.
* `served=0` is correct in state 1. The store is not answering reads yet.

**This has never run.** Not on mainnet, not on a test cluster, in none of the
three states. The store itself has been exercised — the Geyser-plugin path,
same store and no Agave changes, tracked a live validator through 102 slots and
932 replay writes and matched — but that is evidence about the store, not about
this seam inside `accounts-db`. Expect the first run to find something, and
treat `diverged > 0` as information rather than as failure.

## Changing state

Edit `/data/solana/state-store.env`, then:

```bash
sudo systemctl restart solana-follower
```

One state at a time. State 3 is not reversible by restarting — read the warning
in that file before uncommenting it.

## Backing out

States 0 to 2 back out by editing `state-store.env` and restarting; the
append-vecs and the index are intact the whole time.

From state 3 there is no restart that undoes it. Wipe the accounts directory
and re-bootstrap:

```bash
sudo systemctl stop solana-follower
sudo -u solana rm -rf /data/solana/accounts/* /data/solana/state-store
# then comment out AUTHORITATIVE in state-store.env and start again; it will
# fetch a snapshot and rebuild both.
```

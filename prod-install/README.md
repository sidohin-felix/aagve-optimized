# prod-install

Everything needed to stand this node up on a new machine, with the defaults
already set to what the live host actually runs.

```bash
sudo ./install.sh --check     # verify, change nothing
sudo ./install.sh             # do it
sudo ./install.sh zfs arc     # named phases only
```

`defaults.env` holds every value with the reason it is that value. Override by
exporting before the run. The installer is idempotent: each phase says what it
did or why it skipped, and re-running does only what is left.

It deliberately does **not** bootstrap the store or start the node. Those take
about two hours and want someone watching, and they are `dist/DEPLOY.md`.

## Starting a node that has nothing

`boot-follower.sh` is the unit's `ExecStart`. In the ordinary case it does what
the unit did before -- hand straight over to `follower-up` -- and the only thing
it adds is the one step `follower-up` refuses: fetching a snapshot archive when
there is not one. That single gap is why a re-bootstrap was twenty manual steps
out of `dist/DEPLOY.md` instead of `systemctl start solana`.

Install it:

```bash
sudo install -m 755 boot-follower.sh /data/solana/bin/boot-follower
```

then point the unit at it, replacing
`ExecStart=/data/solana/bin/follower-up /data/solana/config.json` with
`ExecStart=/data/solana/bin/boot-follower /data/solana/config.json`, and
`systemctl daemon-reload`.

Three paths, decided from what is on disk rather than from a flag:

| state | what it does |
| --- | --- |
| store has a checkpoint | hands over to `follower-up`. Fetches nothing. |
| no checkpoint, archive present | hands over to `follower-up`, which bootstraps from it |
| no checkpoint, no archive | fetches one, then hands over |

`--check` reports which path it would take and changes nothing. Run that first
on any box you are unsure about.

**It is `ExecStart` and not `ExecStartPre`** because `ExecStartPre` is bound by
`TimeoutStartSec`, which defaults to 90 seconds and would kill a three-hour
fetch ninety seconds in.

**It never fetches when the store has a checkpoint.** The trigger is a
checkpoint read out of the store with `store-meta`, never "the directory looks
empty", so a store with data is handed over untouched. That is the guard worth
re-testing if the script is ever changed.

**It counts its own attempts** in `<store>/boot-follower.state` and stops after
three, because `Restart=on-failure` plus `0048` means a fetch that fails
forever would otherwise re-download 134 GB on every restart. Clear the file to
reset.

**It strips every `AGAVE_STATE_STORE_*` variable before the fetch.** A hand-run
fetch has none of them because they come from `EnvironmentFile=`; a fetch
launched *from* the unit inherits them, which would create a store and write
pre-bootstrap records into the one `follower-up` is about to load -- and those
get hashed with the archive's, so the load fails its checksum.

**The index-build guard reads the log, not `accounts/`.** Agave populates
`accounts/` while unpacking a snapshot, which is an ordinary part of a fetch, so
an `accounts/`-based test fires on every healthy run. The test is
`generate_index|Building accounts index` in the validator log, which is what
`fetch-stopper.sh` already used. Copying that script's shape rather than its
intent re-broke this once during development.

**A complete full archive does not end the fetch while another one is still
coming down.** Agave replaces a snapshot it judges too old -- that is its own
`--maximum-local-snapshot-age` -- and the replacement is the one worth keeping.
The "no incremental after the full" exit used to fire regardless, and on
2026-12-16 it killed a current `482197513` download at 43.3 GB of ~126 GB, 900
seconds after a stale full had landed. The paired exit had always asked
`live_download`; this one never had -- and with `no_incremental_snapshots` set
in the config the paired exit is unreachable, so it was the only exit that ever
ran.

**`full_archive` returns the newest archive, not the first name.** `ls | head -1`
is lexicographic, and two complete fulls side by side is the ordinary state
while Agave replaces one, so taking the first name takes the archive being
replaced. Both helpers now sort on the slot in the filename.

**The staleness test runs on what the fetch produced, not only on what was
already on disk.** `MAX_ARCHIVE_AGE_SLOTS` (25,000) was read once, in `decide`,
against the archive present at startup; nothing re-checked what the download
came back with. On 2026-12-16 a forced re-bootstrap accepted a full already
~200,000 slots behind, spent 85 minutes building a store from it and came up
256,961 slots behind the tip, making no progress at all -- and a plain restart
could not undo it, because `decide` sees a checkpoint and fetches nothing. The
check now runs after the fetch too, and failing it *dies* rather than
bootstrapping: `boot-follower.state` survives, so the next start finds the
stale archive in `decide`, discards it and fetches again, still bounded by
three attempts.

### Clearing a node for a from-scratch bootstrap: what NOT to delete

`genesis.bin`. On 2026-12-12 a teardown deleted the blockstore with a glob
ending `/*.bin`, and that took `genesis.bin` with it. The failure that
followed looked nothing like the cause. Every snapshot source the bootstrap
contacted produced

```text
WARN  Failed to load genesis config: Unable to open ".../genesis.bin": NotFound
INFO  Excluding <node> as a future RPC candidate
```

so it excluded each candidate in turn until there were none left, then
reported `Total 194 RPC nodes found. 0 known, 190 blacklisted` and
`Retrying: No snapshots available` once a second for twenty minutes. Read
without the genesis line that is a perfect description of a cluster with no
snapshot sources -- `Highest available snapshot slot is ..., available from 1
node` even appears, because the one node that advertised was then excluded
too. An hour went into blaming peer scarcity, the system clock,
`--no-port-check` and the firewall. The error message suggests the first three
by name. All of them were fine.

**Recovery is local and needs no peer:** `genesis.tar.bz2` sits in the same
directory and survives, because the glob only matched `.bin`.

```bash
tar -xjf /data/solana/ledger/genesis.tar.bz2 -C /data/solana/ledger genesis.bin
chown root:root /data/solana/ledger/genesis.bin   # tar preserves a foreign uid
sha256sum /data/solana/ledger/genesis.bin
#   45296998a6f8e2a784db5d9f95e18fc23f70441a1039446801089879b08c7ef0  mainnet
```

With genesis back, the same fetch found a source immediately and ran at
116 MB/s -- seven times the rate the other host managed the day before, so the
"scarcity" was never real.

So when clearing a node for a from-scratch bootstrap, name the blockstore
directory explicitly rather than globbing the ledger directory, and leave
`genesis.bin`, `genesis.tar.bz2` and `ledger.lock` alone. The store, the bank
snapshots and stale archives are what must go. Genesis is not state, it is
identity, and the node cannot talk to anyone without it.

**A stranded `tmp-` archive does not count as a download in flight.** Agave
abandons a partial download when it finds a nearer snapshot, and on 2026-12-04 a
586 KB orphan sat in the archive directory with nothing holding it open. Size
and name are both the wrong test; the test is whether any process holds the
file open.

## Recovering a checkpoint that outran its bank

`store-bank-recover.py` automates the one failure that cannot hide. In
authoritative mode the store advances on every flush while the bank's
capitalization and lattice hash come only from a snapshot, and `follower-up`
requires the newest **loadable** bank snapshot's slot to EQUAL the checkpoint.
When they disagree the node will not start, and because this store is one
collapsed view keyed by pubkey it cannot be rolled back to the bank's slot --
the only way out is to rebuild it from an archive.

That rebuild is mechanical, which is why it can be automated: empty the store
and `boot-follower` does the rest.

```bash
sudo install -m 755 store-bank-recover.py /data/solana/bin/store-bank-recover
sudo install -m 644 systemd/solana-recover.service /etc/systemd/system/
```

then add `OnFailure=solana-recover.service` to `solana.service`'s `[Unit]`
section and `systemctl daemon-reload`.

Run `store-bank-recover --check` first on any node you are unsure about. It
prints every fact it reads and the verdict, and changes nothing.

**It refuses far more often than it acts**, and the refusals are the point:

| situation | what it does |
| --- | --- |
| unit not in the failed state | nothing |
| a validator is still running | nothing |
| store has no checkpoint | nothing -- `boot-follower` already handles an empty store |
| checkpoint equals the newest loadable bank | nothing -- the failure is something else |
| no bank snapshots at all | nothing -- normal before a first start |
| checkpoint above the newest loadable bank | **recover** |
| bank directories exist but none is loadable | **recover** |

**Loadability is the version file, not the accounts.** `0033` shipped
twenty-six bank snapshots that existed, looked right, and could not be loaded
by any of them, because `is_bank_snapshot_loadable` returns false without it.
Counting directories would reproduce that bug.

**A checkpoint has to be a number.** `store-meta` prints
`checkpoint_slot ABSENT` for a store that has none, including one being loaded
right now, and treating that string as a slot made an empty store look
bootstrapped. That bug was found in `boot-follower` by running `--check`
against a live host, and the same guard is here.

**Two attempts, then it stops.** A rebuild is about eighty minutes; a script
that kept starting them would burn a day and hide whatever is actually wrong.
The counter lives OUTSIDE the store, which gets emptied -- by default
`/data/solana/store-bank-recover.state`. Clear it to reset.

**It keeps the evidence** as a ZFS snapshot of the store before emptying it,
instant whatever the size. Those accumulate, so destroy them once the cause is
understood; the log line names each one.

**It does not touch the other residual failure** -- a node whose replay has
died without anything crashing, which is what cost 2026-12-04. Nothing exits
there, so nothing triggers this, and `docs/votor-skips-a-stale-backlog.md`
records why no patch for that is planned.

## Order, and why it is this order

| phase | what | why it is here |
| --- | --- | --- |
| `preflight` | glibc, cores, RAM, disk, mount flags | fails on this host rather than at the first start |
| `sysctl` | rmem/wmem, `max_map_count`, `nr_open` | Agave refuses to start without the first two |
| `limits` | `/etc/security/limits.d` | for the tools you run by hand |
| `user` | the service account | a unit naming an absent user fails without saying so |
| `zfs` | datasets, `recordsize`, `primarycache` | **before bootstrapping**, see below — and before `dirs` |
| `dirs` | the tree under `$SOL_ROOT` | after the datasets exist, or the mount hides them |
| `arc` | `zfs_arc_max` | the largest single tuning lever |
| `binaries` | presence and version | catches a half-copied bundle |
| `config` | `config.json`, `state-store.env` | written at seam state 0 |
| `systemd` | the unit, and disabling the fastboot timer | |
| `verify` | reads everything back | |

## The things that actually made this work

Most of the hard-won detail is in `defaults.env` next to the value it
justifies. These are the ones that are easy to get wrong and expensive to get
wrong.

**`recordsize` must be set before the store is bootstrapped.** It applies only
to newly written data. Setting it afterwards changes nothing about what is
already there, and the only fix is to copy the data out and back.

**The blockstore gets its own dataset at `recordsize=16K`.** RocksDB reads
4 KiB blocks. On the root dataset's 32K that is 8x read amplification; on 16K
it is 4x. Measured on a quiet pool, 130.1 us/read at 32K against 113.3 at 16K
— worth 13%. 8K measured 111.3, inside the noise, so 16K is where to stop.

**The root dataset is 32K because that is the MDBX page size.** Do not
"improve" it to 4K to match `ashift`. That was predicted to help and measured
not to: lz4 gets nothing to work with (1.06x against 2.4x) and ZFS metadata
multiplies roughly 8x.

**`primarycache=all`, not `metadata`.** `metadata` is the textbook setting for
a database with its own buffer cache, and this store has none — ARC is the
only thing between it and the device. Replay throughput: 0.248 slots/s with
`metadata`, 1.465 with `all`.

**The store needs its own dataset even though it keeps the root's
`recordsize`,** because `primarycache` has to be set on the dataset the data
lives on. A store written into a plain subdirectory inherits the parent's
properties silently — no error, no warning.

**`ashift=12` is checked, never set.** It cannot be changed after the pool is
created. `zpool get ashift` reports 0 for autodetect, so the installer falls
back to `zdb -C`.

**The ARC cap is not a constant.** It is a function of what else runs on the
box. It has been wrong in both directions — 8 GiB left 12+ GB of the host idle
with the store missing cache a quarter of the time, and 20 GiB was measurably
*worse* than 16 because ARC grew by pushing the validator's own anonymous
pages into swap. Size it to what is genuinely spare, and watch `VmSwap`,
swap-in and the demand-data hit rate for that failure returning.

**`snapshots_on_request_only`, never `no_snapshots`.** `no_snapshots` sets both
archive intervals to `Disabled`, which lands on `LoadOnly`, which makes
`should_generate_snapshots()` false and silently gates *every* snapshot
including an explicitly requested one. The symptom is a fastboot request that
times out, which reads like a slow node rather than a disabled feature — and
with no bank snapshot ever written the store's checkpoint marches past the
newest bank and the node cannot start at all.

**No `Restart=no` drop-in may survive.** The unit sets
`Restart=on-failure` and `RestartSec=30` itself, and since `0048` that is load
bearing: a lost write exits on purpose, and the whole value of exiting is the
node returning at a checkpoint minutes old instead of drifting until Alpenglow
will no longer let it replay its backlog. A `99-no-restart.conf` written for a
supervised debugging run turns `0048` into a node that stops and stays stopped
-- more honest than wedging silently, no cheaper. Check the effective value,
never the unit file: `systemctl show solana -p Restart`. Found on blockchain3 on
2026-12-04, two hours after `0048` was installed there.

Do not fix it by adding a drop-in that re-asserts `Restart=on-failure`; the unit
already says that. Delete the one overriding it. And do not clear `ExecStop` or
force `SIGKILL` while in there: doing both once made every stop unclean, so
`0027` never wrote a final fastboot bank snapshot and the store ended up ahead
of every bank a restart could load, which cost a re-bootstrap.

**Never enable `solana-fastboot.timer`.** `0041` replaced it with a flush every
3,000 roots. Since `0043` it is destructive rather than redundant: the seam
cuts at the boundary of the slot `0041` told it to expect and holds that cut, so
a timer-driven request names a different slot, the held cut is handed back, a
fresh one is taken, and `flush_write` refuses it for reaching past the label.
The node would settle nothing and log a discard every five minutes. The
installer disables it if it finds it enabled.

**`OnUnitActiveSec` is a systemd list.** A drop-in *adds* a trigger rather than
replacing one, and the shortest interval wins, so a unit's own `5min` keeps
firing whatever the drop-in says. Three interval experiments were invalidated
before anyone noticed. Check with `systemctl show <unit> -p OnUnitActiveSec`,
never by reading the drop-in.

**`LimitNOFILE` in the unit, not `ulimit` in a shell.** The 1024 default is the
single most common reason an Agave node dies minutes after starting, and a
shell `ulimit` does not apply to a unit. Separately,
`agave-ledger-tool` inherits 1024 over SSH and cannot raise it itself — it
exits with `Nofile { desired: 1000000, current: 1024 }` before it opens the
blockstore, which reads like a broken tool. Always run it under
`prlimit --nofile=1000000`.

**`/data/solana` must not be on a `noexec`/`nodev` mount.** MDBX memory-maps
its database file.

**The `src:` version stamp goes stale.** `cargo` does not re-run
`solana-version`'s build script on an ordinary build, so a binary can name the
wrong commit while carrying newer code — observed, with a build stamped `0042`
that contained `0043`. Build with `cargo clean -p solana-version` first, and
verify what a binary contains by string match rather than by its stamp.

**The seam goes up one state at a time.** 0 off, 1 observe, 2 serve,
3 authoritative. State 1 is meaningless against an un-bootstrapped store — it
reports a divergence on essentially every read, because for a store that is
supposed to be complete, "we have no record and Agave has one" *is* a
divergence. Bootstrap first. State 3 is the memory win and the point of no
return: from the first flush the append-vecs no longer hold current state, so
going back means wiping `accounts/` and re-bootstrapping, and owner-keyed
scans cannot be served. That last point used to name `getProgramAccounts`; at
the pinned Agave that method no longer exists in the validator's RPC at all, so
nothing asks for the scan — see `docs/token-account-balance-rpc.md`.

**A validator started from a shell has no seam variables at all,** because they
come from `EnvironmentFile`. That is deliberately useful: the fetch phase of a
re-bootstrap runs the binary directly so no store is created and no stray
pre-bootstrap records are written into the one being loaded. Do not edit
`state-store.env` to achieve it.

**Keep the incremental snapshot archive.** `follower-up` pairs it with the full
one on Agave's own rule (`full.slot() == incremental.base_slot()`) and the
store lands at the incremental's slot — tens of thousands of slots of replay
saved. An older instruction said to delete it, from when `follower-up` ignored
it; following that now throws away the thing it was written to protect.

**Inbound UDP on the dynamic port range.** Without it the node receives no
Turbine shreds and must repair every block. `no_port_check: true` quiets the
check and makes the node slow and a poor peer; it does not fix anything.

## Hardware

| | |
| --- | --- |
| RAM | 64 GB works — that is what the seam is for. Agave's own minimum is 256 GB. |
| Disk | ~1.5 TB NVMe. 134 GB archive + ~186 GB extraction + ~200 GB store + blockstore. A 300 GB box cannot sync: it downloads the archive and runs out of space unpacking it. |
| CPU | 12–16 fast cores |
| Network | 1 Gbit/s |
| OS | Ubuntu 23.10+ (glibc ≥ 2.38) for the prebuilt binaries |

## After the install

1. `solana-keygen new -o $SOL_ROOT/identity.json` — a follower never votes, but
   Agave still requires one.
2. Open the dynamic port range inbound, TCP and UDP.
3. Fetch and bootstrap: `dist/DEPLOY.md`, "Re-bootstrapping from the tip".
4. Raise the seam one state at a time, editing only `state-store.env`.

Diagnostics live in `dist/tools/node-diagnostics/`. Start with `status.sh`;
`arc.sh` is the one that tells you whether the ARC cap is still right.

## `restart-when-coherent`

Restarts the unit only at a moment when restarting is cheap, and refuses
otherwise.

`follower-up` starts the validator only when the store's checkpoint EQUALS the
newest **loadable** bank snapshot, and rebuilds from the archive when it does
not: eighty minutes. That condition is transient during normal running, because
the seam commits MDBX first and ABS packages the bank afterwards — for a window
after every settle the newest bank directory exists but has no `version` file,
which is the only thing `is_bank_snapshot_loadable` keys on. A restart issued
inside that window costs eighty minutes; the same restart a minute later costs
ten. On 2026-12-05 blockchain3 was sitting in it (checkpoint 477501671, newest
loadable bank 477496671) while a restart was being prepared by hand.

```
sudo /data/solana/bin/restart-when-coherent          # wait, then restart
sudo /data/solana/bin/restart-when-coherent --check   # report only
```

Waits up to `WAIT` seconds (1200 by default — settles run 220-670 s apart, so a
window still open after twenty minutes is not a window) and exits non-zero
rather than restarting into a rebuild. An empty store is reported as safe: it
bootstraps on its own.

`0049` removed the systematic version of this problem — an orderly exit no
longer settles, so it no longer walks the checkpoint past the bank on its way
out. What remains is the genuine race, which is why the wait is still worth
having.

## Growing the swap file on a live node

Both hosts run a 31 GB `md0` swap partition (`pri=-2`) plus a swap **file** at
`/swap` (`pri=-3`) on the ext4 root. On 2026-12-05 `/swap` went from 24 GB to
100 GB on both, live, taking total swap from 54 GB to 130 GB.

A swap file's size is fixed at `swapon` time, so growing it means replacing it,
and two things make the order matter.

**You cannot `swapoff` a file whose pages do not fit elsewhere.** blockchain3
had 7.6 GB in `/swap`, `md0` full and 4 GB of RAM available, so `swapoff /swap`
on its own would have pulled 7.6 GB into 4 GB and invited the OOM killer.

**You cannot rename an active swap file.** The kernel refuses `rename` and
`unlink` on a swapfile inode with `EPERM`, which is not obvious until it
happens mid-procedure.

So there are two orders, and which one applies depends on how much is in the
old file:

```
# Old file nearly empty, and its contents fit in RAM: stage, then swap over.
# Leaves exactly one file, correctly named. Used on blockchain2 (1 GB in use).
fallocate -l 100G /swap.new && chmod 600 /swap.new && mkswap /swap.new
swapoff /swap && rm -f /swap && mv /swap.new /swap
swapon --priority -3 /swap

# Old file holds more than fits in RAM: bring the new file up FIRST so the old
# file's pages have somewhere to go. Used on blockchain3 (7.6 GB in use).
fallocate -l 100G /swap.new && chmod 600 /swap.new && mkswap /swap.new
swapon --priority -3 /swap.new
swapoff /swap && rm -f /swap
ln /swap.new /swap        # `mv` is refused: /swap.new is live
```

The `ln` is the part worth remembering. After it, `/swap` and `/swap.new` are
one inode, `/etc/fstab`'s existing `/swap` line resolves, and the file survives
a reboot — which it would **not** have done if the procedure had stopped at the
refused `mv`, because fstab would have named a path that no longer existed and
the node would have come back with 31 GB of swap instead of 131 GB. Verify with
`swapon --all`: `swapon failed: Device or resource busy` against the fstab path
is the correct answer, because it means that path is already active.

The duplicate name cannot be removed while the file is in use (`unlink` is
refused for the same reason). Drop it at the next restart, once swap has
drained:

```
swapoff /swap.new && rm -f /swap.new && swapon --priority -3 /swap
```

## `gap-watchdog`

Restarts the node when it is losing ground and cannot recover on its own.

On 2026-12-05 blockchain2 tracked the tip for eight hours and then slid to a
16,391-slot gap with no crash, no refusal and no lost write. The cause was
memory: the validator's anonymous footprint reached ~81 GB (RssAnon 8.9 GB plus
VmSwap 72.2 GB) on a 61 GB host that also runs Erigon and a JVM, and the swap
thrash dragged replay from 4.67 slot/s to 1.26 — below the cluster's own 4.67,
past which the gap can only grow. A restart resets the footprint, and since
`0049` a restart is cheap because the exit no longer settles.

**The trigger is not "gap > threshold", and that distinction is the whole
design.** A node catching up legitimately has a huge gap: blockchain3 sat at
11,968 slots while closing at 11.8 slot/s on the same afternoon, and a
gap-only rule would have restarted it on every check and denied it the tip
forever. So it requires both a gap over `GAP_SLOTS` **and** replay slower than
the cluster measured over `WINDOW_SECS`, i.e. a gap that is actually growing.
Verified against both hosts simultaneously: bc2 at gap 16,391 and −3.42 slot/s
struck, bc3 at gap 0 and +0.00 passed.

It refuses to act in every state where a large gap is expected and a restart
would be destructive — bootstrap in progress (`follower-up` or `boot-follower`
alive), no validator process, unit not active — and it will not restart more
often than `MIN_RESTART_INTERVAL`, because a watchdog that can loop is worse
than the problem it solves.

The restart goes through `restart-when-coherent`, never `systemctl restart`
directly, so it cannot land inside the window where ABS is still writing the
bank and turn a ten-minute restart into an eighty-minute rebuild.

```
sudo /data/solana/bin/gap-watchdog --check    # one observation, changes nothing
sudo systemctl enable --now solana-gap-watchdog
journalctl -u solana-gap-watchdog -f
```

Thresholds are `Environment=` lines in the unit, so changing one is a drop-in:
`GAP_SLOTS=1000`, `WINDOW_SECS=1200`, `CONSECUTIVE=2`,
`MIN_RESTART_INTERVAL=5400`.

**This is a mitigation, not a fix.** What grows to 81 GB is not yet identified:
the accounts cache was measured at 0.74 GB over 83 slots and is innocent, so
`0050` is not implicated, and `VmSwap` sawtoothed between 5 and 13 GB until
roughly 15:11 UTC and then rose monotonically with no sawtooth while RSS stayed
flat at 9–20 GB. Until that allocation has a name, this restarts the node every
few hours instead of explaining why it needs to be restarted.

## `rolling-restart`

Restarts the node every eight hours, two hours offset from the other host, so
that neither node is ever near the state where a restart stops being cheap and
the two can never be down together.

`gap-watchdog` above is reactive: it waits for a node to start losing ground
and then rescues it. This is the other half, and
`docs/what-is-left-open.md` argued for it before it existed — "restart each
node *while healthy*, which turns an uncontrolled degradation into a scheduled
maintenance window".

**2026-12-11 is why it is not merely tidier.** A restart of a node thirteen
hours into its cycle was attempted by hand on blockchain3. Resident was 12.4M
and a settle was moving 491,272 records in 322 s; `systemctl stop` sent its
exit request, the validator was still flushing its write cache when
`TimeoutStopSec=300` expired, systemd killed it, and a settle landed inside
those 301 seconds and carried the checkpoint past the newest loadable bank. An
outran checkpoint has exactly one recovery — rebuild the store — so a
ten-minute restart cost a 527 GB re-bootstrap, on the only node then serving.
At eight hours resident is around 6-7M, the flush is correspondingly shorter
and the gap is zero. Same command, different operation.

**It does not re-decide when restarting is safe.** `gap-watchdog`'s
`busy_reason` already models that, and each of its gates exists because
something went wrong without it: `pgrep -f` rather than `-x` because
`boot-follower` is a bash script and so its process name is `bash`; the
activation anchor because a dead run's slots otherwise read as live; the
bootstrap-versus-stall split because fifteen minutes into a sixty-five minute
fetch looked like a hang. `rolling-restart` imports that module and reuses it
rather than writing a second opinion, and shares its restart stamp, so the two
schedules cannot restart the node in quick succession however they are set.

**The peer check is mandatory and fails closed.** With neither
`ROLLING_PEER_RPC` nor `ROLLING_PEER_GOSSIP_IP` set the script refuses to do
anything, because a scheduled restart of the only serving node is precisely
the mistake it exists to prevent. The RPC form is the real check and needs
8899 reachable host to host, which it is not by default — measured 2026-12-11,
bc3 to bc2 on 8899 and 8900 both time out while port 22 connects, so the ports
are filtered. One scoped rule per host opens it:

```
sudo iptables -I INPUT -s <peer-ip> -p tcp --dport 8899 -j ACCEPT
```

The gossip form needs no firewall change: it asks this node's own RPC whether
the peer appears in gossip at all. That catches a peer with no validator
running — a peer mid-rebuild, which is the case that matters — but a peer that
is up and far behind still looks present.

```
sudo install -m 755 rolling-restart.py /data/solana/bin/rolling-restart
sudo install -m 644 systemd/solana-rolling-restart.service /etc/systemd/system/
sudo install -m 644 systemd/solana-rolling-restart.timer /etc/systemd/system/

# ON THE SECOND HOST ONLY -- the +2h phase. Installing it on both, or on
# neither, synchronises the restarts this exists to separate.
sudo mkdir -p /etc/systemd/system/solana-rolling-restart.timer.d
sudo install -m 644 systemd/solana-rolling-restart.timer.d-10-offset.conf \
     /etc/systemd/system/solana-rolling-restart.timer.d/10-offset.conf

# Then set the peer in the service unit -- one of the two, the OTHER host's
# address -- before enabling anything.
sudo systemctl daemon-reload
sudo /data/solana/bin/rolling-restart --check   # prints the decision, changes nothing
sudo systemctl enable --now solana-rolling-restart.timer
systemctl list-timers solana-rolling-restart.timer
```

`--check` is safe on a busy node and is the only mode that is. Run it on both
hosts before enabling either, and confirm each prints the *other* host as its
peer: two hosts checking themselves would both pass and both restart.

Thresholds are `Environment=` lines in the unit: `ROLLING_MIN_UPTIME=21600`
keeps the timer from restarting a node the watchdog restarted twenty minutes
ago, and `ROLLING_MAX_GAP=500` hands a node that is actually behind back to the
watchdog instead of restarting it mid-catch-up.

## Log trimming

The validator log grows at about **200 MB/hour** and nothing rotated it. On
2026-12-11 bc2's `validator.log` was **37.5 GB** (one file, back to 2026-12-04)
and bc3's was **44.3 GB** (back to 2026-12-01). That is 5.3 and 4.5 GB/day.

On a 6 TB pool that is not a disk problem, and it was never going to become
one. It is a *usability* problem, and it bit during a real incident: finding
out why bc2 had exited meant `grep` over 37 GB, which costs a minute per pass,
and the answer was in the last few megabytes. A log you cannot read quickly is
a log you do not read.

    sudo ./install-log-trim.sh                  # install + enable the hourly timer
    sudo ./install-log-trim.sh --check          # verify, change nothing
    sudo ./install-log-trim.sh --initial-trim   # also trim a log already oversized

Budget: **~1.8 GB for ~40 hours**. The live file is rotated past
`SOL_LOG_SIZE` (1G) and `SOL_LOG_KEEP` (8) archives are kept, zstd-compressed.

### Why hourly, and why not in `/etc/logrotate.d/`

The config is installed at `/etc/agave-validator.logrotate` and run by
`solana-log-trim.timer`, **not** dropped into `/etc/logrotate.d/`.

At 200 MB/hour the distro's daily `logrotate.timer` would let the file reach
5 GB before looking at it — `size 1G` only rotates when logrotate actually
runs. Hourly against `size 1G` means it rotates roughly every fifth run and
the live file never passes ~1.2 GB.

Putting the config in `/etc/logrotate.d/` *as well* would be worse than
useless: both timers would process it against two different state files
(`/var/lib/logrotate/status` and `agave-validator.status`), so neither would
know what the other had done. `install-log-trim.sh` warns if it finds another
config naming the same path.

### Why `mv` + SIGUSR1 and not `copytruncate`

The validator installs a `SIGUSR1` handler that reopens its log — that is
`agave_logger::redirect_stderr`, and the binary carries the string
`Received SIGUSR1, reopening`. So `postrotate` renames the file and signals
the unit, and the process opens the path fresh. Atomic, no copy, no lost line.

`copytruncate` would copy a gigabyte every five hours and lose whatever was
written between the copy finishing and the truncate landing.

**`install-log-trim.sh` checks for that string in the binary and refuses to
install if it is absent.** Without a USR1 handler, the rename sends every
later line to an unlinked inode and logging stops silently — the file stays at
whatever size it was and nobody notices until they need it. The `--initial-trim`
path checks the same thing a second time *empirically*: after signalling, it
waits up to ten seconds for the reopened file to appear and have content, and
if it does not, it moves the original back and exits non-zero rather than
leave the node writing into a deleted file.

### zstd, not gzip

`zstd -9` gets **11.1x** on this log. Measured, not assumed: a 300 MB tail of
the real file compressed to 26.9 MB in 1.1 s of wall time. gzip gets about 4x
for more CPU.

That ratio is why the budget is spent on `SOL_LOG_KEEP` rather than on
`SOL_LOG_SIZE`. Every gigabyte of live log costs a gigabyte; every gigabyte of
*history* costs 92 MB. **If you want more log, raise `SOL_LOG_KEEP` first.**
Eight archives is ~740 MB and ~40 hours.

`delaycompress` is deliberately off. It exists to avoid compressing a file a
process still holds open, which cannot happen here: by the time compression
runs, `postrotate` has already made the validator reopen the live path.

### `--initial-trim` is destructive, and separate for that reason

Plain `install-log-trim.sh` installs the timer and touches no existing log. It
*warns* if the log is already past the budget, because the first timer run will
then compress all 37 GB into a single archive — correct, but it produces one
3 GB `.zst` and takes a few minutes of CPU.

`--initial-trim` instead keeps the newest `SOL_LOG_INITIAL_KEEP` (2G, which
compresses to ~180 MB) and **deletes the rest**. On bc2 that discarded 35 GB of
2026-12-04 to 12-11 history. Only the newest bytes have ever been wanted, but
that is a judgement about this log, not about logs, so it is opt-in.

### What this does not do

It does not reduce verbosity. Almost all the volume is `solana_metrics`
datapoints at INFO, and dropping the log level would have thrown away exactly
the lines that diagnosed the 12-11 exit: the `bank frozen:` series, and the
four `grow/compact` warnings from the state-store seam. Rotation keeps
everything recent and costs nothing but disk. **Trim the log; do not quiet it.**

bc3 also carries ~460 MB of hand-named experiment logs — `validator.log.arc-run1`,
`.32k-baseline-final`, `.zerocopy1` and so on, from the 2026-11-30/12-01
measurement runs. These are deliberate keeps from research runs, they are not
matched by this config (which names `validator.log` exactly, so its own
archives are `validator.log.1.zst` upward), and nothing here deletes them.

## `TimeoutStopSec=300` is shorter than one settle in five

**Measured 2026-12-11, from `collect.csv`'s `settle_secs` on both hosts:**

| | settles | median | p90 | max | longer than 300 s |
| --- | --- | --- | --- | --- | --- |
| bc2 | 695 | 186 s | 370 s | **1325 s** | **146 (21%)** |
| bc3 | 674 | 190 s | 366 s | **1272 s** | **135 (20%)** |

The unit ships `TimeoutStopSec=300`. So **one settle in five outlasts the stop
timeout**, and a `systemctl stop` issued early in one of those ends in
`SIGKILL` *during* a settle. That is the exact mechanism that destroyed
blockchain3's 527 GB store on the morning of 2026-12-11: the stop timed out,
systemd killed the process, a settle landed inside the last 301 s and carried
the checkpoint to 480152244 against a newest loadable bank of 480149827, and
`boot-follower` then rebuilt from the archive. `store-bank-recover.py` is
unambiguous that an outran checkpoint cannot be rolled back.

### An orderly exit does not start a settle, but it waits for one

`restart-when-coherent` says `0049` stopped the exit path from settling, and
that is still true -- the exit starts no settle. What it does do is **wait for
a settle already in flight**, which then commits and advances the checkpoint.
blockchain3's restart onto the index fix the same afternoon:

```text
15:28:09  settled through 480195362        <- what the pre-stop check read
15:29:53  a flush begins, 457,367 records
15:32:08  systemctl stop issued
15:35:31  settled through 480198362, the flush took 338.1 s
15:35:50  Validator exiting
15:35:57  Deactivated successfully         <- the stop took 3m49s
```

The checkpoint moved 3,000 slots *between the pre-stop check and the post-stop
check*. It stayed coherent only because the bank snapshot kept pace, and the
kill never came only because the settle was already 2m15s old when the stop
was issued, leaving 3m23s of a 338 s flush inside the 300 s budget.

Two things follow, and the second is not yet done:

1. **A pre-stop coherence check proves nothing about the state after the
   stop.** `deploy-binaries.sh` re-checks after the stop and refuses to start
   on an outran checkpoint. Never start a node on the strength of a pre-stop
   check alone.

2. **`TimeoutStopSec` should be larger than the worst settle, not a third of
   it.** The worst observed is 1325 s, so 1800 s leaves headroom; `0`
   (infinite) would also be defensible, since the thing it is protecting
   against -- a hung exit -- is far cheaper than a wiped store. **This is not
   applied on either host.** Until it is, prefer restarting just after a
   settle commits, which is what `restart-when-coherent` already waits for.

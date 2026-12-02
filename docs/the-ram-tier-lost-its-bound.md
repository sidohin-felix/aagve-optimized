# The RAM tier lost its bound, and startup replay is where that shows

> **Superseded in its central claim.** The memory was not in the seam's RAM
> tier. It was in Agave's accounts write cache, one tier upstream, and the seam
> was never written to at all — which is why `flush_through` never ran. This
> document was written against `patches/route2-read-seam/fork-crate/lib.rs`,
> which predates `0017` and so lacks the `bound_residency` pass that already
> bounds the resident set on the read path. See
> `docs/startup-replay-stops-rooting.md`, which supersedes the diagnosis and
> the fix here and lists what still stands — the OOM kills, the swap arithmetic, the
> throughput finding and the watcher flaw all do.

Nine OOM kills in three and a quarter hours. The node never reached
`ReplayStage` once.

```
19:59  20:24  20:49  21:12  21:36  22:00  22:23  22:47  23:15
```

Every run did the same thing: untar the bank snapshot, generate the index from
the store in ten seconds, replay the blockstore from 476134701, and die around
twenty-three minutes in with the kernel's reason in `dmesg`:

```
Out of memory: Killed process ... (agave-validator) anon-rss:31114380kB
Out of memory: Killed process ... (agave-validator) anon-rss:32083196kB
Out of memory: Killed process ... (agave-validator) anon-rss:32582924kB
Out of memory: Killed process ... (agave-validator) anon-rss:29353340kB
```

Thirty-two gigabytes of anonymous memory on a box with sixty-two, sharing it
with an Ethereum node at thirteen and a JVM at eight, and with swap down to
350 MB of its 47 GB. It is not a leak that runs away; it is a climb that lasts
exactly as long as the replay and arrives two gigabytes over the line.

## Not the dirty set

The obvious suspect is the dirty set. An authoritative store holds writes in
RAM until a bank snapshot exists to pair the checkpoint with, so a long replay
with no snapshot request holds everything. That is deliberate, and `0015` put a
valve on it: `AGAVE_STATE_STORE_SETTLE_BUDGET`, four million dirty records,
past which the seam settles anyway and says so in an `error!` line.

The valve never fired. `budget_exhausted=0` in every sample, and the log has no
such line. Four million dirty records is more than this replay produces.

## The resident set, which nothing bounds

The seam's RAM tier holds two different things and only one of them is dirty.
`StateStore::get` makes an account resident on a miss — that is the whole point
of the tier — and a resident record owns its account data on the heap. Replay
reads far more accounts than it writes, so most of what is resident is *clean*.

Clean residents are bounded by one piece of code:

```rust
fn flush_through(&self, slot: Slot) {
    ...
    if let Err(e) = guard.flush(slot) { ... }
    // Bound the RAM tier. The thresholds are against `active_accounts`,
    // which is what the index was sized for; the slab is larger on purpose.
    let active = guard.config().active_accounts;
    if active > 0 && guard.resident() > active * 75 / 100 {
        let want = guard.resident().saturating_sub(active / 2);
        guard.age();
        let freed = guard.evict(want);
        ...
    }
    guard.maintain();
}
```

The eviction pass lives inside `flush_through`, after the flush. So the bound on
the resident set is reachable only through the settle.

In the whole 2.2-million-line log, across all nine runs:

```
$ grep -c "state-store source: flushed" validator.log
0
```

`flush_through` has never run on this node. Not once. So `evict` has never run,
so the resident set has no bound at all, and it grows for every one of the
28,013 slots between the boot bank and the top of the blockstore. Thirty-two
gigabytes over 28,013 slots is 1.14 MB per slot, which is about what a mainnet
slot's worth of newly-touched accounts costs to make resident.

The configured ceiling says what *should* have happened:

```
AGAVE_STATE_STORE_ACTIVE_ACCOUNTS=8388608     -> evict above 6,291,456 residents
AGAVE_STATE_STORE_RECORD_CAPACITY=16777216
```

Six and a quarter million residents is a few gigabytes. The node went to
thirty-two because the test that would have noticed is downstream of a call
that does not happen.

## How it got this way

`0015` is the patch. Before it, the write path settled at every slot boundary,
which is why eviction was put there: a settle happened constantly, so riding on
it was the same as running often. `0015` removed that, for a good and
well-evidenced reason — a store that settles ahead of the newest bank snapshot
cannot be started, and one did reach 475287705 against a bank at 475287653.
After `0015` the settle happens only when something asks for a fastboot
snapshot.

Its comment records the belief that made this invisible:

> Holding costs RAM, which the valve bounds, and costs a crash the writes since
> the last snapshot, which is the same thing a snapshot interval has always cost.

The valve bounds the dirty records. It says nothing about the clean ones, and
the clean ones are the larger number. The patch moved the settle and took the
only bound on the resident set with it, and because `settle_through` fires every
five minutes once `ReplayStage` is up, a running node evicts often enough that
nothing looked wrong. Startup is the one phase with no snapshot requests at
all, and it is the phase with the widest read set.

## The fix

Eviction does not need the flush. `StateStore::evict` drops *clean, unpinned*
residents and reclaims their slots; dirty records are not candidates and are
left alone. There is no ordering requirement against the settle and nothing to
make consistent — a clean resident is a cache entry whose value is already in
MDBX.

So the bound belongs on its own cadence, on the path that grows the set, and not
inside `flush_through`.

One detail decides the shape of it. `put` and `resident` take `&self` -- the
store uses interior mutability, which is why `store()` can write through a read
guard -- but `evict` takes `&mut self`, because reclaiming an arena slot has to
prove no reader holds it and the borrow checker is that proof. `RwLock` is not
reentrant, so asking for the write lock while still holding the read guard
deadlocks. The read guard has to be gone first:

```rust
/// Bound the resident set. Independent of the settle: `evict` drops clean,
/// unpinned residents only, and a clean resident is a cache entry whose value
/// is already in MDBX, so there is nothing to make consistent first.
fn bound_ram_tier(&self) {
    // Cheap test under the read lock, so the common case costs a read lock
    // and a comparison.
    let over = {
        let Ok(guard) = self.store.read() else { return };
        let active = guard.config().active_accounts;
        active > 0 && guard.resident() > active * 75 / 100
    };                                    // guard dropped here, before the write
    if !over {
        return;
    }
    let Ok(mut guard) = self.store.write() else { return };
    let active = guard.config().active_accounts;
    let want = guard.resident().saturating_sub(active / 2);
    guard.age();
    if guard.evict(want) > 0 {
        guard.compact_index();
    }
}
```

and the call site in `store()` goes after the guard is out of scope, on a
counter so the test is not run per account:

```rust
    if let Err(e) = guard.put(record) {
        drop(guard);
        self.lose_track(&format!("put failed at slot {slot}: {e}"));
        return;
    }
    drop(guard);
    self.stored.fetch_add(1, Ordering::Relaxed);
    if self.since_evict_check.fetch_add(1, Ordering::Relaxed) >= EVICT_CHECK_EVERY {
        self.since_evict_check.store(0, Ordering::Relaxed);
        self.bound_ram_tier();
    }
```

`flush_through` then keeps only the flush and `maintain`, and calls
`bound_ram_tier` itself so a settling node behaves as it does now. The
thresholds do not change; what changes is that they are tested during the hours
when nothing settles.

`EVICT_CHECK_EVERY` wants to be large enough that the read lock and comparison
are noise against the replay -- a mainnet slot writes on the order of 1,200
accounts, so something like 100,000 tests roughly every eighty slots, which at
1.14 MB of new residency per slot is ninety megabytes of overshoot at worst.

This is written and not built: the fork checkout this series is applied to is
not present on either the build box or the validator, so the change cannot be
compiled or measured tonight. It is a dozen lines against
`state-store-source/src/lib.rs` and needs no change to `state-store` itself,
whose `evict`, `age` and `compact_index` are already public and already safe to
call without a flush.

## What was done instead, tonight

ZFS ARC was capped at 8 GiB and sitting at 8.05. Dropping it to 2 GiB is
reversible, costs only cache, and is enough to cover a two-gigabyte miss:

```
                before        after
MemAvailable     5 GB         27 GB
SwapFree       0.35 GB        25 GB
ARC size       8.05 GB       1.97 GB
```

That bought real ground: run 9 peaked at 32.7 GB instead of being killed early,
and got to 27,890 of the 28,013 banks — 123 short of the top of the blockstore,
killed mid-replay at slot 476162634. Close enough that the second lever was
worth pulling.

Swap was the binding constraint, not RAM. The box had 49 GB across a 32 GB
`md0` partition and a 16 GB `/swap` file, and the replay drove `SwapFree` from
26 GB to 8 before the kill, with throughput collapsing from 27 banks/s to 2–3
as it thrashed. Root is ext4 with 371 GB free, so:

```bash
sudo fallocate -l 32G /swap2 && sudo chmod 600 /swap2
sudo mkswap /swap2 && sudo swapon --priority -1 /swap2
```

ext4 and not the ZFS pool, on purpose: swap on ZFS deadlocks under memory
pressure, which is the one condition it would be needed in. That takes swap to
78 GB with 57 free.

Thrashing through the last stretch is slow and does not matter, because the
distance is 123 banks. What matters is that **getting past `load_frozen_forks`
once is self-healing**: `ReplayStage` comes up, the fastboot timer requests a
snapshot, `settle_through` calls `flush_through`, and the eviction pass finally
runs. From then on a settle every five minutes keeps the resident set bounded.
The unbounded climb exists only in the window where nothing asks for a
snapshot.

### Three attempts, and why more swap can never win

```
run      banks replayed   reached        committed memory   short by
run  9   27,890           476162634      32.7 GB            123
run 10   31,123           476165886      ~83 GB             62
run 11   36,065           476170813      ~131 GB            ~173
```

Run 11 is the one that settles it. With 126 GB of swap it replayed 36,065
banks — five thousand further than run 10 — consumed all 101 GB of free swap,
and still died. It replayed 29% more banks than run 10 and needed 94% more
memory to do it. The cost per bank rose from 1.17 MB to over 2.7, because the
resident set accumulates and each further bank arrives with more of it already
in RAM. (The swap figures are upper bounds on the validator's own use: under
that pressure the kernel also evicts erigon and the JVM. The superlinearity is
in the ratio, which does not depend on the attribution.)

So each increment of swap buys a longer replay that needs disproportionately
more memory than the one before. There is no amount that wins.

### The throughput is not the problem

Worth stating because it decides what the fix has to achieve. Run 11:

```
replayed 36,112 slots in 2,040s      = 17.7 slots/s
cluster advances                     =  2.5 slots/s
net closure                          = 15.2 slots/s
gap at start 31,185 / 15.2           = 2,052s = 34.2 minutes
actual run length                    = 34 minutes
```

It needed 34.2 minutes and got 34. The node's replay is comfortably fast enough
to catch the cluster from 31,000 slots behind, and it died within two minutes of
the finish line — as it did on all three attempts, at a different finish line
each time, because the line moves while the run is going.

Which means a bounded resident set is sufficient on its own. No re-bootstrap
nearer the tip is needed, and no faster replay: the chase is already won on
throughput and lost only on memory.

**Both of these are mitigations and both must be undone.** The flush measurement that
`prefetch_pre_images` exists to improve depends on ARC residency — 96.9% hit
rate, and the one warm-cache flush that ran at 42.4 us/record against 723.7
cold. Measuring the prefetch against a 2 GiB ARC would measure the wrong thing.
Restore it once the node is past startup:

```bash
echo $((8*1024*1024*1024)) | sudo tee /sys/module/zfs/parameters/zfs_arc_max
sudo swapoff /swap2 && sudo rm -f /swap2
```

Both were undone at 00:55 after the third attempt failed: swap back to its
original 46 GB, `zfs_arc_max` back to 8 GiB, `/swap2` and `/swap3` deleted,
`/` back to 44 GB used. `solana.service` was left stopped rather than looping,
because a run that cannot finish still OOM-kills every 35 minutes and the
kernel log shows `containerd` and `erigon` invoking the OOM killer themselves
under that pressure — the loop was costing the neighbours more than it could
ever gain.

It was stopped with SIGKILL and not through `systemctl stop`'s own `ExecStop`,
which runs `agave-validator exit` and can request a fastboot snapshot. That
would settle a dirty set thirty-six thousand banks deep and advance the
checkpoint past every bank on disk — the unbootable store of `0027`, reached
deliberately. A crash is the case known to leave the pair coherent, and the
checkpoint did stay at 476134701, still bit-identical to
`data/solana/state-store@bootstrap-476134701`.

Neither mitigation is in a config file, so neither survives a reboot — `zfs_arc_max` goes
back to its 8 GiB module default and `/swap2` is not in `fstab`. That is
deliberate while they are experiments. If the box is to keep running this node
before the fix lands, the swapfile should be made permanent rather than left to
disappear at the next boot, and the ARC cap should not.

## The watcher that hid it for three hours

The watcher counted with `grep -c` over the whole log file. Those counts only
ever rise, so nine restarts read as one long run making steady progress:

```
[22:42:22 #61] rs=0 frozen=190183 max=476162714 settles=0 wrote=0 mm=0
[23:02:55 #70] rs=0 frozen=207280 max=476162714 settles=0 wrote=0 mm=0
```

`frozen` climbing past two hundred thousand across a 28,013-slot replay is the
restarts being counted again and again, and `max` frozen solid at 476162714 for
three hours was the real signal: not "replaying lower forks", which is what it
was read as, but "every run ends in the same place". A per-run watcher counts
from the last `Starting validator with` and prints the restart count, so a loop
cannot look like progress.

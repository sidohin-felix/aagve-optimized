# The rolling restart, and the restart that paid for it

2026-12-11. `docs/what-is-left-open.md` proposed staggering the restarts and
called it "the cheapest remaining improvement". This is that change, built
after a restart done by hand the same morning cost a 527 GB re-bootstrap and
demonstrated the premise better than the proposal did.

## The arithmetic

Each node restarts every **eight hours**; the two hosts are **two hours**
apart. A healthy restart takes about ten minutes.

```text
host A   00:00        08:00        16:00        (UTC)
host B         02:00        10:00        18:00
```

Two consequences, and the second is the one that matters more:

1. **The restarts can never coincide.** Two hours against ten minutes is a
   twelve-fold margin, so one node is always serving. That is what makes the
   effect invisible from outside.
2. **Neither node is ever more than eight hours into its cycle.** Saturation
   arrives at around fifteen, so both nodes stay permanently in the half where
   a restart is cheap. The schedule is not just separating the restarts; it is
   keeping each one in the state where it works.

The period is in UTC on purpose. These hosts run CET, and a local-time
schedule moves an hour at each DST transition — the gap between the phases
would be seven hours on one changeover day and nine on the other, and
anything that narrows the separation defeats the point of having it.

## What the eight hours is really buying

From `docs/what-is-left-open.md`'s own measurements, a node at fifteen hours
has ~12.5M residents, `reclaimed` at zero, and settles costing 905 µs/record
against a 613 median. A node at eight has around 6-7M and a gap of zero.

The restart cost tracks that directly, because the stop has to flush the
accounts write cache before the process exits, and `solana.service` allows it
`TimeoutStopSec=300`:

| uptime | resident | stop | outcome |
| --- | --- | --- | --- |
| ~8h | ~6-7M | well inside 300 s | ~10 minutes, as designed |
| ~13h | 12.4M | **exceeded 300 s** | SIGKILL, incoherent checkpoint, rebuild |

The second row is not a projection. It happened.

## The restart that paid for it

blockchain3, 2026-12-11, 13 h uptime, at the tip (gap 15), settling 491,272
records in 322 s. A `systemctl stop` was issued by hand to swap a binary in:

```text
10:29:19  Exit request sent / Waiting for process 556728 to terminate
10:34:19  Stopping timed out. Terminating.
10:34:20  Failed with result 'timeout'
          checkpoint 480152244  vs  newest loadable bank 480149827
10:34:20  boot-follower: archive is 613685 slots behind the tip -- discard and fetch
```

Three things went wrong in sequence, and only the first was unavoidable:

**The clean stop did not finish.** The validator was still flushing when
`TimeoutStopSec` expired, so systemd killed it. That is the unclean exit
`solana.service`'s own comment warns about — "being killed during that costs a
full snapshot reload on the next start".

**A settle landed inside the stop.** Settles on that node run 322 s and
220-670 s apart; the stop timeout is 300 s. Those windows overlap, so a settle
completing during a stop is not bad luck, it is the common case at that
cadence. It committed checkpoint 480152244 while ABS never packaged a matching
bank, and `prod-install/store-bank-recover.py` is unambiguous about what that
means: the store "*cannot be rolled back* to the bank's slot… the only
recovery is to rebuild the store from an archive."

**The start was issued anyway.** `restart-when-coherent --check` printed its
refusal — "This is no longer a settle window. Restarting now means a rebuild;
look before you do it" — and the operator's script ran `systemctl start`
regardless, because the check was written as an advisory line rather than a
gate. By then the store was already lost, so this cost no state; what it cost
was the chance to stop and decide.

The node was the only one serving at the time: its pair was four hours into a
re-bootstrap of its own. So both nodes were rebuilding simultaneously, which is
the correlated failure `what-is-left-open.md` records as costing a day on
2026-12-05.

**What would have prevented it was not a better stop.** It was not restarting
that node at that hour. Which is the proposal this document implements.

## How it is built

`prod-install/rolling-restart.py`, run by `solana-rolling-restart.timer`.

**It does not re-decide when restarting is safe.** `gap-watchdog`'s
`busy_reason` already models that, and every gate in it is there because
something went wrong without it — `pgrep -f` rather than `-x` because
`boot-follower` is a bash script whose process name is `bash`; the activation
anchor because a dead run's slots otherwise read as live; the
bootstrap-versus-stall split because fifteen minutes into a sixty-five minute
fetch looked like a hang. The script imports that module by path and reuses it.
It also shares the watchdog's restart stamp (`/data/solana/gap-watchdog.state`),
so the reactive and scheduled paths cannot restart the node in quick
succession however they are configured.

Every gate fails closed — anything unknown means do not restart — because
skipping a scheduled restart costs one period and a wrong one costs a rebuild:

1. `busy_reason()` must be clear: unit active, a validator running, no
   `follower-up` or `boot-follower`, no bootstrap in flight.
2. Uptime at least `ROLLING_MIN_UPTIME` (6 h), so the timer never restarts a
   node something else restarted minutes ago.
3. The gap must be under `ROLLING_MAX_GAP` (500). A node mid-catch-up has a
   large gap legitimately and belongs to the watchdog, not the timer.
4. **The peer must be able to cover.** Mandatory; see below.
5. The shared restart floor, `MIN_RESTART_INTERVAL` (90 min).

Then it calls `restart-when-coherent`, never `systemctl restart`, so it waits
for the checkpoint to equal the newest loadable bank. A non-zero exit from that
is a *success* for this script: it means the restart was declined and nothing
was touched.

## The peer check, and why it is mandatory

With neither `ROLLING_PEER_RPC` nor `ROLLING_PEER_GOSSIP_IP` set the script
refuses to act. A scheduled restart of the only serving node is exactly the
mistake of 2026-12-11, and a timer that could make it automatically would be
worse than the hand-made version.

Measured the same day: **the RPC ports are filtered between the two hosts.**
bc3 to bc2 on 8899 and 8900 both time out at six seconds, while port 22
connects — so this is a firewall drop, not a closed listener. The real check
therefore needs one scoped rule per host:

```bash
sudo iptables -I INPUT -s <peer-ip> -p tcp --dport 8899 -j ACCEPT
```

With that, `ROLLING_PEER_RPC` asks the peer for `getHealth` and compares
`getSlot` against this node's own frozen slot, which is a genuine health test.

Without it, `ROLLING_PEER_GOSSIP_IP` asks *this* node's RPC for
`getClusterNodes` and looks for the peer's address. That is weaker and its
limit should be stated plainly: it proves the peer has a validator process in
gossip, not that the peer is at the tip. It does catch the case that actually
matters — a peer mid-rebuild has no validator at all, which is precisely
blockchain2's state on 2026-12-11 — but a peer that is up and 50,000 slots
behind still looks present.

## What this does not do

* **It does not fix the memory problem.** Each node still saturates its RAM
  tier; this schedules around it. `prod-install/README.md` is explicit that the
  watchdog is a mitigation and not a fix, and so is this. What grows to 81 GB
  is still not identified.
* **It does not remove `gap-watchdog`.** A node can still lose ground inside an
  eight-hour window — the 2026-12-05 failure was event-driven, a traffic burst
  rather than uptime — and the watchdog is what catches that. The two are
  complementary, which is why they share a restart floor rather than one
  replacing the other.
* **It does not help the correlated case directly.** What it prevents is both
  nodes *meeting* a burst while saturated, which is a real part of that
  failure: a node four hours into a cycle absorbs a 2.3x burst, and one fifteen
  hours in cannot evict and dies.

## Before enabling it

`--check` is safe on a busy node and is the only mode that is. Run it on both
hosts and confirm each names the **other** host as its peer: two hosts
configured to check themselves would both pass and both restart.

```bash
sudo /data/solana/bin/rolling-restart --check
systemd-analyze calendar '*-*-* 00,08,16:00:00 UTC'
systemd-analyze calendar '*-*-* 02,10,18:00:00 UTC'
```

The last two should print phases two hours apart. Installing the offset drop-in
on both hosts, or on neither, synchronises the restarts the whole change exists
to separate — and nothing in systemd will warn about it.

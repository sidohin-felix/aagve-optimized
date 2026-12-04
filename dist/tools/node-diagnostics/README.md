# Node diagnostics

The scripts that produced the measurements in `docs/the-reads-are-serial-and-the-records-are-too-big.md`,
`docs/the-settle-is-the-constraint.md` and
`docs/the-store-will-not-boot-and-four-explanations-were-wrong.md`.

They lived in `/tmp` on the node for a day and a half, which is where a reboot
would have taken them along with the only record of how each number was
obtained. Committed verbatim, defects included, because a measurement tool that
has been quietly edited after the fact cannot be used to check the measurement
it produced.

They run **on the node**, read-only, and most of them want `sudo -n` for the
validator log. Paths are hardcoded to this deployment (`/data/solana/...`).

## Why they are scripts and not ssh one-liners

Stated in `status.sh`'s own header, and it cost three reports to learn: `&&`
inside `awk` inside a quoted ssh argument breaks, and it breaks silently
enough to look like missing data rather than a broken command. Anything with
an `awk` body goes in a file and gets copied over.

## The tools

| | |
| --- | --- |
| `status.sh` | One snapshot: replay rate over four windows, gap against the tip, last five settles, fault counters, RAM tier bounding, memory. The one to run first. |
| `minute.sh` | Appends one line per minute to `/data/solana/log/minute.tsv` — replay, gap, closing rate, RSS, available memory, swap-in, ARC size, idle, settle count. Runs until killed. The shape over hours, which is the only thing that survives a settle landing in the sample. |
| `metric.sh` | Replay slots/s against the cluster's own slots/s over a real window, settles included. Above the cluster rate the gap closes; below it nothing else matters. |
| `gaps.sh` | Distribution of time between consecutive frozen banks: percentiles, how much wall clock goes into gaps over 500 ms, and what the log says at the longest ones. This is what showed replay was waiting rather than working. |
| `arc.sh` | ARC demand-data hit rate, ARC size, replay and tip movement over a 120 s interval. Built for the ARC-sizing experiments; the hit rate alone is misleading, which is why it reports replay movement in the same breath. |
| `net.sh` | NIC throughput and shred supply over 90 s, for the "is it network throughput?" question. It was not. |
| `qd.sh` | **Creates and destroys a scratch ZFS dataset.** Random 4 KiB reads at 1/2/4/8/16/32 threads against real `.sst` files, `primarycache=metadata` so every read reaches the device. This produced the queue-depth result the whole serial-read diagnosis rests on. |
| `settleio.sh` | `iostat -x` through one settle, to see whether the device is saturated or waiting. Waiting. |
| `amp.sh` | MDBX write amplification: device sectors from `/proc/diskstats` across one settle against the encoded value bytes the settle reports. Produced the 20.4x figure. |
| `rstest.sh` | **Creates and destroys scratch ZFS datasets.** Three datasets identical but for `recordsize`, to measure read amplification per record size. Behind the 16K choice. |

## Known defects, left in place

- `status.sh` subtracts a hardcoded cluster rate of **4.66** slots/s to report
  `net`. The repo elsewhere records 4.87, and the cluster was observed at
  3.84–4.9 over the night of 2026-12-03. Treat `net` as indicative only; the
  `gap` column on the same line is the real measurement. `status.sh` also
  assigns `RUN_START` and never uses it.
- `gaps.sh` hardcodes `2026-12-03` in its timestamp grep, so it reports
  nothing on any other date. Change the date to use it.
- `arc.sh` has a dead line (`f1=$(awk ... /dev/null)`) whose output is unused.
- `settleio.sh` prints "140,000 IOPS at queue depth 32; 8,477 at queue depth 1"
  as a remembered reference. `qd.sh` is the tool that actually measures it, and
  reported 8,477 at one thread and 82,185 at eight on this pool. The 140,000
  figure is from a different run and is not reproduced here.
- Several of them detect "a settle is running" by polling a `grep -c` of the
  log for an increment. That works and is why the sampling is coarse; it is not
  a precise trigger.

## The trap that invalidated three experiments

Not in these scripts but in what they were measuring: `OnUnitActiveSec` is a
systemd **list**, so a drop-in *adds* a trigger rather than replacing one and
the shortest interval wins. Four interval changes were made against
`solana-fastboot.timer` while the unit's own `5min` kept firing. Only the
shorter settings took effect; the 1800 s experiment never ran at all, though it
was reported on. If a timer interval appears not to matter, check
`systemctl show <unit> -p OnUnitActiveSec` for more than one value before
measuring anything else.

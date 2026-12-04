# The night the node first tracked the tip, and then would not restart

2026-12-03 into 2026-12-04, mainnet follower, authoritative state store at
tier three. Raw data behind
`docs/the-settle-is-the-constraint.md` (the "It reached the tip" section) and
`docs/the-store-will-not-boot-and-four-explanations-were-wrong.md`.

## `minute.tsv`

147 rows, one per minute, from `dist/tools/node-diagnostics/minute.sh`.
Columns:

```
utc  replay  gap  closing  settling  rss  avail  swapin  arc  idle  settles
```

`replay` is slots/s over a 60 s window and is noisy by design — a settle
stalling replay changes it threefold depending on where the sample lands.
`gap` is slots behind the cluster tip and is the column that means something.
`closing` is the per-second change in `gap`. `rss` and `arc` are GB, `avail`
is GB, `swapin` is KB/s, `settles` is a cumulative count.

What it shows, in order:

- the gap closing from ~10,900 to 600 slots, at +2.3 to +5.0 slots/s, after
  `0039` bounded the switch-bank ancestry walk;
- arrival at the tip at **23:05:37**, and 1 h 24 min holding it;
- steady state as a six-minute sawtooth, gap 2 → 269 → 2, with `replay`
  ranging over 2.7–7.4 purely on sample phase;
- `avail` down to 3 GB and one `swapin` spike to 43,202 KB/s at 00:49:57;
- the last rows at `replay 0.00` are the node stopped, not the node stalled.

## `settles.txt`

262 lines: every `settle timing` and `flushed ... records through slot` line
of the run, timestamped. One settle is two lines — the record-loop timing with
its pre-image carry rate and per-decile microseconds, then the commit with
records written, deleted, hash changes and value bytes.

Three things were read out of this file:

- **Settle cost is ~65 ms per slot replayed whatever the cadence.** Seven
  settles against the slot span they covered gave 196 rec/slot at 476 slots
  down to 104–105 at 2,714–3,393, and flat above that. That flattening is why
  `FLUSH_EVERY_ROOTS` is 3,000.
- **The pre-image carry rate is a memory gauge**, not a settle statistic. It
  fell 100% → 98.2% → 77.4% → 61.4% across the hour at the tip. A record only
  reaches the settle as `PreImage::Unknown` if CLOCK evicted its predecessor
  between two writes, so the read count is the arena eviction count.
- **`prefetch` never equals `flushed + deleted`**, in any settle. The gap runs
  1,249–5,019 and is present in the successful settles as much as the one
  before the failed restart. That retired a partial-batch theory that would
  otherwise have been published as the cause of the capitalization mismatch —
  the prefetch counter is not batch length, because a reader thread that falls
  behind the writer jumps to `cursor + t` and two threads can count one key.

## What is not here

The 4.6 MB log excerpt around the failed restart is on the node at
`/data/solana/evidence/2026-12-04-capitalization-mismatch.log`, kept there
because the store it describes is still in place and the two belong together.
The store itself is 196 GB and has not been discarded.

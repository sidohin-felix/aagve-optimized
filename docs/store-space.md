# Where the store's disk goes

A mainnet bootstrap was observed holding **133 GB of `mdbx.dat` for 49 GB of
account data**. That is alarming until you know which of two things it is, and
there was no way to tell.

## What MDBX does

It never returns pages to the filesystem on its own. A freed page goes on a
freelist and is reused by a later write. So the file grows to a high-water mark
and stays there, and a file much larger than the live data is normal.

What is *not* normal is that mark climbing without end. The difference between
"reusable" and "lost" is the whole question, and `StateStore::space()` reports
it:

| field | meaning |
| --- | --- |
| `high_water_bytes` | how far into the file MDBX has ever written — what it occupies |
| `reusable_bytes` | free pages inside that mark, which later writes will take up |
| `live_bytes()` | the difference: what is actually holding data |
| `map_size_bytes` | reserved **address space**, not disk |
| `reusable_fraction()` | the number to watch over time |

Three MDBX calls, no scan, so it is cheap enough to log periodically — which is
the point, since unbounded growth is a slow outage and the only way to see it
coming is to watch.

## What was changed

The geometry was left to MDBX's own heuristic (`growth_step: None,
shrink_threshold: None`), which is what produced 133 GB for 49 GB. Both are now
explicit:

* **1 GiB growth step.** A 130 GB store grows in ~130 predictable increments
  instead of by doubling. Each growth is a remap, which is cheap; an
  unpredictable file size is not.
* **4 GiB shrink threshold.** Space comes back when that much is free at the
  tail. Deliberately larger than the growth step, so a store hovering near a
  boundary does not grow and shrink repeatedly.

## What is tested

That freed pages are genuinely reused, which is the claim the settings rest on:
write 400 accounts with real payloads, delete them all, write 400 more, and
assert the high-water mark has not nearly doubled. If MDBX were not reusing
pages, a long-running node would fill its disk for no reason — and that test
is the difference between knowing and assuming.

Also that the defaults are explicit rather than zero, since the whole point is
not to leave this to a heuristic again.

## What is not addressed

Behaviour over *months* of mainnet churn. The test covers one delete-and-rewrite
cycle, not a year of them, and nothing here measures freelist fragmentation —
pages that are free but too scattered to satisfy a large write. That is the
failure this reporting exists to make visible before it becomes an outage, not
something it prevents.

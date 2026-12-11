# The seam asked the allocator once per record, and now does not

2026-12-11, branch `perf/pool-the-settle-buffers`. The pooled-buffer half of
`docs/what-is-left-open.md`'s **investigation 2** -- "allocate less, rather
than returning more" -- implemented and measured.

**Read the limits first.** This does not fix the thrash, and the reason is
already measured and written down: see *What this is not* below before
believing anything about it.

## What was asking

Investigation 2 named the pattern but not the call sites. The call sites are
four, and three of them were the same mistake: asking libmdbx for a `Vec<u8>`,
which copies the record out of the memory map into a buffer allocated for that
one call and freed at the end of it.

| where | per | what it asked for | why |
|---|---|---|---|
| `warm_ahead` | prefetched key | 1 `Vec` | copied the record, dropped it unread |
| `flush_prepare` | dirty record | 1 `Box<AccountRecord>` | cloning a record cloned its pre-image |
| `stored_summary` | pre-image read | 2 `Vec` + 1 `Arc` | built a whole record to read four fields off it |
| `read_store` | store read | 2 `Vec` + 1 `Arc` | copied the record, then copied its data again |

The volumes are the point. A settle on a mainnet follower moves 900,000 to
1,400,000 records, so the first two run that many times per cycle. `read_store`
runs on every RAM-tier miss, which is 300,000 to 400,000 a minute whenever the
tier is not absorbing -- the state `docs/research-the-two-problems-are-one.md`
measures on `research/allocate-less`.

`MALLOC_CONF=retain:false` made the *consequences* of that cheap, cutting
jemalloc `allocated` growth 45x. It did not make the seam ask for less, and the
asking is ours. That is the sentence investigation 2 was written around.

## What replaced them

**A thread-local buffer, reused.** `mod scratch` in `crates/state-store`: one
`Vec` per thread, grown once to the largest record that thread has seen and
reused for every read after it. The bytes are still copied; only the allocation
is gone.

The copy is not an oversight. libmdbx offers two decoders that look cheaper and
are both wrong for the prefetch:

* `()` overrides `decode_val` and returns without forming the slice at all.
* `ObjectLength` reads `iov_len`, a field of the `MDBX_val` struct rather than
  of the page.

Neither dereferences the data pointer, so **neither faults the page in** -- and
faulting the page in is the prefetch's entire purpose. A record on an overflow
page would not be touched at all. Copying the bytes is what proves they are
resident, so the pool keeps the copy and removes only the allocation.

The prefetch's readers are scoped threads spawned per settle, so their buffers
are grown and freed with the settle rather than held. The one long-lived
buffer is the settle thread's, at the high-water mark of the largest record it
has read a pre-image for.

**`PreImage::Was` holds an `Arc`, not a `Box`.** Not about sharing across
threads: about what *cloning a record* costs. A dirty record is cloned twice
per cycle -- once by `flush_prepare` taking the batch as a consistent cut, once
more by `put` when the same account is written again inside the cycle and
inherits its predecessor's pre-image. With a `Box`, each clone allocated and
copied a whole record to duplicate an immutable value nobody writes to.

**`codec::fields` reads a stored record in place.** `decode` must allocate --
it returns an owned record whose data is the buffer a served read hands to
Agave. `stored_summary` wanted four header fields and a hash over the data, and
was paying an allocation and a copy for an `Arc<Vec<u8>>` it dropped on the
next line. `decode` is now `fields` plus that one allocation, so there is still
one place where the on-disk layout is parsed.

**`read_store` decodes from the borrowed map.** In a read-only transaction
libmdbx hands back `Cow::Borrowed` pointing into the memory map, and says in
its own zero-copy contract that this is sound for the transaction's lifetime --
and why it must copy in a read-write one. Decoding before the transaction drops
removes one allocation and one full copy of every record read from the store.

## Measured

`crates/state-store/tests/allocation.rs`, a counting global allocator over
20,000 records in the allocator's various size classes, counting every thread.
The workload is a *rewrite* settle and reads against a store that already holds
the keys: a first settle finds nothing on disk, so neither the prefetch nor the
pre-image path allocates at all, and measuring one reports a per-key cost
production never sees.

| phase | before | after |
|---|---|---|
| settle of 20,000 records | 40,051 allocations, 32 MiB | **110 allocations, 10 MiB** |
| per record | 2.00 | **0.01** |
| 20,000 cold reads | 92,000 allocations, 40 MiB | **72,000 allocations, 20 MiB** |
| per read | 4.60 | **3.60** |
| extra allocations per extra prefetched key | 1.996 | **0.000** |

So a settle no longer asks the allocator anything per record: 110 requests for
20,000 records, and the same 110 for 10,000, which is the fixed cost of the
batch vector and eight read transactions. The test asserts that last row rather
than an absolute count, because the fixed costs are allowed to exist and are
not what this is about.

The read path keeps 3.60 per read because two of those are the record it
returns -- its data buffer and its `Arc` -- and one and a half are the
transaction and table handle. What went is the throwaway copy. The halving of
bytes requested, 40 MiB to 20 MiB, is that copy: every record body was being
copied twice.

`put` is unchanged at 1.00 allocation per record, which is the pre-image
capture itself. That was investigation 2's option 2, and it is now closed
negatively -- the allocation is 144 bytes and shares the account body, so there
is nothing there worth the lifetime machinery removing it would need. See below.

## What this is not

**It is not a fix for the thrash, and that was already known.** The branch
`research/allocate-less` tested exactly this hypothesis on 2026-12-07 and
answered it twice, negatively. Its own words, kept because they are right:

> Pooling the per-settle buffers cannot help, because the ARC traffic is the
> store's on-disk pages rather than our heap.

The chain that restarts a node runs: the RAM tier stops absorbing reads, MDBX
read rate rises, ARC fill rises to 156-227 MB/s, the prefetch's 512 MB window
is displaced every 2.3 seconds, the write cursor waits on cold pages, the
settle runs 905 us/record against a 613 median, replay drops below the cluster
rate and the gap watchdog restarts the node. **None of the four call sites
above is a link in that chain.** This change removes allocator requests; the
thrash is page traffic against a 10 GiB ARC on a 527 GB store.

Nor is it a fix for the ~81 GB of anonymous growth in
`docs/nothing-leaked-the-allocator-kept-it.md`. `retain:false` left that at
0.2 GB/hour, and this does not touch what is *held*, only how many separate
requests are made to get it. The honest claim is the one in the table and
nothing beyond it.

**No production number is claimed here.** Everything above was measured in a
test process on a developer machine. Investigation 2's own default was option 3
-- do nothing -- on the grounds that 0.2 GB/hour is not what limits a node's
uptime, and that remains true. What is now also true is that the branch is
cheap, bounded, behaviour-preserving and measured, which was not available
before.

## What it may be worth, and how to find out

Two effects are plausible and neither is measured on a host:

1. **Less allocator fragmentation.** A million variable-sized requests per
   cycle with two generations live is close to a worst case for any allocator;
   `research/allocate-less` put the indirect benefit at "roughly 15% from
   removing per-allocation rounding", which would fit more residents per GB.
   The instrument already exists: `jemalloc_stats`' `allocated` against
   `active` and `resident`, logged every ~5 s.
2. **Less memcpy in the settle.** Two copies of every record body became one
   on the read path. The settle's own decile timings would show it or not.

Both are testable the way `retain:false` was: one host, the other as control,
no re-bootstrap needed. Until that is done, this is a change that provably
asks the allocator for less and is not known to make any node faster.

## What is still open

* **Investigation 2 option 2 is closed, negatively.** Started later the same
  day and abandoned on one measurement: a pre-image costs 144 bytes and one
  allocation per dirty record, not a copy of the account body, because `data`
  is an `Arc`. There is no live set to halve, and pinning the displaced slot
  would cost more than the clone it replaced while spending arena headroom
  `put` needs. The numbers and the reasoning are in
  `docs/what-is-left-open.md`; the property itself is asserted in
  `crates/state-store/tests/allocation.rs`, because the whole argument turns on
  it.
* **The prefetch's copy.** Touching one byte per 4 KB page would warm the same
  pages for a fraction of the memcpy. That changes what warming *means* and was
  deliberately left out of a change meant to preserve behaviour.
* **Everything in investigation 1**, which is what actually stops a node.

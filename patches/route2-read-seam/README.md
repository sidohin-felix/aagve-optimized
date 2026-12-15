# The read seam

Patches against Agave (applying on top of `../tier2-follower`), putting an
alternative accounts store at **tier three** of the load path and then letting
it be the only thing there.

`0005`–`0013` build the seam. `0014`–`0027` are what a mainnet node then taught
it: two of them fix divergences from the cluster, two make the node restartable
at all, one corrects messages that said the wrong thing, one repairs a build the
series itself had broken without noticing, and one puts a budget on the
diagnostic that found the second divergence, because it had grown large enough
to distort what it was measuring. `0017`, the read cache, was held back on a
branch through those diagnoses and merged once replay was finally measured:
0.248 slots/s against the cluster's 4.87, with account loads taking 29.6x
longer than executing the transactions they fed.

| patch | what it adds |
| --- | --- |
| `0005` | the seam: a `ShadowAccountSource` trait, a hook at tier three of the read path, and a hook on the write funnel |
| `0006` | something to put in it: the `state-store-source` crate, the validator wiring that builds one, and the switch that makes it authoritative |
| `0007` | the half of authoritative mode that was missing: the index is not rebuilt at startup either |
| `0008` | refuse to serve or be authoritative from a store that was never bootstrapped |
| `0009` | report the seam state that is in effect, not the one that was requested |
| `0010` | a bootstrap in flight is not a bootstrapped store |
| `0011` | let a fastboot snapshot be requested without exiting, so an unclean shutdown is survivable |
| `0012` | answer index generation from metadata instead of a 37-minute scan of the store |
| `0013` | a node with no TPU can still serve read RPC and forward transactions |
| `0014` | a closed account is not an ephemeral one -- the slot 475287656 divergence |
| `0015` | give an authoritative node a bank it can restart from |
| `0016` | generating snapshots with no interval is not a contradiction |
| `0018` | two messages that said the wrong thing |
| `0019` | a tombstone with nothing visible to shadow still has something to hide -- the slot 475287741 divergence |
| `0020` | the series left the fork's own dev-bins unbuildable, which is how `0019` went untested |
| `0021` | a trace of a sysvar is a trace of every transaction -- the per-key trace had no budget. **Not in the deployed binary; the series ships through `0020`.** |
| `0022` | stop copying every served account twice -- 1.85x replay throughput and 54% fewer page faults, measured |
| `0023` | share the account buffer instead of copying it -- `AccountRecord.data` becomes `Arc<Vec<u8>>`. **12.19 slots/s, 21.9x over control, 2.5x the cluster's 4.87** |
| `0024` | do not populate Agave's read cache for an authoritative source -- a guard, not a fix: the staleness it prevents is unreachable only because the index is empty |
| `0025` | let ledger-tool use the store as tier three, gated on a second env var, for offline replay benchmarking. **Not applied and not buildable here:** adding the dependency forces `librocksdb-sys` to rebuild and its build script cannot load libclang on this box, so `dev-bins` has never built from scratch. Kept so the work is not lost with the build host.** |
| `0026` | write the fastboot bank snapshot at each settle instead of at teardown, so `checkpoint == newest bank` holds by construction rather than by winning a race at exit. **Validated on a live node:** 5 settles, 5 bank snapshots, `checkpoint == newest bank` (476149081 both). Also adds flush timing to the seam. |
| `0027` | wait up to 240s for the fastboot snapshot before exiting, not 5s. The exit path's settle takes 140-170s, so it always timed out and the checkpoint advanced past every bank -- every graceful stop cost a re-bootstrap. **Validated:** 9 settles vs 8 banks before, equal after |
| `0028` | stop startup replay when the root can no longer advance. Past the blockstore's last root, `supermajority_root_from_vote_accounts` cannot infer one in the Alpenglow phases, and an unrooted slot is never flushed out of Agave's write cache -- so replay held every further slot's writes in RAM. **Measured:** rooting stopped after 25,591 slots with the heap at 32 GB, replay carried on ~10,500 more and the heap reached 135.9 GB before the kernel killed it, eleven times. Not specific to this fork. **Validated on a node:** fired at slot 476160349 (`root is 476160349, the blockstore has no root above it`), ReplayStage started twenty seconds later and went on to replay the slots above it. |
| `0029` | ask for a fastboot bank snapshot every 5,000 roots during startup replay, which is what bounds the memory it holds. The machinery was live the whole time -- ABS and the packager are built before replay -- but the only thing asking was `solana-fastboot.timer`, through the admin RPC, whose `post_init` is not populated until after replay. Every firing during all eleven OOM runs was refused. **Validated on a node:** five requests at exactly 5,000-root intervals, five settles committed, five bank snapshots at precisely those slots, heap sawtoothing 11-17 GB instead of climbing, and the node reached ReplayStage. |
| `0030` | say accurately what remains in the blockstore. `0028`'s stop line reported `pending_slots.len()`, which the break drains before reading, so it printed "0 slots stay in the blockstore" while ~10,400 slots did -- and ReplayStage replayed them a minute later. |
| `0031` | evict when it matters, and stop treating a full tier as a lost write. `bound_residency` used `try_write`, which loses essentially every race during catch-up (replay holds read guards; a settle holds the write lock 43-261s), so clean residents grew until the index refused an insert -- and `store` called `lose_track` on the same error `serve` has always treated as back-pressure. **Measured:** filled at 8.4M after ~17 min and 16.8M after ~100 min, with only 71k-358k dirty, so ~16.6M evictable entries sat there. **Builds and unit-tested; not yet validated on a node.** |
| `0032` | grow the index when an insert is refused; do not try to evict. `0031` fired and still lost the write -- `evict` skips dirty and pinned entries, so it freed 0. At the failure the table was **37% loaded**, so `needs_growth` (55%) and `needs_compaction` were both false and the settle's `maintain()` was a no-op too: the refusal is probe-length clustering, not occupancy. `StateStore::grow_index` already existed for exactly this and `crates/shadow-store` had always used it -- only the seam treated `IndexFull` as fatal. Now `IndexFull` grows, `RamFull` evicts. **Builds and unit-tested; not yet validated on a node.** |
| `0033` | finalize the fastboot bank snapshot, or it cannot be booted from. `0026` passed `should_finalize: false`, so every settle-written snapshot lacked `fastboot_version`, `storages_list`, `obsolete_accounts` and `startup_hints` -- and `is_bank_snapshot_loadable` returns false without the version file. **Measured:** 27 snapshots on disk, the 26 from settles and the timer all unbootable, only the one completed by the exit path bootable. So `checkpoint == newest bank` held by slot while every bank but the last was unusable, and `solana-fastboot.timer` has never actually bounded post-crash replay. Nearly free in authoritative mode, where the write path creates no storages. **Builds; not yet validated.** |
| `0034` | take the settle off the store's write lock. The flush held `store.write()` for the whole MDBX transaction -- 60-100 s per settle, every ~5 minutes -- so replay, served reads and `bound_residency` all blocked behind it. **Measured:** six settles in 24 minutes of catch-up took 455 s of 1,473 s wall clock (31%); the node replayed 2.0 slots/s against a cluster advancing at 2.18, where excluding the settles it managed ~4.2. The stall was the entire convergence margin. Raising the interval does not help: wall time scales with records flushed and records flushed scale with slots replayed, so the tax is a fixed fraction of throughput. `flush` needed `&mut self` for one assignment, so it splits into `flush_prepare` / `flush_write` / `flush_install` and the long phase runs under a read guard -- sound because `RecordSlab::reclaim` takes `&mut self` and cannot run while a shared borrow lives. Also adds `ColoredIndex::insert_absent_if_at`, because an account reopened during the settle would otherwise be labelled absent: a wrong answer, confirmed by reverting the guard and watching the test fail. **Builds and unit-tested, both crates; not yet validated on a node.** |
| `0035` | one settle at a time, stated rather than assumed. The write lock was doing a second job nobody had written down: two settles could not overlap, because the second waited for the first. Under `0034`'s read guard they can, and each computes its lattice-hash delta against the total it read at the start -- so with MDBX serialising the transactions, the second commits a total derived from a base the first had already moved, and the next restart is refused with a bare capitalization mismatch. Not reachable today: every settle arrives through `handle_snapshot_requests` on the single `solBgAccounts` thread. But that is a caller two crates away, and `0034` started relying on it silently. An uncontended mutex per settle makes it local and logs if Agave ever stops serialising them. |
| `0036` | seal the store when the last bank snapshot has been written. `0027` made the exit path wait 240 s for its fastboot snapshot and that works -- the snapshot lands. What it does not do is stop ABS from handling a request already queued behind it. **Measured on a graceful stop:** the exit snapshot was written for 476872707, ReplayStage stopped, and 25 s later a queued request settled the store through 476872992 whose bank the packager never wrote. Checkpoint 285 slots above the newest bank, unbootable, a re-bootstrap -- the exact cost `0027` exists to avoid, through a different door, and `0027`'s own comment claims the ordering is safe. Fixed with a seal rather than more ordering: a new `ShadowAccountSource::seal`, no-op by default, set from the exit path, after which `settle_through` refuses. The caller already declines to take a snapshot it cannot vouch for, and the slots above the last bank are re-replayed from the blockstore next start. |
| `0037` | print the settle's timing shape, so the prefetch question can be answered. The seam's companion to shadow-run `d3a266e`: state-store returns the diagnostics and does not log, this prints them. One line per settle -- keys handed to the prefetch, how many of its eight threads opened a read transaction, elapsed, and the per-record cost of each tenth of the sorted batch. The two explanations for a settle at ~650 us/record have different signatures in that line: a prefetch that never ran shows `readers_ok=0` (possible, because both early returns were silent), and one overtaken by ARC eviction shows eight good readers with the cost climbing across the deciles. **No behaviour change.** |
| `0037a` | report how many pre-images were carried rather than read -- the companion to shadow-run `0589aee`. Numbered `0037a` because it was exported late: it sits between `0037` and `0038` in the fork's history, and `0038`-`0041` were already referenced by number in the docs and in `measurements/tip-tracking-2026-12-04/`. Its own reasoning turned out to be the useful part: "a large read share means the RAM tier is being evicted between a write and its settle, which is a memory-sizing problem rather than a store problem". **Measured at the tip:** the carry rate fell 100% -> 98.2% -> 77.4% -> 61.4% over an hour with `mem avail` between 3 and 14 GB, which makes it the cheapest memory-pressure gauge in the system -- already logged every settle, and unlike RSS or `swapin` it reports pressure on the structure that matters. |
| `0038` | instrument `process_switch_bank_events`, which was 43-95% of the replay loop. Twenty consecutive samples with `wait_receive_elapsed_us` zero in every one -- replay had ~30,000 complete slots in front of it and no time to replay them -- while `perf` put the whole function at 0.23% of that thread's cycles. So it blocked rather than computed, and nothing said on what. `Drop` reports, so all six early returns are covered and `outcome` names which was taken; it logs only above 20 ms. **No behaviour change: it picks the fix rather than being one.** |
| `0039` | bound the switch-bank ancestry walk at 1,024 ancestors. **Measured by `0038`, 31 samples at 29,700 slots behind:** mean 362,453 us per call, 29,649 ancestors walked, `get_slot_meta_for_block_id` 86.5%, `bank_forks` locks 0.0%, `clear_slots` 0.0% -- every call ending in `outcome switched` having cleared nothing. `0028`'s shape: Alpenglow machinery whose cost scales with how far behind the node is. The request is kept, not dropped, so it is retried once the walk would be short. **Validated on a node: replay 3.15 -> 10.41 slots/s, switch share 68-95% -> 22-32%, net -1.51 -> +5.75 against the cluster, and the gap closing for the first time.** `perf` delayed this by a day: 0.72% *of cycles* for the walk, read as though it were a share of wall clock. |
| `0040` | rate-limit `0039`'s decline log on a counter instead of `target % 2_048`. The target advances ~4 slots per call, so it almost never landed on a multiple: the decline path ran constantly and logged nothing, and the bound was confirmed by the *absence* of probe lines rather than by anything it said. `0030` exists for this exact mistake, and this one was made in the same file while writing the comment that cites it. |
| `0041` | flush every 3,000 roots instead of on a wall-clock timer. Slots rather than seconds, because the dirty set is driven by slots replayed: at 11 slots/s a 30-minute timer accumulates 19,800 slots of changes and at 4.66 it accumulates 8,400, so a slot interval holds it constant and self-adjusts. **3,000 is where the measured dedup curve flattens** -- seven settles gave 196 rec/slot at a 476-slot span falling to 104-105 at 2,714-3,393, and flat above that. So a longer interval buys no throughput (the settle is a fixed ~65 ms per slot replayed whatever the cadence) and costs linearly more pinned memory and crash exposure. Costs ~315k records pinned (~0.8 GB) and ~11 min of re-replay after an unclean exit. Uses `0029`'s `request_fastboot_snapshot`. **Replaces `solana-fastboot.timer`, which must be disabled with it** -- and records the trap: `OnUnitActiveSec` is a systemd *list*, so a drop-in adds a trigger rather than replacing one and the shortest wins. Three interval changes were made before anyone noticed the unit's own 5min was still firing. |
| `0042` | decline a checkpoint the store cannot honour, and do not lose track over it. The companion to shadow-run `233f26c`, which makes `flush_write` refuse when the batch reaches past the slot it is being committed under. Two things follow for the seam. It must not `lose_track`: the dirty marks are restored and nothing was dropped, so the store is still a complete record, and the old comment on that arm said softening it would be "a second change hiding inside this one" -- this is that change, scoped to the refusal, leaving a failed transaction fatal. And it must not report success: `settle_through` inferred the outcome from `is_trustworthy`, which only holds while every way of not committing is also a loss of track, so a refusal would have told the caller the snapshot was safe and a bank would have been written for a slot the store never reached -- the same unbootable pair from the other side. `flush_through` now returns whether it committed. **Measured context:** the request named bank slot 477172097 at 00:28:58 and the cut was taken at 00:31:38, ~643 slots later; not settle queueing, since the `settling` mutex's warning has 0 occurrences in the entire log. |
| `0043` | cut at the slot boundary and hold the cut until its bank snapshot is asked for -- the fix for the failure `0042` only makes loud. A settle labels its commit with the bank slot of the request that asked for it and commits whatever is dirty, and those are fixed minutes apart (the request when its bank roots, the cut when the settle runs) with replay rooting slots in between. New `ShadowAccountSource::expect_snapshot_at`, default no-op, names the slot in advance; `0041`'s requester calls it through `AccountsDb` before asking Agave, which it can because we own that requester. The seam then cuts in the write path when the first write for the next slot arrives -- every write for `previous` has come, none above it is applied -- and holds that cut, tagged, for `settle_through` to commit. Ordering works because `0041` asks *before* `check_and_handle_new_root`: the store has writes only through R-1 when the expectation is set, rooting flushes R, and R+1's first write fires the boundary at R. A cut tagged for another slot is handed back rather than dropped, and so is one outstanding at `seal`, because dropping it leaves its records clean and unwritten. **Needs shadow-run `3ba5d9b`:** a held cut owns its records, since waiting exposes it to every `reclaim` and a freed arena slot gets reused -- measured there at 210,435 lamports written instead of 30,435. |
| `0044` | wait for the boundary cut, and refuse a label the store has not been handed -- the two defects `0043` shipped with. **`0043` was inert, measured on a live node:** ten consecutive settles, ten cuts of *zero* records, every one taken AFTER the settle it was meant for had already committed. `settle_through` checked once for a held cut and fell straight through to a fresh one, and a cut can only be taken when the write path sees a write ABOVE the slot -- the only moment the store provably holds exactly that slot's state -- which lands a few seconds later. It now waits, bounded by `CUT_WAIT_MS=30s`, and only when one is coming: `expecting` still naming this slot means the boundary has not been reached. The settle it gates takes 110-155 s, so a 4 s wait costs nothing it does not save. **The second fix is the direction `flush_write` cannot see.** It compares the batch's reach against the label, catching contents that are too *new*; contents that are too *old* are equally unbootable and were unchecked, because a batch reaching below its label is legitimate when the slots in between wrote no accounts and only the seam can tell that from writes that have not arrived. `settle_through` now refuses when no boundary cut was taken and `last_slot` is below the label -- which needed `last_slot` read *before* the `fetch_max` that advances it, one line earlier being how the check came to be missing. |
| `0045` | never hold the store lock and the held-cut mutex at once. A lock-order inversion present since `0043` and made far more likely by `0044`: the write path took `store.read()` then `held_cut.lock()`, while `take_cut_for` took `held_cut.lock()` then `store.read()` to hand back a stale cut. Both are reader-side so they coexist -- **until `flush_install` queues for `store.write()`**. An `RwLock` that blocks new readers behind a waiting writer then deadlocks the pair: the write path holds `store.read()` waiting for the mutex while the settle holds the mutex waiting for `store.read()` behind the writer. `0043` survived 11 discards on this, which is luck rather than safety, and `0044` turned one check per settle into up to 600. Neither path now holds both: each takes the value out of the mutex, lets the guard drop at the end of the `match`, and only then acquires the store lock to discard. Found by reading the patch for deployability rather than by it failing. |
| `0046` | **revert `0043`, `0044` and `0045`**, keeping `0042`. The held-cut design rested on an ordering that cannot occur: a cut is only taken when the write path sees a write above the target slot, those writes are applied by the accounts background thread, and that is the thread the settle runs on -- so a settle waiting for the boundary blocks the only thread that could reach it. **Measured twice under `0045`:** the cut arrives 70 ms and 103 ms *after* the settle commits, holding 0 records, which is the write path resuming the instant the settle lets go. And nothing needed it: `handle_snapshot_requests` calls `force_flush_accounts_cache()` on that same thread immediately before the settle, guaranteeing every root <= R is already in the store, so the fresh cut *is* slot R's state and `0042` refuses anything that is not. Agave's own comment there names the one case that breaks it -- `max_flush_root` can exceed the snapshot slot once more than `MAX_CACHE_SLOT` rooted slots pile up, which is when the node is far behind, and is exactly the 643-slot overshoot of 2026-12-04. Refusing is correct there: a collapsed view cannot represent a slot whose successors it has already absorbed. Removes a 30 s wait per settle, a wasted cut and discard per settle, and `expect_snapshot_at` threaded through three crates. **`0042` is the fix.** |
| `0047` | grow the index until the write fits, not once. `0032` made `IndexFull` grow instead of being fatal, but it grew exactly once and retried exactly once -- and on 2026-12-04 that ended the node: the table was already at 2^27 slots, one further doubling did not admit the key, and the write was declared lost. In authoritative mode a lost write stops the store serving, and replay with no accounts index to fall back on halts outright -- **32 minutes with no bank frozen** while the node went on ingesting shreds and finalising blocks, so every external sign said healthy. One attempt was never a reasoned bound: `TableFull` is a statement about probe length, not free space, and `compact_index`'s own doc records that inserts start failing above ~60% **occupancy**, where occupancy counts tombstones -- so whether a single rebuild clears the offending chain is luck. Now up to four attempts, compaction first when tombstones are present (a rebuild at the same size, against growing's rebuild into twice the memory), and the failure log reports live, tombstones and occupancy instead of only the slot count -- which is why the first failure was not diagnosable from the log at all. **Validated on a live node, and it proved its own premise.** First firing, blockchain3 2026-12-04 22:09:07: `index full at slot 477498480 (TableFull); grew, now 67108864 slots, 7.2% occupancy; placed on attempt 1`. Refused an insert at **7.2% occupancy** -- which is the entire argument for this patch confirmed by measurement, since it settles that `TableFull` is probe-length clustering and not want of space. The occupancy figure exists only because this patch added it; the message it replaced printed the slot count alone, which is why the failure that cost the afternoon was not diagnosable from the log. Replay continued at 7.68 slots/s with no lost write. |
| `0048` | a lost write ends the process instead of being survived. `lose_track` logged an error and returned, and Agave carried on -- which is how 2026-12-04 cost a re-bootstrap rather than a restart: the store stopped serving at 16:45, replay died with it (authoritative mode has no accounts index to fall back on), and the node went on ingesting shreds, finalising blocks and answering RPC for **32 minutes** with every external check saying healthy. By the time anyone looked, Alpenglow would no longer let it replay its backlog. Restarting is cheap and drifting is not, so drift is what this makes impossible. Exiting is sound rather than drastic: `serving` and `authoritative` are already false by the time `lose_track` is reached, so every read would have to come from an index nothing has been writing -- there is no degraded mode left. The hazard is *when* it exits: the seam commits MDBX and ABS packages the bank snapshot afterwards, so dying between those leaves the checkpoint above the newest bank, the one state a node cannot start from. `die()` waits out an in-flight settle, then gives ABS a grace period. It waits with `try_lock` in a loop and never `lock`, because `lose_track` is reachable from the settle path itself where this thread already holds `settling`. **Needs `Restart=on-failure` in effect to be worth anything.** The unit already sets it; what defeats it is a leftover `99-no-restart.conf` drop-in from a supervised debugging run, which is exactly what was found on blockchain3. Check `systemctl show solana -p Restart`, not the unit file. |
| `0049` | an orderly exit must not settle, because settling poisons its own restart. `Drop for StateStoreSource` flushed through `last_slot`, and that one line cost three re-bootstraps on 2026-12-05. A settle commits a checkpoint at the slot it is handed, and `last_slot` is the newest slot ever written -- far past the last slot ABS packaged a bank for -- so every orderly exit left the checkpoint ABOVE the newest bank, the one state a node cannot start from, and `follower-up` could only rebuild from the archive. **The night's five crashes separate cleanly and prove it.** Three ran this destructor (the settle-overrun deaths at 23:25, 00:58 and 03:39) and every one needed an 80-minute rebuild. Two did not, because SIGKILL runs no destructors (the OOM kills at 01:59 and 02:52), and both restarted clean at checkpoints 477506671 and 477521671 -- exactly two of that run's own settle slots. Being killed was strictly better than exiting politely. Not settling loses nothing: MDBX is transactional, so the store on disk is already consistent with its last committed checkpoint, and the dropped RAM tier's slots are replayed again from the blockstore. The price is re-replaying up to one snapshot interval -- 3,000 to 5,000 slots, six to ten minutes -- against an 80-minute rebuild. It does **not** fix the millisecond race `0048` guards, where a settle commits and the process dies before ABS writes the matching bank; it removes the systematic case. |
| `0050` | never flush rooted slots past the snapshot root into a collapsed store -- **the defect `0046` named and left standing.** `flush_accounts_cache` does two flushes: the first is bounded by `requested_flush_root` and correct, the second (`flush_rooted_accounts_cache_without_clean`) passes `None` as the bound and so writes *every* rooted slot, including slots above the snapshot root, whenever `should_aggressively_flush_cache()` is true. Harmless and useful for Agave's own storage, where each slot is a separate append-vec; unsound by construction for a view with one current value per pubkey, which cannot be rolled back, so a single account written above the snapshot root makes the store unable to describe that root at all. It then refuses the checkpoint -- correctly -- and `handle_snapshot_requests` treats a refused settle as fatal. **Measured 2026-12-05:** with `--accounts-db-write-cache-limit 2GB` the gate is open almost permanently (the cache passes 2 GB after ~229 slots at 8.75 MB/slot), so this ran at essentially every snapshot request and pushed **624-857 rooted slots** past the snapshot root -- three deaths in six hours across two hosts, each costing a rebuild. The log proves it from both sides: `num_excess_roots_flushed=857i` against a refusal reading `checkpoint 477528673 for a batch that reaches slot 477529534`, 861 slots apart. Nothing is lost by skipping it: those slots are rooted, so the next request flushes them through the bounded pass under a label the store can honestly claim. What is given up is Agave's only bound on cache growth above the snapshot root, and the bound becomes the snapshot interval instead (~8.75 MB/slot). `0043`/`0044`/`0045` tried to fix this from the store side by cutting the batch at the boundary and `0046` reverted them, because a settle waiting for the boundary blocks the very thread that would reach it. `0046` identified this flush as the one case that breaks its reasoning. This is that case, fixed at its source -- and it makes the write-cache limit inert for such a node, so no tuning is load-bearing. |
| `0051` | record the memory the snapshot interval actually pins, which is **30x** the figure the constant documented. `FLUSH_EVERY_ROOTS` claimed "~315,000 records pinned, about 0.8 GB" -- true, but that is the *store's* share and the smaller one. Agave's own write cache holds every rooted slot not yet flushed and only servicing one of these requests flushes it: measured **8.75 MB/slot** on 2026-12-05 from `accounts_cache_size` climbing 21.24 GB at 2,335 slots to 22.64 GB at 2,495. So live replay at 3,000 pins **~26 GB** and startup replay at 5,000 (`FASTBOOT_REQUEST_EVERY_ROOTS`, `ledger/src/blockstore_processor.rs`) pins **~44 GB**, as anonymous memory that swaps rather than being reclaimed. This became load-bearing with `0050`, which gated off Agave's own trimming of that cache, so **the interval is now the only thing bounding it** -- raising it raises a hard memory ceiling. Also names the two OOM kills of 2026-12-05 (01:59, 02:52) as this cache rather than a leak; both restarted cleanly because SIGKILL runs no destructor and so could not walk the checkpoint past the bank. Comment only: no generated code changes, so the deployed binary is unaffected and was not rebuilt. |
| `0052` | **superseded by `0056`; the patch file was removed 2026-12-14.** It never reached the fork -- `0053` was cut from a tree without it, so the two shared a pre-image blob `704ff18` and the series stopped being a chain. `derive.py` places whichever of the pair it meets first, so leaving both in dropped `0053`, `0054` and `0056` instead. The change itself is in `0056`, rebased onto the tip; what follows is why it was written. Log the slot-leak gap, the number nothing recorded. `StateStore::record_slots_live`'s own doc names this failure before it happened -- "a replaced record keeps its slot until the next reclaim. **A gap that grows without bound is a slot leak**, which shows up as `RamFull` long before the configured capacity is really in use" -- and neither it nor `resident()` was ever logged, so when it happened there was nothing to look at. On 2026-12-05 blockchain2's jemalloc **`allocated`** (live bytes, not reservation) grew **16.1 GB to 82.5 GB over seven hours** while replay fell from 4.67 slot/s to 1.26, below the cluster rate, after which the gap could only grow; a restart returned it to 14.9 GB. Six explanations were measured and cleared first: the accounts cache (0.74 GB over 83 slots, so `0050` is innocent), RocksDB (1.23 GB over 23 column families), jemalloc retention (real but secondary -- `allocated` itself grew), a fixed `record_capacity` reservation (the reservation grew with uptime, 19.6 GB at four minutes to 119.6 GB at eleven hours), the slab's pending list (`maintain` reclaims it every settle, at this very call site), and "swap once touched is never returned" (returned 30 times, 77.6 GB). The remaining candidates are all bounded in theory -- the slab by `record_capacity`, pre-images by batch size, the index by capacity -- so one bound is not holding, and these four numbers say which. Logging only, no behaviour change. |
| `0053` | one eviction policy, not two, and make its floor a knob. **Row added 2026-12-14; the patch landed 2026-12-12 and was never listed here.** The settle path carried its own inlined copy of the tier-bounding logic and the copy had drifted into both mistakes `shrink()`'s comments exist to record: it called `age()` before evicting, stripping CLOCK's second chance from every entry at once so the pass took the hottest records as readily as the coldest, at every settle; and it compacted only when eviction freed something, which is verbatim the `0031` bug. The settle path now calls `shrink()` itself. Adds `AGAVE_STATE_STORE_EVICT_TRIGGER_PCT` (default 75) and `AGAVE_STATE_STORE_EVICT_FLOOR_PCT` (default 50), so the floor is settable rather than hard-coded, and logs resident before and after with `index_report()`. |
| `0054` | say what is in the probe window when an insert is refused. The log named the slot count and the occupancy and nothing about the window that actually refused the write, so every reading of it was a guess. bc2 refused at **13.0% occupancy** on 2026-12-13 and, after the table doubled, at **7.6%**. Tombstones are not the explanation, on two independent grounds: a tombstone is `is_free_for_insert`, so the first one in a probe sequence takes the write and a window full of them *accepts* an insert; and this arm only reaches `grow_index` when `index_report().tombstones` is 0 -- it compacts otherwise -- so "grew ... placed on attempt 1" says the index held none at the refusal at all. `occupancy` counts tombstones too, so they were not hiding in that figure either. What a refusal needs is `max_probe` consecutive slots held by live entries, none matching the key, and at a load of 0.13 a run of 64 is about **1e-56**. The window is read *before* the compact-or-grow, because a rebuild moves every entry and the window that refused the write stops existing the moment either runs. `worst_slot` is the number to read: several entries naming one arena slot is a **double-retired record** -- the slot holds one key's record, so `put`, which matches on `key_at(arena_slot) == key`, can never match the others, never replace them and never free them, and `rebuild_into` rehashes the set to one start, packing a contiguous run every grow reproduces. That is why 2026-12-11's four attempts, doubling to 2^31 slots, kept refusing the same write at 0.2%. One entry per slot instead means ordinary clustering from linear probing, and the table genuinely wants to be bigger. Logging only. |
| `0055` | compile jemalloc's heap profiler in. `stats_print` says where the bytes sit by size class but never who asked for them: on bc2's 2026-12-14 06:00Z exit, **8.91 GB allocated** with **5.36 GB large across 98 extents**, of which the record slab and the index were two single allocations of 2 GiB and 512 MB, while the rest -- hundreds of extents between 0.3 and 10 MB -- match no structure Agave reports a size for. Only a stack will name those. jemalloc reported **`config.prof: false`** because the workspace pinned tikv-jemallocator with `unprefixed_malloc_on_supported_platforms` and `stats` and not `profiling`, so tikv-jemalloc-sys never passed `--enable-prof`. The `opt.prof` and `prof_dump` strings present in the binary are jemalloc's mallctl **name table**, there in every build whether or not the profiler is: reading them as evidence the feature existed was wrong. Every `prof*` pair was in fact rejected -- and a rejected pair makes jemalloc **discard the whole `MALLOC_CONF`** with a warning nobody reads, which would have silently taken `retain:false` with it, so test any change with `MALLOC_CONF="<string>" agave-validator --version` and treat a `<jemalloc>:` line as a rejection (except `failed to open <prof_prefix>...`, which only means the dump directory is absent). With the feature set the build reports `config.prof: true` and `config.prof_libgcc: true`, so backtraces unwind without libunwind. The profiler stays inert until `MALLOC_CONF` turns it on, so this costs a branch per allocation and nothing else by default. |
| `0056` | log the slot-leak gap, rebased onto the tip. `0052`'s change, which had never reached the fork, so this logging has been in no binary ever deployed. `StateStore::record_slots_live`'s own doc named the failure before it happened -- "a replaced record keeps its slot until the next reclaim. **A gap that grows without bound is a slot leak**, which shows up as `RamFull` long before the configured capacity is really in use" -- and neither it nor `resident()` was logged, so when blockchain2's jemalloc `allocated` grew **16.1 GB to 82.5 GB over seven hours** on 2026-12-05 there was nothing to look at. Read it as: `resident` is index entries, `slots` is arena records, and the difference should be small and steady -- never zero, since a negative-cache entry owns a record too. `reclaimed` persistently zero while the gap grows says retirement is not happening; both growing together says retirement happens but something else holds the records. Worth more now than in December: the slab allocates in chunks as of the chunked-slab change, so `memory_bytes` reports what is really held rather than the whole configured capacity, and this gap is what says whether the slots behind it leak. Logging only. |
| `0057` | log whether the RAM tier is absorbing, because nothing ever said. `StoreStats` has counted `ram_hits`, `store_reads`, `store_misses` and `negative_hits` since it was written and never logged one of them, so the only answer to "is the tier absorbing?" was to infer it from process memory. On 2026-12-15 that cost a day. `AGAVE_STATE_STORE_EVICT_TRIGGER_PCT` was lowered to 30 to bound a tier that grows ~200,000 residents a settle and is released only by the 6-hourly restart; at 30% the gate in `bound_residency` is always open, so the read-triggered eviction ran **every 50,000 reads for six hours**. Each evicted account returned through `read_store` on the next miss, and `read_store` runs `codec::decode`, which mints a fresh `Arc<Vec<u8>>` that `serve` then hands to Agave. Heap dumps either side put **58.2 GB** in that one call site against **864 MB** on the run before; blockchain2's swap peak went **21 GB to 70 GB to 108 GB** across three runs while blockchain3, left on the defaults, held 13.7-15.0 GB. None of it was visible: `bound_residency` logged at `debug`, which the default level drops, so the path that ran tens of thousands of times left no trace while the settle path's `tier shrink` -- five lines -- was all there was to read. This raises that line to `info` (it cannot be chatty at the default trigger, since it returns before logging unless residency is already past it) and adds a `tier reads` line to the per-settle report: ram hits, negative hits, store reads, store misses, and the hit rate for the settle and since start. **Deltas, not totals** -- a tier that stops absorbing moves `store_reads` by millions inside one settle while the cumulative figure looks much as it did an hour ago, which is exactly how this stayed hidden. Logging only, no behaviour change. |
| `0058` | compact before growing, because the tombstone gate never opened. A refused insert went straight to doubling the index every time: the compact-first branch was gated on `before.tombstones > 0`, and this arm's own comment already recorded that it "only reaches `grow_index` when `index_report().tombstones` is 0". Both statements true, so the branch never once ran. On 2026-12-15 at 15:56 that took **16,777,216 slots to 67,108,864 to hold 3,529,232 entries** -- 5.3% occupancy -- one hour into a run. The refused window was 64 occupied slots, 64 distinct arena slots, zero tombstones and **nine distinct fingerprints**: a fingerprint is 11 bits, so 64 independently hashed keys give about 63 distinct, and nine means roughly nine keys holding seven index entries each. That is orphaned entries, not load -- an entry whose slot was retired, reclaimed and handed to another account, which `probe` can never match, `put` never replaces and `evict` never reaches. Growing is the wrong answer to it: `rebuild_into` rehashes an entry by the key its slot holds *now*, so an orphan lands on that key's home and the contiguous run is rebuilt intact somewhere else, which is also why 2026-12-11's four doublings to 2^31 slots changed nothing. `compact_index` drops orphans as of the colored-index change that added `dropped_orphans`, so a same-size rebuild now clears what these refusals are made of: attempt 1 compacts unconditionally, attempt 2 and after double as before. If a run is ordinary clustering after all the cost is one extra rebuild, measured at 213 ms per 1.8M entries, before the table doubles anyway. The log now says which it was -- "compacted N orphaned entries and M tombstones" -- because reporting the tombstone count alone would have claimed compaction had nothing to offer in exactly the case where it had everything. **Corrected by `0059`: the run is not orphans.** This compaction ran on 2026-12-15 at 17:34 and reported `0 orphaned entries and 0 tombstones` while refusing the same window at the same bucket, which rules the orphan reading out -- every entry in the run describes the slot it names. See `0059`. |
| `0059` | report the duplicates a compaction drops. `0058` read the nine-fingerprint window as orphans. It is not: that patch's own compaction ran at 17:34 on 2026-12-15 and reported **0 orphaned entries and 0 tombstones** while refusing the identical window -- same bucket 336815, same fingerprint 459, same 64 occupied slots, same nine fingerprints -- as the 15:56 refusal on the previous binary. Every entry in the run still describes the slot it names, so no orphan check can see any of them. They are **duplicates**: one key holding several entries, each naming its own arena record, and every one of those records holding that same key. `put` makes them. It calls `lookup` first, `lookup` goes through `probe`, and `probe` gives up after `max_probe` steps -- so when a key's entry sits beyond that from its home the lookup misses, `previous` is `None`, and `put` allocates a fresh record, adds a second entry and never retires the first, because the retire is guarded by that same `previous`. One extra entry and one leaked arena record per write, piling into a single run because every entry for one key shares a home and a fingerprint. What strands the first entry is `rebuild_into`, whose reinsert loop ran `for step in 0..len` -- the whole table -- while `probe` and `put` are both capped at `max_probe`; the colored-index change this patch accompanies caps it, which makes "every entry is within `max_probe` of its home" an invariant and so makes the duplicate impossible to create. It also dedupes while it walks, which is the only place duplicates are visible at all, and retires the dropped entry's record through a new `KeyStore::retire_slot` so a leaked entry is not traded for a leaked record. A restart clears the backlog by itself -- the arena is rebuilt from MDBX on demand -- which is why the refusal reappeared about 1.5 h into each run rather than persisting. The log line gains the duplicate, unplaceable and stranded-dirty counts, so the next refusal says which of the three it actually is. |

## What the node taught the seam

Three of these came from one night on mainnet, and the shape of each is worth
keeping, because they are the same mistake in different places: **tier three has
more consumers than the read path**, and each one that the seam missed answered
confidently rather than failing.

* `0014`: `is_ancestor_zero_lamport` asked the accounts index directly, and in
  authoritative mode that index is empty, so it answered "no such account" for
  everything the store holds. Its caller reads that as *ephemeral* -- created
  and closed inside this slot, therefore unable to affect any hash -- and drops
  the zero-lamport tombstone. Every account closed during replay kept its last
  live value. The tell was in the metrics the whole time:
  `num_ephemeral_accounts_skipped` equalled `num_removed_accounts` in every
  slot, i.e. all of them.

* `0015`: the store advances on every flush; the bank's capitalization, lattice
  hash and blockhash queue come only from a snapshot. Nothing was writing one,
  because `--no-snapshots` leaves Agave in `SnapshotUsage::LoadOnly` and that
  gate refuses even an explicitly requested snapshot. From the first flush the
  two described different moments and the node could not start at all. A stock
  node survives its append-vecs running ahead of the last bank snapshot because
  the snapshot records which storages belong to it; this store is one collapsed
  view keyed by pubkey and cannot be rolled back, so it must not run ahead.

* `0016`: and then the flag that fixed `0015` was refused by Agave's own
  startup validation, which treated "generating snapshots" as "generating
  archives on an interval".

* `0019`: the *fourth* consumer, found after `0014` had already been called the
  fix. `do_flush_slot_cache` drops a zero-lamport account when the index has no
  entry for it, on the reasoning that there is no older version for the
  tombstone to shadow. With an empty index that is always true, so every
  tombstone was discarded at flush -- after `is_ancestor_zero_lamport` had
  correctly decided to keep it. Two consumers, two routes, one misconception;
  fixing the first could not fix the second.

The pattern to carry forward: when this seam is wrong, it is usually wrong by
answering. An audit of every `self.accounts_index` use reachable in
authoritative mode is in `docs/bank-hash-divergence-475287656.md`, and
`store_in_read_cache_if_newest` is the one known remaining gap.

## Why tier three

`AccountsDb::load` is not one lookup, it is three:

| tier | what it is | fork-aware? |
| --- | --- | --- |
| 1 | the write cache, `load_latest(pubkey, ancestors)` — unrooted slots | **yes**, walks ancestors |
| 2 | the read cache — newest-in-storage, hot reads | by an ancestor check |
| 3 | the accounts index and the storage files — the durable state | no |

A replacement belongs at the third and only the third, and that placement earns
three things:

* **Forks stay Agave's problem.** Tier 1 keeps answering per-fork, so replay of
  unrooted slots reads its own writes *above* the seam. A store holding only
  rooted state could not do that and now does not have to.
* **The index leaves the read path.** Tier 3 is its only read-path consumer,
  and Agave's in-memory accounts index is what costs 100+ GB at mainnet scale.
  A serving source is asked before the index is touched, which is where the
  memory saving actually comes from.
* **The slot comes from here.** Tier 3 answers `(account, slot)` with the slot
  from the index's slot list, and callers use it — address-lookup-table
  deactivation among them. That is why `AccountRecord` carries the slot an
  account was last written at.

An earlier version of this patch hooked `AccountsDb::load` — the whole path.
That is the right place to *verify* against all three tiers and the wrong place
to *serve* from, because serving there answers unrooted reads out of rooted
state. It was moved.

## Verify, then serve, then replace

Three states, each strictly stronger than the last, and each off until the one
before it has been clean for a long run.

| state | env | reads answered by | written to |
| --- | --- | --- | --- |
| **observe** | `AGAVE_STATE_STORE_PATH` | index and storage | append-vec, index, **and** the store |
| **serve** | `+ AGAVE_STATE_STORE_SERVE=1` | the store | append-vec, index, and the store |
| **authoritative** | `+ AGAVE_STATE_STORE_AUTHORITATIVE=1` | the store | **the store only** |

Observing and serving are exclusive per read, because they cannot both happen:
comparing needs the authoritative answer, and serving means not computing one.

- `is_serving()` false — the index and storage answer, and `observe()` is handed
  that answer so the source can check itself. Nothing changes for the validator.
- `is_serving()` true — `serve()` answers and the index is not consulted. Only
  worth switching on after observing has been clean for a long run.
- `is_authoritative()` true — no append-vec is written and no index entry is
  made. This is where the memory actually goes away, and where the fallback
  does too.

### Why authoritative cannot be two steps

"Stop writing append-vecs" and "stop populating the index" sound separable. They
are not, and the type system says so:

```rust
// accounts-db/src/account_info.rs
const _: () = assert!(size_of::<AccountInfo>() == 8);

pub enum StorageLocation {
    AccountsFile(AccountsFileId, Offset),  // the only variant
}
```

An index entry is 8 bytes whose entire vocabulary is *which append-vec, which
offset*. There is no way to spell "this account lives somewhere else". So a
single branch at the top of `store_accounts_for_flush` skips all four
operations together — `create_store`, `write_accounts_to_storage`,
`self.storage.insert`, `update_index_for_flush` — and the read cache with them,
because `store_in_read_cache_if_newest` decides what to keep by asking the
index.

### Two halves, not one: the write path and startup

Stopping the write path from making index entries is **half** of replacing the
index, and on its own it saves nothing on a node that bootstraps from a
snapshot.

`AccountsDb::generate_index_from` is a separate path. At startup it scans every
storage file and calls `insert_new_if_missing_into_primary_index` directly —
nothing to do with `store_accounts_for_flush`. So with only the write bypass, a
node would build the entire index from the snapshot before replaying a single
slot, and then merely never add to it. The RAM is spent either way.

This was not noticed when authoritative mode was written. It was found by
asking where the index gets built, which is a different question from where it
gets written to.

So authoritative mode has a second bypass, at the top of
`generate_index_from`, and the source supplies the four values that function
exists to compute:

| `IndexGenerationInfo` | where it comes from instead |
| --- | --- |
| `accounts_data_len` | sum of data lengths over live records |
| `calculated_accounts_lt_hash` | the lattice hash the store already maintains |
| `calculated_capitalization` | sum of lamports over live records |
| `pubkeys_by_owner` | records whose owner is one of the two asked for |

One pass over MDBX produces all four, because the cost is reading the records,
not the arithmetic. That is the same order of work as the scan it replaces,
which reads every append-vec — so it is not an addition to startup time.

`pubkeys_by_owner` is affordable without a secondary index because Agave asks
for exactly two owners: `INDEX_OWNERS_OF_INTEREST = [stake::ID, vote::ID]`. It
feeds the stakes cache. This is *not* the general `getProgramAccounts` problem,
and it does not bring that capability back.

**What the second bypass also skips**, and the assumption that makes that
sound: the duplicate-pubkey pass. A snapshot can hold the same account in
several storage files, and Agave reconciles those, subtracting older versions
from the hash and the capitalization. A store keyed by pubkey holds one current
version per account by construction, so there is nothing to reconcile — the
same assumption serving already relies on.

The storages stay registered and are simply never read: reads go to the source,
and cleaning finds no index entries pointing at them.

### The two preconditions, and why they are refused rather than warned about

`is_authoritative()` returns false, with an error logged, unless both hold:

* **`SERVE` is also on.** Without it, reads still go to the index — which, with
  nothing writing entries, answers *"no such account"* for everything. That is
  not a degraded node. It is a node that has lost its entire state while
  reporting itself healthy.
* **`ACCEPT_NO_PROGRAM_SCANS` is set.** See below. The cost is a capability
  disappearing, not a slower path, so it should not be reachable by accident.

A third precondition **is** enforced, and it is a property of the store rather
than of the configuration: **the store must already hold the state.** In
authoritative mode the storage files are not the truth, so
`generate_index_from` is answered from the store — and a store that was never
bootstrapped answers with an identity hash and a capitalization of zero, which
is a node with no state at all and no append-vec index left to notice with.

A store with no checkpoint has never been bootstrapped, so the source checks
that where the store is open and refuses **both** serving and authoritative
mode, naming each refusal in the log. Observing is still allowed, because that
is how a store gets populated. Serving from an empty store would be just as
wrong as being authoritative from one — every read answered from an empty
table.

This began as a documented "precondition that is not enforced and has to be
met by hand". Asking for it by hand is exactly how it gets forgotten. Four
tests cover it against a real empty MDBX store, including the control that
matters: a *bootstrapped* store asked to be authoritative is allowed to be, so
the check discriminates rather than refusing unconditionally.

Bootstrap with `snapshot-reader`. If the bootstrap scan itself fails at
startup the source loses track rather than falling back to scanning the
storages, because an index describing state nobody maintains is worse than a
node that stops.

**Losing a write also clears authoritative**, not just serving. In the other two
states a hole in the store is recoverable: the append-vecs still hold the truth
and Agave can be restarted without the seam. Authoritative has no second copy,
so the node has to stop claiming to serve rather than answer a read for an
account it no longer has.

The index lookup is no longer `?`-ed early, because a missing entry is an answer
a source must be shown: inventing an account is as wrong as losing one.

## The precondition serving relies on

Tier 3 is ancestor-filtered — it finds the newest *stored* version visible from
`ancestors`. A source holding one version per account, the newest rooted one,
substitutes faithfully only while storage holds nothing unrooted. That is
normally true because the write cache flushes on root, but it is a precondition
rather than a guarantee — and it is exactly what observing measures. A source
that disagrees here is reporting that the precondition does not hold.

## Why equality is not the test

The comparison logic lives in [`crates/shadow-store`](../../crates/shadow-store)
(`read_source.rs`), free of Agave's types so it can be tested without them.
Three outcomes:

| verdict | meaning |
| --- | --- |
| `Agree` | same answer, or both say the account does not exist |
| `Stale` | they differ, and a buffered write for that pubkey explains it |
| `Diverged` | they differ with nothing pending to explain it |

Comparing at tier 3 rather than at `load` removes the roughly 32-slot skew
between the processing tip and the rooted frontier, so `Stale` should now be
rare — it covers only the window where a write has rooted and reached storage
but the plugin has not applied it yet, or the reverse. `Diverged` is the only
outcome that means something is wrong, and a zero count over a long run is what
would justify turning `is_serving` on.

## How a source is installed

Three pieces, all in the fork:

1. **`AccountsDbConfig::shadow_account_source`** — an
   `Option<Arc<dyn ShadowAccountSource>>` on the config, which `AccountsDb::new`
   installs. The config is already threaded from the command line down to the
   constructor, and the setter needs `&mut self`, so by the time anything else
   could reach the db it is behind an `Arc`. Carrying it on the config avoids
   that entirely.
2. **`state-store-source/`** — a small crate in the fork implementing
   `ShadowAccountSource` over this project's `StateStore`, reusing
   `shadow-store`'s `ReadVerifier` for the comparison. The glue has to live in
   the fork because the trait is Agave's and the store is ours; a copy is kept
   here under `fork-crate/`.
3. **The validator** builds one in
   `validator/src/commands/run/args/accounts_db_config.rs` from
   `AGAVE_STATE_STORE_PATH`. An environment variable rather than a flag on
   purpose: this is an experimental seam, and a flag would imply it is
   supported.

The crate takes this repo by relative path, assuming it sits beside the Agave
checkout. Adjust it for your layout.
### The fork's base, and the order these apply in

**`0052` was never in the fork, and is now `0056`.** Found 2026-12-14 while
exporting `0054`. `0052` and `0053` both took the seam's `lib.rs` from blob
`704ff18`, so they were siblings rather than a chain: `0053` had been cut from
a tree that did not have `0052` applied. The fork's history went `0051`
straight to `0053`, its `lib.rs` contained none of `0052`'s text, and `0052`'s
commit `771b1b90` was on no branch -- it survived only as the patch file,
exported 2026-12-06 from the checkout this README records as lost. So its
logging had never run in a deployed binary.

Resolved by rebasing the change onto the tip and exporting it as `0056`, and
removing the `0052` file. Both had to happen: `derive.py` places the first
applicable patch it meets, so with the pair both present it took `0052` and
dropped `0053`, `0054` and `0056` -- the actual chain. With `0052` gone the
series places 55 patches and excludes only `0021`, which is the documented
state, and `apply-series.sh` reaches `REBUILD_VERIFIED` again.

An audit at the same time matched every patch's subject against the fork's
commit history: 56 files against 54 commits, with only `0021` and `0052`
absent. Nothing else in the series had gone missing.

Recovered 2026-12-02, after the checkout was lost. The base is not a guess:

| | |
| --- | --- |
| upstream base | `27e36edc8ae4a2af48a75fdfdda74b5e369b15c3` |
| | `chore(deps): bump solana-address from 2.9.0 to 2.9.1 in /dev-bins (#17124)` |
| committed | 2026-11-28 05:57:17 +0000, on `master` |
| version | `5.0.0-alpha.1` |

`git format-patch` writes the pre-image blob SHA of every file a patch touches
into its `index` lines. The first patch to touch a file therefore carries that
file's *upstream* blob, and across the series there are 25 such files. Exactly
one commit in Agave's history matches all 25; the nearest other candidates miss
five or more. `scripts/rebuild-fork/` finds it and replays the series.

Patch 0001 is dated 18:13 UTC the same day, twelve hours after that commit.

**The filenames are not the apply order.** From `0017` on, the patches were
exported one at a time rather than as a series — their subjects say `[PATCH]`
where `0005`–`0013` say `[PATCH 05/13]` — and the numbering drifted away from
the commit order. The blob chains give the real one:

```
0001 0002 0003 0004 0005 0006 0007 0008 0009 0010 0011 0012 0013
0014 0015 0016 0018 0019 0017 0020 0022 0023 0024 0025 0026 0027 0028 0029 0030 0031 0032 0033
```

`0018` and `0019` come before `0017`, which the prose above already says
(`0017` "was held back"), and `0022` follows `0017` directly.

**`0021` is not in the series.** It branches from the same point as `0017` and
its own message ends "Not in the deployed binary. The series ships through
0020." Applying it is what makes the replay fail; leaving it out is what makes
the replay exact.

Order matters more than it looks. `git am` matches *context*, not blob SHAs, so
a patch applied out of order can report success while building a tree that is
not the fork. Applying them in filename order does exactly that: `0017` lands
clean and silently wrong. The check that catches it is the expected final
blobs, which `scripts/rebuild-fork/` verifies after the replay — every one
matches, which is what makes this a reconstitution rather than an
approximation.

The tier-two patches live in `patches/tier2-follower/` and are `0001`–`0004`;
that is why this series starts at `0005`.

## Both halves

**The write half** hooks `write_accounts_to_storage`, the single funnel through
which accounts reach a storage file — three callers, all going through it. A
source that takes every call there holds what the append-vecs hold, which is
what makes serving possible at all: before it, a source could only read a store
somebody else had populated (the Geyser plugin in another `dlopen`'d instance,
or `snapshot-reader` offline) with no way to stay current.

Two details. `StorableAccounts` is generic and cannot cross a `dyn` boundary,
so the hook erases it to scalars and slices. And it passes the
*post-defaulting* values, via `account_default_if_zero_lamport` — a
zero-lamport account arrives as a default account, exactly as the append-vec
would store it, so the store holds what storage holds rather than what the
caller offered.

**Flushing needs no second hook.** Writes arrive grouped by slot as the write
cache flushes, so the source flushes when it sees a slot higher than the last.
One comparison per write, and no extra Agave surface.

**Serving is off by default.** `AGAVE_STATE_STORE_SERVE=1` turns it on, and
until then the index and storage answer while the store only checks itself.
Worth switching on once `diverged` has stayed at zero for a long run — at which
point the index is no longer consulted on the read path, which is where the
memory saving lives.

**Losing a write stops both.** A failed put, flush or read clears a flag, after
which the source neither serves nor reports verdicts. Agave logs a plugin
error and carries on, so nothing else would notice, and a store with a hole in
it answering reads is far worse than one that admits it.

## What authoritative mode costs

One capability, and it is worth naming precisely rather than describing as a
trade-off.

`getProgramAccounts` — and `scan_accounts`, and the RPC calls built on them —
does not look an account up. It asks *which accounts does this program own*,
and Agave answers from the accounts index's **secondary** map, keyed by owner.
This store is keyed by pubkey alone. There is nothing in it that can answer
that question without reading every record.

So in authoritative mode those calls either fail or degrade to a full store
scan. At an assumed 500M accounts and 165 B mean size that is roughly 160 GB of
reads, on the order of 50 s — not a serving path. The shipped config therefore
no longer passes `--full-rpc-api`; a node that advertises an API it cannot back
is worse than one that does not offer it.

**For a verifying follower this is the right trade.** It replays, verifies, and
answers point lookups. It is not an RPC provider.

### Keeping the option open

The "no" answer was not ruled out, only deferred, and deferring it costs
nothing because the expensive part is already being paid:

A second MDBX table, `(owner ‖ pubkey) → ()`, makes `getProgramAccounts` a
range scan over a contiguous key prefix. Maintaining it needs the account's
**old** owner at write time, to delete the stale entry — which is exactly the
read `write_batch` already performs to compute the lattice-hash delta. The
marginal cost is one extra put and one extra delete inside a transaction that
is already open.

It is not built because nothing needs it yet, and because an index nobody
queries is an index nobody has tested. The reason it is written down is that
the decision to go authoritative does not foreclose it.

## Builds, but has not run

The seam, the source, the wiring and the authoritative switch compile, and a
patched `agave-validator` links. The binary is verified to contain all three
states rather than assumed to — the literals only exist if the code reading
them is in there:

```text
$ strings target/release/agave-validator \
    | grep -oE 'AGAVE_STATE_STORE_(PATH|SERVE|AUTHORITATIVE|ACCEPT_NO_PROGRAM_SCANS|ACTIVE_ACCOUNTS|RECORD_CAPACITY|REPORT_EVERY)' \
    | sort -u
AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS
AGAVE_STATE_STORE_ACTIVE_ACCOUNTS
AGAVE_STATE_STORE_AUTHORITATIVE
AGAVE_STATE_STORE_PATH
AGAVE_STATE_STORE_RECORD_CAPACITY
AGAVE_STATE_STORE_REPORT_EVERY
AGAVE_STATE_STORE_SERVE
```

(The bare `grep -o 'AGAVE_STATE_STORE_[A-Z_]*'` returns one run-together blob,
because the literals sit adjacent in the string table with no separators. The
alternation above is what actually splits them.)

That took clearing the bindgen collision first — see `../../vendor/README.md`.

**Nothing here has executed.** None of the three states has run against a
validator, so `diverged` is unmeasured and none of `SERVE`,
`AUTHORITATIVE` or `ACCEPT_NO_PROGRAM_SCANS` has ever been set outside a unit
test. Building is not evidence; the first observed run is. What *has* run is the
Geyser-plugin path — `crates/shadow-store`, same store, no Agave changes —
which tracked a live validator through 102 slots and 932 replay writes and
matched at slot 5306. That is evidence about the store, not about this seam.

### Running it

```bash
# Bootstrap a store from a real snapshot, offline. This is a prerequisite for
# state 3, not a diagnostic: `scan` only MEASURES a snapshot and leaves no
# store behind, which is what every earlier version of this instruction said.
cargo run --release --bin store-bootstrap -p snapshot-reader -- \
  --snapshot <extracted-snapshot> --store /data/solana/state-store \
  --expect-hash <CHECKSUM from the archive filename>
```

Then one state at a time, never skipping ahead:

```bash
# 1. Observe. Reads still come from the index; the store only checks itself.
AGAVE_STATE_STORE_PATH=/data/solana/state-store \
AGAVE_STATE_STORE_REPORT_EVERY=100000 \
  agave-validator --ledger <ledger> ...
```

Watch the `state-store source:` lines for `diverged`. Zero across a replay is
what would justify the next step; anything else names the accounts that
differed and which field differed on each.

```bash
# 2. Serve. The store answers reads. The index is still written, so this is
#    still reversible by unsetting one variable.
AGAVE_STATE_STORE_SERVE=1 ...

# 3. Authoritative. No append-vec, no index entry, no fallback.
AGAVE_STATE_STORE_SERVE=1 \
AGAVE_STATE_STORE_AUTHORITATIVE=1 \
AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS=1 ...
```

Step 3 is the one that cannot be undone by restarting: from the first flush
onwards, the append-vecs no longer hold current state, so going back means
re-bootstrapping from a snapshot. Treat it as a destructive change to the
accounts directory, because it is.

## The build blocker, resolved: two bindgens, one clang-sys

Linking this project's crates into the fork **broke the RocksDB build** until
`mdbx-sys` was vendored with one line changed. The diagnosis took four wrong
turns worth recording, and the fix is in `../../vendor/README.md`.

The symptom is `librocksdb-sys`'s build script panicking:

```text
thread 'main' panicked at clang-sys/src/lib.rs:
a `libclang` shared library is not loaded on this thread
```

RocksDB has nothing to do with the accounts store — it is Agave's
**blockstore**, holding the ledger. `accounts-db` references it zero times. It
is in the graph because any `agave-validator` binary links the `ledger` crate,
and it will stay there regardless of what replaces the accounts store.

What was ruled out, in order:

* **A missing libclang.** It is present (`libclang-18.so.18`), and setting
  `LIBCLANG_PATH` changes nothing either way.
* **A parallel-build race in clang-sys's lazy loading.** Building
  `librocksdb-sys` alone with `-j1` fails identically.
* **An ancient `clang-sys`.** The lock pinned 1.2.2, from 2021. Moving it to
  1.9.1 changes the line number in the panic and nothing else.

What it actually is: `state-store` → `libmdbx` → `mdbx-sys` brings
**`bindgen 0.73.2`** into a graph that already contains RocksDB's
**`bindgen 0.72.1`**. Both are build-dependencies, so Cargo unifies their
features, and they want different things from `clang-sys` — one its static
linking, the other its `runtime` dynamic loading. With both features on,
`clang-sys` takes the runtime path, which expects a thread-local library that
nothing has loaded. Hence the panic, and hence why it only appears once our
crates are in the graph: `FRESH_WITHOUT_OURS_RC=0`, a clean fresh build with
them removed.

So MDBX's own build dependency is what breaks RocksDB's build. Ironic, and
entirely on this side rather than the environment's.

An earlier A/B that seemed to clear our crates was worthless and should not be
repeated: removing them reverted `librocksdb-sys` to a build-script hash whose
artifact was already cached, so it "succeeded" in 0.44 s without building
anything. Any future test of this has to force a fresh build, which is what
`CARGO_TARGET_DIR` into a scratch directory is for.

**The fix was the third option**: `vendor/mdbx-sys/` is upstream 14.4.0 with
exactly one line changed, `bindgen` moved from `0.73` to `0.72`, so there is one
bindgen in the graph instead of two and `clang-sys`'s features unify the way
RocksDB expects. A `[patch.crates-io]` entry in the root `Cargo.toml` points at
it. Fighting the `clang-sys` version is the one approach known not to work.

With that cleared, a validator binary containing the seam builds and links. It
still has never run.

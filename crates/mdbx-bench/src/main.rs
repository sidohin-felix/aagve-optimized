//! Measures what an MDBX account store actually costs, for
//! `docs/colored-pointers-mdbx-design.md`.
//!
//! Two claims in that design need numbers rather than estimates:
//!
//! 1. **Interior pages stay small enough to live in page cache.** The design
//!    estimates ~5–6 GB of branch pages for a billion accounts, from an assumed
//!    500 bytes per account and 8 accounts per 4 KB leaf. This loads real
//!    mainnet-shaped values and reads the branch/leaf counts out of MDBX.
//!
//! 2. **Write amplification is ~4 KB per distinct changed account.** This is
//!    measured rather than assumed, using a property of MDBX's copy-on-write:
//!    immediately after a bulk load the free list is empty, so every page a
//!    write transaction dirties must be freshly allocated, and the growth in
//!    `last_pgno` across that one commit *is* the number of pages written.
//!    Later commits recycle freed pages and stop growing the file, which is why
//!    only the first post-load flush gives a clean reading.
//!
//! Usage:
//!   mdbx-bench --accounts 1000000 --flush-batch 50235 [--value-bytes 200]
//!              [--page-size 4096] [--sizes measurements/churn-mainnet.json]

use libmdbx::{
    Database, DatabaseOptions, Mode, NoWriteMap, PageSize, ReadWriteOptions, SyncMode, WriteFlags,
};
use std::{path::PathBuf, time::Instant};

/// Per-4 KB-block fingerprints of the database file.
///
/// This is the ground truth for "bytes written": hash every block before the
/// flush, hash them again after, and count the blocks whose contents changed.
///
/// `last_pgno` growth is not a substitute: a bulk load leaves freed pages
/// behind (the tree splits as it grows, orphaning old page versions), so a
/// later write transaction recycles those pages in place and the file grows by
/// less than it writes.
///
/// libmdbx's own `txn_space_dirty` and `txn_space_retired` are reported
/// alongside for comparison. They measure something narrower: dirty counts
/// pages the transaction holds, retired counts pages it superseded. The block
/// diff counts what the device actually had to write, recycled pages included,
/// which is the number drive endurance cares about.
fn block_hashes(path: &std::path::Path, block: usize) -> std::io::Result<Vec<u64>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; block];
    let mut out = Vec::new();
    loop {
        let mut filled = 0;
        // A short read mid-file is legal; keep going until the block is full
        // or the file ends, so blocks stay aligned.
        while filled < block {
            match f.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if filled == 0 {
            break;
        }
        buf[filled..].fill(0);
        out.push(fnv1a(&buf));
        if filled < block {
            break;
        }
    }
    Ok(out)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Blocks that differ between two fingerprint lists, counting blocks that only
/// exist in the later one as changed.
fn changed_blocks(before: &[u64], after: &[u64]) -> usize {
    let common = before.len().min(after.len());
    let mut changed = after.len().saturating_sub(before.len());
    for i in 0..common {
        if before[i] != after[i] {
            changed += 1;
        }
    }
    changed
}

/// libmdbx's own dirty/retired accounting, for comparison only.
fn txn_space(txn: &libmdbx::Transaction<'_, libmdbx::RW, libmdbx::NoWriteMap>) -> (u64, u64) {
    let ptr = txn.txn().0;
    // SAFETY: `ptr` is a live transaction handle owned by `txn`, which outlives
    // this call, and `info` is a correctly sized zeroed MDBX_txn_info.
    unsafe {
        let mut info: mdbx_sys::MDBX_txn_info = std::mem::zeroed();
        if mdbx_sys::mdbx_txn_info(ptr, &mut info, true) != 0 {
            return (0, 0);
        }
        (info.txn_space_dirty, info.txn_space_retired)
    }
}

/// Deterministic PRNG. A fixed seed keeps runs comparable; no dependency.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn key(&mut self) -> [u8; 32] {
        let mut k = [0u8; 32];
        for chunk in k.chunks_mut(8) {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        k
    }
}

/// Value sizes to generate, as a weighted list of (bytes, weight).
///
/// Pubkeys are uniform, so the key distribution needs no shaping; the value
/// sizes do, because account data length drives how many records share a leaf
/// page and therefore the whole page-count calculation.
struct SizeModel {
    classes: Vec<(usize, u64)>,
    total_weight: u64,
    label: String,
}

impl SizeModel {
    fn fixed(bytes: usize) -> Self {
        Self {
            classes: vec![(bytes, 1)],
            total_weight: 1,
            label: format!("fixed {bytes} B"),
        }
    }

    /// Build from the `account_sizes.histogram` of a churn measurement, which
    /// buckets observed sizes into powers of two.
    fn from_measurement(path: &PathBuf) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let hist = v["account_sizes"]["histogram"]
            .as_object()
            .ok_or("no account_sizes.histogram in the measurement file")?;
        let mut classes = Vec::new();
        let mut total = 0u64;
        for (size, count) in hist {
            let size: usize = size.parse().map_err(|_| format!("bad size key {size:?}"))?;
            let count = count.as_u64().unwrap_or(0);
            if count == 0 {
                continue;
            }
            total += count;
            classes.push((size, count));
        }
        if classes.is_empty() {
            return Err("histogram is empty".into());
        }
        classes.sort_unstable();
        let label = format!("measured, {} size classes", classes.len());
        Ok(Self {
            classes,
            total_weight: total,
            label,
        })
    }

    fn pick(&self, r: u64) -> usize {
        let mut t = r % self.total_weight;
        for (size, weight) in &self.classes {
            if t < *weight {
                return *size;
            }
            t -= *weight;
        }
        self.classes[0].0
    }

    fn mean(&self) -> f64 {
        let sum: f64 = self
            .classes
            .iter()
            .map(|(s, w)| *s as f64 * *w as f64)
            .sum();
        sum / self.total_weight as f64
    }
}

/// Fill a record with content derived from its key and a generation number.
///
/// This matters more than it looks: libmdbx skips a put whose value is the same
/// size and the same bytes as the stored one, so a benchmark that wrote a
/// constant buffer would measure zero pages written and look like a triumph.
/// Real account data changes, so the benchmark has to change it too.
fn fill_record(buf: &mut [u8], key: &[u8; 32], generation: u8) {
    let n = buf.len();
    if n >= 32 {
        buf[..32].copy_from_slice(key);
        let seed = key[0] ^ generation;
        for (i, b) in buf[32..].iter_mut().enumerate() {
            *b = seed.wrapping_add((i & 0xff) as u8);
        }
    } else {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = key[i % 32] ^ generation;
        }
    }
}

struct Args {
    accounts: u64,
    flush_batch: u64,
    value_bytes: Option<usize>,
    sizes: Option<PathBuf>,
    page_size: usize,
    dir: PathBuf,
    keep: bool,
}

fn usage() -> &'static str {
    "\
mdbx-bench — measure MDBX page structure and write amplification

  --accounts N        accounts to bulk load (default 1000000)
  --flush-batch K     distinct accounts to update in the measured flush
                      (default 50235: the measured 150-slot window)
  --value-bytes N     fixed value size instead of the measured distribution
  --sizes PATH        churn measurement to take the size histogram from
  --page-size N       MDBX page size, bytes (default 4096)
  --dir PATH          where to put the database (default: a temp dir)
  --keep              do not delete the database afterwards
"
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        accounts: 1_000_000,
        flush_batch: 50_235,
        value_bytes: None,
        sizes: None,
        page_size: 4096,
        dir: std::env::temp_dir().join(format!("mdbx-bench-{}", std::process::id())),
        keep: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--accounts" => a.accounts = val()?.parse().map_err(|_| "bad --accounts")?,
            "--flush-batch" => a.flush_batch = val()?.parse().map_err(|_| "bad --flush-batch")?,
            "--value-bytes" => {
                a.value_bytes = Some(val()?.parse().map_err(|_| "bad --value-bytes")?)
            }
            "--sizes" => a.sizes = Some(PathBuf::from(val()?)),
            "--page-size" => a.page_size = val()?.parse().map_err(|_| "bad --page-size")?,
            "--dir" => a.dir = PathBuf::from(val()?),
            "--keep" => a.keep = true,
            "-h" | "--help" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(a)
}

fn human(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes;
    let mut i = 0;
    while v >= 1000.0 && i + 1 < UNITS.len() {
        v /= 1000.0;
        i += 1;
    }
    format!("{v:.2} {}", UNITS[i])
}

fn main() -> Result<(), String> {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n\n{}", usage());
            std::process::exit(2);
        }
    };

    let model = match (&args.value_bytes, &args.sizes) {
        (Some(n), _) => SizeModel::fixed(*n),
        (None, Some(p)) => SizeModel::from_measurement(p)?,
        (None, None) => SizeModel::fixed(200),
    };

    std::fs::create_dir_all(&args.dir).map_err(|e| format!("{}: {e}", args.dir.display()))?;
    println!("database: {}", args.dir.display());
    println!(
        "accounts: {}  page size: {} B  values: {} (mean {:.0} B)",
        args.accounts,
        args.page_size,
        model.label,
        model.mean()
    );

    let options = DatabaseOptions {
        page_size: Some(PageSize::Set(args.page_size)),
        max_tables: Some(4),
        mode: Mode::ReadWrite(ReadWriteOptions {
            // Durability here comes from the checkpoint-and-replay scheme in
            // the design, not from each commit, so this is the mode the real
            // store would run in.
            // Durable, so a commit has definitely reached the file by the
            // time the block diff runs. The real store would relax this —
            // durability there comes from the checkpoint-and-replay scheme —
            // which changes when bytes are written, not how many.
            sync_mode: SyncMode::Durable,
            min_size: None,
            // Leave room to grow; MDBX reserves address space, not disk.
            max_size: Some(64 * 1024 * 1024 * 1024),
            growth_step: None,
            shrink_threshold: None,
        }),
        ..Default::default()
    };

    let db: Database<NoWriteMap> = Database::open_with_options(&args.dir, options)
        .map_err(|e| format!("cannot open database: {e}"))?;

    // ---- bulk load -------------------------------------------------------
    //
    // Keys are generated then sorted, because the design's bootstrap plan
    // external-sorts the snapshot before loading so MDBX can append rather
    // than split pages on random inserts.
    println!("\ngenerating and sorting {} keys...", args.accounts);
    let t0 = Instant::now();
    let mut rng = Rng(0x5EED_1234_5678_9ABC);
    let mut keys: Vec<[u8; 32]> = (0..args.accounts).map(|_| rng.key()).collect();
    keys.sort_unstable();
    keys.dedup();
    let n = keys.len() as u64;
    println!("  {n} distinct keys in {:.1}s", t0.elapsed().as_secs_f64());

    println!("bulk loading (sorted, append path)...");
    let t_load = Instant::now();
    let mut bytes_of_values: u64 = 0;
    {
        let txn = db.begin_rw_txn().map_err(|e| format!("begin: {e}"))?;
        let table = txn
            .create_table(Some("accounts"), Default::default())
            .map_err(|e| format!("create table: {e}"))?;
        let mut vr = Rng(0xA5A5_0000_1111_2222);
        let mut value = vec![0u8; 1 << 20];
        for k in &keys {
            let size = model.pick(vr.next_u64());
            // An account record is lamports + owner + flags + data; the fixed
            // part is ~49 bytes regardless of data length.
            let total = size + 49;
            if total > value.len() {
                value.resize(total, 0xAB);
            }
            bytes_of_values += total as u64;
            fill_record(&mut value[..total], k, 1);
            txn.put(&table, k, &value[..total], WriteFlags::APPEND)
                .map_err(|e| format!("put: {e}"))?;
        }
        txn.commit().map_err(|e| format!("commit: {e}"))?;
    }
    let load_secs = t_load.elapsed().as_secs_f64();

    let stat = db
        .begin_ro_txn()
        .and_then(|t| t.table_stat(&t.open_table(Some("accounts"))?))
        .map_err(|e| format!("stat: {e}"))?;
    let info = db.info().map_err(|e| format!("info: {e}"))?;
    let page = stat.page_size() as u64;
    let leaf = stat.leaf_pages() as u64;
    let branch = stat.branch_pages() as u64;
    let overflow = stat.overflow_pages() as u64;
    let file_pages = info.last_pgno() as u64 + 1;

    println!(
        "  loaded in {load_secs:.1}s ({:.0} accounts/s)",
        n as f64 / load_secs
    );
    println!("\n--- page structure ---");
    println!("  entries         {}", stat.entries());
    println!("  tree depth      {}", stat.depth());
    println!(
        "  leaf pages      {leaf:>12}  {}",
        human((leaf * page) as f64)
    );
    println!(
        "  branch pages    {branch:>12}  {}",
        human((branch * page) as f64)
    );
    println!(
        "  overflow pages  {overflow:>12}  {}",
        human((overflow * page) as f64)
    );
    println!(
        "  file pages      {file_pages:>12}  {}",
        human((file_pages * page) as f64)
    );
    println!(
        "  value bytes     {:>12}  {}",
        bytes_of_values,
        human(bytes_of_values as f64)
    );
    let accounts_per_leaf = n as f64 / leaf.max(1) as f64;
    println!("  accounts/leaf   {accounts_per_leaf:.2}");
    println!(
        "  bytes/account   {:.0} on disk ({:.0} of value)",
        (file_pages * page) as f64 / n as f64,
        bytes_of_values as f64 / n as f64
    );
    let interior_ratio = branch as f64 / (leaf + branch + overflow).max(1) as f64;
    println!(
        "  interior share  {:.3}% of tree pages",
        interior_ratio * 100.0
    );

    // Extrapolate the design's headline RAM claim.
    let per_account_branch_bytes = (branch * page) as f64 / n as f64;
    println!(
        "\n  extrapolated to 1B accounts: branch pages ~= {} of RAM to keep hot",
        human(per_account_branch_bytes * 1e9)
    );

    // ---- measured write amplification -----------------------------------
    //
    // The free list is empty right after the load, so every page this
    // transaction dirties has to be allocated at the end of the file. The
    // growth in last_pgno is therefore exactly the pages written.
    let k = args.flush_batch.min(n);
    println!("\n--- flush of {k} distinct accounts ---");
    let before = db.info().map_err(|e| format!("info: {e}"))?.last_pgno() as u64;
    let data_file = args.dir.join("mdbx.dat");
    let hashes_before = block_hashes(&data_file, args.page_size)
        .map_err(|e| format!("{}: {e}", data_file.display()))?;

    let mut pick = Rng(0xDEAD_BEEF_CAFE_0001);
    let mut targets: Vec<[u8; 32]> = Vec::with_capacity(k as usize);
    {
        // Sample distinct existing keys, then sort: the design flushes in key
        // order so each leaf page is touched once.
        let mut seen = std::collections::HashSet::new();
        while (targets.len() as u64) < k {
            let i = (pick.next_u64() % n) as usize;
            if seen.insert(i) {
                targets.push(keys[i]);
            }
        }
        targets.sort_unstable();
    }

    let t_flush = Instant::now();
    let (dirty_bytes, retired_bytes) = {
        let txn = db.begin_rw_txn().map_err(|e| format!("begin: {e}"))?;
        let table = txn
            .open_table(Some("accounts"))
            .map_err(|e| format!("open table: {e}"))?;
        let mut vr = Rng(0x1234_5678_9ABC_DEF0);
        let mut value = vec![0u8; 1 << 20];
        for key in &targets {
            let size = model.pick(vr.next_u64());
            let total = size + 49;
            if total > value.len() {
                value.resize(total, 0xCD);
            }
            fill_record(&mut value[..total], key, 2);
            txn.put(&table, key, &value[..total], WriteFlags::UPSERT)
                .map_err(|e| format!("put: {e}"))?;
        }
        // Read the dirty-page accounting before the commit consumes the handle.
        let space = txn_space(&txn);
        txn.commit().map_err(|e| format!("commit: {e}"))?;
        space
    };
    let flush_secs = t_flush.elapsed().as_secs_f64();
    let after = db.info().map_err(|e| format!("info: {e}"))?.last_pgno() as u64;
    let file_growth_pages = after.saturating_sub(before);

    let hashes_after = block_hashes(&data_file, args.page_size)
        .map_err(|e| format!("{}: {e}", data_file.display()))?;
    let pages_written = changed_blocks(&hashes_before, &hashes_after) as u64;
    let bytes_written = pages_written * page;

    println!("  commit time         {flush_secs:.2}s");
    println!(
        "  pages written       {pages_written}  ({})",
        human(bytes_written as f64)
    );
    println!(
        "  file growth         {} pages ({}) -- recycled pages do not grow the file",
        file_growth_pages,
        human((file_growth_pages * page) as f64)
    );
    println!(
        "  libmdbx accounting  dirty={} retired={}",
        human(dirty_bytes as f64),
        human(retired_bytes as f64)
    );
    println!(
        "  per changed account {:.0} B ({:.2} pages)",
        bytes_written as f64 / k as f64,
        pages_written as f64 / k as f64
    );

    // ---- projection ------------------------------------------------------
    //
    // The flush batch is the union of distinct accounts over the flush
    // interval, so the write rate is that batch divided by the wall time the
    // interval covers.
    println!("\n--- projected sustained write volume ---");
    println!("  (this flush batch treated as one flush interval's distinct accounts)");
    for (slots, slot_ms) in [(150u64, 400u64), (150, 200), (1, 400), (1, 200)] {
        let interval_secs = (slots * slot_ms) as f64 / 1000.0;
        let rate = bytes_written as f64 / interval_secs;
        println!(
            "  {slots:>3} slot(s) @ {slot_ms} ms = {interval_secs:>5.1}s interval: \
             {:>10}/s  {:>10}/day",
            human(rate),
            human(rate * 86_400.0)
        );
    }

    if !args.keep {
        let _ = std::fs::remove_dir_all(&args.dir);
        println!("\nremoved {}", args.dir.display());
    } else {
        println!("\nkept {}", args.dir.display());
    }
    Ok(())
}

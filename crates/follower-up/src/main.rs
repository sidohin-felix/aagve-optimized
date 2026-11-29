//! One command that brings a follower up in authoritative mode.
//!
//! The procedure this replaces was six manual steps, and every one of them had
//! a way to go wrong that cost an hour to discover: pointing the loader at
//! `accounts/` instead of `accounts/run/`, bootstrapping from a half-rebuilt
//! accounts directory, bootstrapping while the validator was still running,
//! leaving a partially loaded store that looked complete, letting Agave
//! decompress 127 GB a second time, and forgetting that snapshot generation
//! cannot work once the append-vecs stop holding state.
//!
//! ```bash
//! follower-up /data/solana/config.json
//! ```
//!
//! Every phase is idempotent and says why it is skipping, so this is also the
//! right thing to put in a systemd `ExecStart`: a restart re-runs it and it
//! does only what is left.
//!
//! It does **not** fetch a snapshot. Downloading one is Agave's job and it
//! does it well; this refuses with instructions instead of reimplementing it.
//!
//! It also does not override the environment. The seam variables default to
//! authoritative mode here, but anything already set -- by systemd's
//! `EnvironmentFile`, say -- wins, so `state-store.env` remains the one place
//! an operator picks a state.

/// Shared with store-bootstrap: a store carrying this file is mid-load.
const IN_PROGRESS: &str = ".bootstrap-in-progress";

use {
    follower_config::Document,
    state_store::{StateStore, StoreConfig},
    std::{
        path::{Path, PathBuf},
        process::ExitCode,
        time::Instant,
    },
};


/// The node's bootstrap state, as a file rather than as log lines.
///
/// This exists because the first version of this flow was a shell script
/// watching another shell script's stdout for `RC=0` and `hash matches`,
/// polling `pgrep`, and reading a hardcoded log path. That path went stale
/// within the hour and the status command then reported a superseded run's
/// exit code as current. Grepping a sibling process's output is not a control
/// flow and a log is not an API.
///
/// Everything that wants to know what is happening reads this instead, and the
/// only writer is the process actually doing the work.
mod state {
    use std::{fmt::Write as _, path::Path};

    /// Where the flow has got to.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Phase {
        Starting,
        Extracting,
        Bootstrapping,
        Verified,
        Running,
        Failed,
    }

    impl Phase {
        pub fn as_str(self) -> &'static str {
            match self {
                Phase::Starting => "starting",
                Phase::Extracting => "extracting",
                Phase::Bootstrapping => "bootstrapping",
                Phase::Verified => "verified",
                Phase::Running => "running",
                Phase::Failed => "failed",
            }
        }
    }

    /// A deliberately flat, line-oriented format: `key=value`. No serde
    /// dependency for six fields, and it stays readable with `cat` when
    /// something has gone wrong at an awkward hour.
    #[derive(Clone, Debug, Default)]
    pub struct State {
        pub phase: &'static str,
        pub archive_slot: Option<u64>,
        pub archive_checksum: Option<String>,
        pub store_hash: Option<String>,
        pub records: Option<u64>,
        pub checkpoint_slot: Option<u64>,
        /// MDBX's high-water mark: what the file actually occupies.
        pub store_high_water_bytes: Option<u64>,
        /// Free pages inside that mark, which later writes will take up.
        /// Climbing steadily is the signal that matters.
        pub store_reusable_bytes: Option<u64>,
        pub error: Option<String>,
    }

    impl State {
        pub fn render(&self) -> String {
            let mut out = String::new();
            let _ = writeln!(out, "phase={}", self.phase);
            let _ = writeln!(
                out,
                "updated={}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            );
            if let Some(v) = self.archive_slot {
                let _ = writeln!(out, "archive_slot={v}");
            }
            if let Some(v) = &self.archive_checksum {
                let _ = writeln!(out, "archive_checksum={v}");
            }
            if let Some(v) = &self.store_hash {
                let _ = writeln!(out, "store_hash={v}");
            }
            if let Some(v) = self.records {
                let _ = writeln!(out, "records={v}");
            }
            if let Some(v) = self.checkpoint_slot {
                let _ = writeln!(out, "checkpoint_slot={v}");
            }
            if let Some(v) = self.store_high_water_bytes {
                let _ = writeln!(out, "store_high_water_bytes={v}");
            }
            if let Some(v) = self.store_reusable_bytes {
                let _ = writeln!(out, "store_reusable_bytes={v}");
            }
            if let Some(v) = &self.error {
                // One line, so the format survives a multi-line error.
                let _ = writeln!(out, "error={}", v.replace('\n', " "));
            }
            out
        }

        /// Write atomically: a reader must never see half a state. A truncated
        /// file would be read as a missing phase, which is exactly the kind of
        /// ambiguity this is meant to remove.
        pub fn write(&self, path: &Path) {
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, self.render()).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }
}

use state::{Phase, State};

/// Where the state file lives, beside the store.
fn state_path(store_path: &Path) -> PathBuf {
    store_path.join("follower-up.state")
}

fn set_phase(store_path: &Path, phase: Phase, f: impl FnOnce(&mut State)) {
    let mut st = State {
        phase: phase.as_str(),
        ..State::default()
    };
    f(&mut st);
    st.write(&state_path(store_path));
}

fn say(phase: &str, msg: &str) {
    println!("follower-up [{phase}] {msg}");
}

/// A snapshot archive, as its filename describes itself.
struct Archive {
    path: PathBuf,
    slot: u64,
    checksum: String,
}

/// Bank snapshots live in `<snapshots dir>/snapshots/<slot>/`.
///
/// Agave calls this `BANK_SNAPSHOTS_DIR` and hangs it off `--snapshots` (the
/// ledger directory when that is not given), so the path doubles the word:
/// `/data/solana/snapshots/snapshots/475287705`. Easy to get wrong -- the
/// first version of this looked under `<ledger>/snapshot`, which exists on no
/// node.
const BANK_SNAPSHOTS_DIR: &str = "snapshots";

/// The newest bank snapshot slot, if any.
///
/// A bank snapshot is what fastboot loads: the serialized bank without an
/// archive. It is the only thing that can put a bank back at the slot an
/// authoritative store has reached.
///
/// `None` covers "nothing configured", "no such directory" and "no bank
/// snapshots in it" alike, because all three mean the same to the caller:
/// there is nothing here to boot a bank from. A non-numeric entry is skipped
/// rather than fatal -- Agave leaves `tmp-snapshot-archive-*` directories in
/// there, and a check that panics on one is worse than no check.
fn newest_bank_snapshot_slot(snapshots_dir: Option<&Path>) -> Option<u64> {
    let dir = snapshots_dir?.join(BANK_SNAPSHOTS_DIR);
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u64>().ok())
        .max()
}

/// `snapshot-<slot>-<checksum>.tar.zst`
fn parse_archive(path: &Path) -> Option<Archive> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix("snapshot-")?;
    let stem = rest.strip_suffix(".tar.zst")?;
    let (slot, checksum) = stem.split_once('-')?;
    Some(Archive {
        path: path.to_path_buf(),
        slot: slot.parse().ok()?,
        checksum: checksum.to_string(),
    })
}

/// The newest full snapshot archive under `dir`, by slot.
fn newest_archive(dir: &Path) -> Option<Archive> {
    let mut best: Option<Archive> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        if let Some(a) = parse_archive(&entry.path())
            && best.as_ref().is_none_or(|b| a.slot > b.slot)
        {
            best = Some(a);
        }
    }
    best
}

fn env_usize(name: &str, fallback: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(fallback)
}


/// Wrap a command in `nice`/`ionice` where they exist, plain otherwise.
///
/// This box may also be running other chains, so yielding CPU and I/O is the
/// courteous default -- but neither tool is guaranteed to be installed, and
/// failing to extract because `ionice` is missing would be absurd.
fn niced(program: &str) -> std::process::Command {
    let have = |p: &str| {
        std::process::Command::new("sh")
            .args(["-c", &format!("command -v {p} >/dev/null 2>&1")])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    match (have("nice"), have("ionice")) {
        (true, true) => {
            let mut c = std::process::Command::new("nice");
            c.args(["-n", "19", "ionice", "-c", "3", program]);
            c
        }
        (true, false) => {
            let mut c = std::process::Command::new("nice");
            c.args(["-n", "19", program]);
            c
        }
        _ => std::process::Command::new(program),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path: Option<String> = None;
    let mut no_exec = false;
    let mut check = false;
    let mut status = false;
    for a in &args {
        match a.as_str() {
            "--check" => check = true,
            "--status" => status = true,
            "--no-exec" => no_exec = true,
            "-h" | "--help" => {
                println!(
                    "follower-up [config.json] [--status] [--check] [--no-exec]\n\n\
                     Brings the store up and then execs the validator.\n\n\
                     --status    print the state file and exit. This is what a human or\n\
                     \x20           a monitor should read; nothing needs to grep a log.\n\
                     --check     REPORT ONLY. Says what it would do and changes nothing.\n\
                     \x20           Use this to inspect a node. It is the only safe flag\n\
                     \x20           to run against a box that is already busy.\n\
                     --no-exec   DOES THE WORK -- extract and bootstrap -- then stops\n\
                     \x20           instead of starting the validator. Not a preview;\n\
                     \x20           mistaking it for one costs a second extraction.\n\
                     \n\
                     Agave rebuilds its own account storages from the archive on a cold\n\
                     start and nothing here prevents that; only a fastboot snapshot,\n\
                     which Agave writes on a clean exit, avoids it on later starts."
                );
                return ExitCode::SUCCESS;
            }
            other if !other.starts_with('-') => config_path = Some(other.to_string()),
            other => {
                eprintln!("unexpected argument {other}");
                return ExitCode::from(2);
            }
        }
    }

    let doc = match Document::load_default(config_path.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    // AGAVE_STATE_STORE_PATH wins over the config's shadow.store_path, for the
    // same reason the other variables do: the environment is where an operator
    // picks the seam's settings, and state-store.env documents it as the one
    // place to edit.
    //
    // This is not hypothetical. On the first real box the two disagreed --
    // the config said shadow-store, left over from the Geyser-plugin era,
    // while the env file and the running bootstrap used state-store. Reading
    // the config alone would have prepared a store nothing would ever open.
    let store_path = match std::env::var("AGAVE_STATE_STORE_PATH") {
        Ok(p) if !p.is_empty() => {
            let p = PathBuf::from(p);
            if p != doc.shadow.store_path {
                say(
                    "store",
                    &format!(
                        "using {p:?} from AGAVE_STATE_STORE_PATH; the config says {:?}",
                        doc.shadow.store_path
                    ),
                );
            }
            p
        }
        _ => doc.shadow.store_path.clone(),
    };
    let active = env_usize("AGAVE_STATE_STORE_ACTIVE_ACCOUNTS", doc.shadow.active_accounts);
    let capacity = env_usize("AGAVE_STATE_STORE_RECORD_CAPACITY", doc.shadow.record_capacity);

    // ---- phase 1: is the store already usable? -------------------------
    // A store with a checkpoint is bootstrapped, and store-bootstrap refuses
    // to load into one, so this is the fork in the road.
    // Recorded before any work, so a monitor can tell "running and early" from
    // "never started" -- which the previous log-grepping version could not.
    if !status && !check {
        set_phase(&store_path, Phase::Starting, |_| {});
    }

    if status {
        // Deliberately does not open the store: asking what state the flow is
        // in must never perturb it, and MDBX creates its file on open.
        match std::fs::read_to_string(state_path(&store_path)) {
            Ok(text) => print!("{text}"),
            Err(_) => println!("phase=unknown\nnote=no state file at {:?}", state_path(&store_path)),
        }
        return ExitCode::SUCCESS;
    }

    // Opening an MDBX store CREATES its file, so a store that does not exist
    // yet must not be opened just to ask whether it exists -- otherwise
    // --check leaves an empty mdbx.dat behind and the "nothing was changed"
    // it prints is false. Absence of mdbx.dat is a complete answer.
    let store_exists = store_path.join("mdbx.dat").exists();
    if !store_exists {
        say("store", "no store yet");
    }
    let bootstrapped = store_exists
        && match StateStore::open(
        &store_path,
        StoreConfig {
            active_accounts: active,
            record_capacity: capacity,
            ..StoreConfig::default()
        },
    ) {
        Ok(store) => match store.checkpoint() {
            Ok(Some(c)) if !store_path.join(IN_PROGRESS).exists() => {
                say("store", &format!("already bootstrapped to slot {}", c.slot));
                // Free with the store already open. Reporting it here rather
                // than from `--status` is deliberate: asking what state the
                // flow is in must not open anything.
                let space = store.space().ok();
                if let Some(sp) = &space {
                    say(
                        "store",
                        &format!(
                            "file {:.1} GB, of which {:.1} GB reusable ({:.1}%)",
                            sp.high_water_bytes as f64 / 1e9,
                            sp.reusable_bytes as f64 / 1e9,
                            sp.reusable_fraction() * 100.0
                        ),
                    );
                }
                set_phase(&store_path, Phase::Verified, |st| {
                    st.checkpoint_slot = Some(c.slot);
                    st.store_high_water_bytes = space.as_ref().map(|s| s.high_water_bytes);
                    st.store_reusable_bytes = space.as_ref().map(|s| s.reusable_bytes);
                });
                true
            }
            Ok(Some(c)) => {
                say(
                    "store",
                    &format!(
                        "checkpoint at slot {} but {IN_PROGRESS} is present: a load was \
                         interrupted, so this store is incomplete. Starting over.",
                        c.slot
                    ),
                );
                false
            }
            Ok(None) => false,
            Err(e) => {
                eprintln!("error: cannot read the store's checkpoint: {e}");
                return ExitCode::FAILURE;
            }
        },
        Err(e) => {
            eprintln!("error: cannot open the store at {store_path:?}: {e}");
            return ExitCode::FAILURE;
        }
    };

    if check {
        // Report only. Nothing below this point writes anything, which is the
        // whole point of the flag: --no-exec still extracts and bootstraps,
        // and using it to "have a look" on a busy box starts a second
        // 181 GB extraction. That mistake is why this exists.
        let archives_dir = doc
            .shadow
            .snapshot_archives_dir
            .clone()
            .or_else(|| doc.validator.snapshots.as_ref().map(PathBuf::from))
            .map(|d| if d.join("remote").is_dir() { d.join("remote") } else { d });
        match archives_dir.as_deref().and_then(newest_archive) {
            Some(a) => say(
                "check",
                &format!("archive: slot {} checksum {}", a.slot, a.checksum),
            ),
            None => say("check", "archive: none found"),
        }
        say(
            "check",
            if bootstrapped {
                "would skip extraction and bootstrap, and exec the validator"
            } else {
                "would extract the archive and bootstrap the store, then exec"
            },
        );
        for k in [
            "AGAVE_STATE_STORE_PATH",
            "AGAVE_STATE_STORE_SERVE",
            "AGAVE_STATE_STORE_AUTHORITATIVE",
            "AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS",
        ] {
            match std::env::var(k) {
                Ok(v) => say("check", &format!("{k}={v} (from the environment)")),
                Err(_) => say("check", &format!("{k} would be defaulted")),
            }
        }
        say("check", "nothing was changed");
        return ExitCode::SUCCESS;
    }

    if !bootstrapped {
        // ---- phase 2: find an archive ----------------------------------
        let archives_dir = doc
            .shadow
            .snapshot_archives_dir
            .clone()
            .or_else(|| doc.validator.snapshots.as_ref().map(PathBuf::from))
            .map(|d| if d.join("remote").is_dir() { d.join("remote") } else { d });
        let Some(archives_dir) = archives_dir else {
            eprintln!(
                "error: no snapshot archive directory known. Set shadow.snapshot_archives_dir \
                 or validator.snapshots in the config."
            );
            return ExitCode::FAILURE;
        };
        let Some(archive) = newest_archive(&archives_dir) else {
            eprintln!(
                "error: no snapshot-<slot>-<checksum>.tar.zst in {archives_dir:?}.\n\
                 note: this tool does not download one. Start the validator WITHOUT \
                 authoritative mode, let it fetch a snapshot, stop it, and run this again. \
                 Downloading is Agave's job and it already does it well."
            );
            return ExitCode::FAILURE;
        };
        say(
            "archive",
            &format!("slot {} checksum {}", archive.slot, archive.checksum),
        );
        set_phase(&store_path, Phase::Extracting, |st| {
            st.archive_slot = Some(archive.slot);
            st.archive_checksum = Some(archive.checksum.clone());
        });

        // ---- phase 3: extract, unless already extracted ----------------
        let work = store_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("follower-up-extracted");
        let marker = work.join(".extracted-ok");
        if marker.exists() && std::fs::read_to_string(&marker).unwrap_or_default().trim() == archive.checksum {
            say("extract", "already extracted for this archive, skipping");
        } else {
            if work.exists() {
                say("extract", "clearing a previous, unfinished extraction");
                if let Err(e) = std::fs::remove_dir_all(&work) {
                    eprintln!("error: cannot clear {work:?}: {e}");
                    return ExitCode::FAILURE;
                }
            }
            if let Err(e) = std::fs::create_dir_all(&work) {
                eprintln!("error: cannot create {work:?}: {e}");
                return ExitCode::FAILURE;
            }
            say("extract", &format!("{:?} -> {:?}", archive.path, work));
            let t = Instant::now();
            // nice/ionice so a box that is also running other chains keeps
            // them responsive. Decompression is single-threaded regardless.
            //
            // Both are optional: ionice does not exist on macOS, and a hard
            // dependency on it turned the whole tool into exit 127 there.
            // Politeness is not worth failing over.
            let mut cmd = niced("tar");
            let status = cmd
                .arg("--use-compress-program=unzstd")
                .arg("-xf")
                .arg(&archive.path)
                .arg("-C")
                .arg(&work)
                .status();
            match status {
                Ok(s) if s.success() => {}
                Ok(s) => {
                    eprintln!("error: tar exited with {s}");
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    eprintln!("error: could not run tar: {e}");
                    return ExitCode::FAILURE;
                }
            }
            // Solana's snapshot archives carry restrictive modes, and tar
            // preserves them, so the extracted append-vecs can be unreadable
            // even by the user that just wrote them. This only went unnoticed
            // on the first live run because that ran as root.
            let _ = std::process::Command::new("chmod")
                .args(["-R", "u+rwX"])
                .arg(&work)
                .status();

            // The marker is written only after tar succeeds, so an interrupted
            // extraction is never mistaken for a finished one.
            let _ = std::fs::write(&marker, &archive.checksum);
            say(
                "extract",
                &format!("done in {:.0}s", t.elapsed().as_secs_f64()),
            );
        }

        // ---- phase 4: bootstrap the store ------------------------------
        say("bootstrap", "loading the snapshot into the store");
        set_phase(&store_path, Phase::Bootstrapping, |st| {
            st.archive_slot = Some(archive.slot);
            st.archive_checksum = Some(archive.checksum.clone());
        });
        let t = Instant::now();
        let mut store = match StateStore::open(
            &store_path,
            StoreConfig {
                active_accounts: active,
                record_capacity: capacity,
                ..StoreConfig::default()
            },
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: cannot reopen the store: {e}");
                return ExitCode::FAILURE;
            }
        };
        // See store-bootstrap: a flush persists the checkpoint, so the store
        // looks bootstrapped from the first flush onwards. The marker is what
        // stops anything opening it mid-load and treating a partial slot as
        // complete state.
        if let Err(e) = std::fs::write(store_path.join(IN_PROGRESS), "loading\n") {
            eprintln!("error: cannot write the in-progress marker: {e}");
            return ExitCode::FAILURE;
        }

        // Bucketed, not streaming: the streaming path's insert rate decayed
        // from 1.08 to 0.33 GB/min over an hour on this exact snapshot,
        // because slot order is not key order and MDBX was splitting pages
        // rather than filling them. See crates/snapshot-reader/src/bucketed.rs.
        let buckets = env_usize("AGAVE_STATE_STORE_BUCKETS", 256);
        let bucket_work = work.with_extension("buckets");
        let report = snapshot_reader::bucketed::load_bucketed(
            &mut store,
            &work,
            &bucket_work,
            buckets,
        )
        .map(|r| {
            say(
                "bootstrap",
                &format!(
                    "{} buckets used, largest {} records, {} older duplicates dropped",
                    r.buckets_used, r.largest_bucket, r.duplicates
                ),
            );
            let _ = std::fs::remove_dir_all(&bucket_work);
            r.load
        });
        let report = match report {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: bootstrap failed: {e}");
                // A flush persists the checkpoint, so a partial load leaves a
                // store that looks complete. Removing it is the only safe
                // outcome; see store-bootstrap for the same reasoning.
                drop(store);
                let _ = std::fs::remove_file(store_path.join("mdbx.dat"));
                let _ = std::fs::remove_file(store_path.join("mdbx.lck"));
                let _ = std::fs::remove_file(store_path.join(IN_PROGRESS));
                eprintln!("note: removed the partially loaded store at {store_path:?}");
                set_phase(&store_path, Phase::Failed, |st| {
                    st.error = Some(format!("bootstrap failed: {e}"));
                });
                return ExitCode::FAILURE;
            }
        };
        let got = store.lt_hash_checksum().to_string();
        say(
            "bootstrap",
            &format!(
                "{} records from {} files in {:.0}s, hash {}",
                report.records,
                report.files,
                t.elapsed().as_secs_f64(),
                got
            ),
        );
        if got != archive.checksum {
            eprintln!(
                "error: hash mismatch.\n  the archive says {}\n  the store produced {got}\n\
                 The store does not hold the state that snapshot describes.",
                archive.checksum
            );
            drop(store);
            let _ = std::fs::remove_file(store_path.join("mdbx.dat"));
            let _ = std::fs::remove_file(store_path.join("mdbx.lck"));
            let _ = std::fs::remove_file(store_path.join(IN_PROGRESS));
            eprintln!("note: removed the store, since its contents are wrong.");
            set_phase(&store_path, Phase::Failed, |st| {
                st.error = Some(format!(
                    "hash mismatch: archive says {}, store produced {got}",
                    archive.checksum
                ));
                st.store_hash = Some(got.clone());
                st.archive_checksum = Some(archive.checksum.clone());
            });
            return ExitCode::FAILURE;
        }
        say("bootstrap", "hash matches the archive filename");
        let space = store.space().ok();
        if let Some(sp) = &space {
            say(
                "bootstrap",
                &format!(
                    "file {:.1} GB, of which {:.1} GB reusable ({:.1}%)",
                    sp.high_water_bytes as f64 / 1e9,
                    sp.reusable_bytes as f64 / 1e9,
                    sp.reusable_fraction() * 100.0
                ),
            );
        }
        set_phase(&store_path, Phase::Verified, |st| {
            st.archive_slot = Some(archive.slot);
            st.archive_checksum = Some(archive.checksum.clone());
            st.store_hash = Some(got.clone());
            st.records = Some(report.records as u64);
            st.store_high_water_bytes = space.as_ref().map(|s| s.high_water_bytes);
            st.store_reusable_bytes = space.as_ref().map(|s| s.reusable_bytes);
        });
        if let Err(e) = std::fs::remove_file(store_path.join(IN_PROGRESS)) {
            eprintln!(
                "error: the load succeeded but the in-progress marker could not be \
                 removed ({e}); the source will keep refusing this store."
            );
            return ExitCode::FAILURE;
        }

        // There was a phase here that moved the extracted snapshot into
        // `accounts/run/` and the bank manifest into the snapshots directory,
        // claiming to save Agave decompressing the same 127 GB again. It did
        // not work, for two independent reasons, and a feature that claims a
        // saving it does not deliver is worse than its absence:
        //
        //   * fastboot reads bank snapshots from `bank_snapshots_dir`, which
        //     is the LEDGER directory, not the snapshots directory.
        //   * a bank snapshot is only loadable if it carries a fastboot
        //     version file (`is_bank_snapshot_loadable`), and only Agave's own
        //     packager writes one. An archive does not contain it.
        //
        // So the placed snapshot would have been ignored, Agave would have
        // rebuilt its storages from the archive anyway, and the files left in
        // `accounts/run/` would have been at best useless. Agave's cold-start
        // rebuild is a cost to pay once; what avoids it on later starts is
        // fastboot, which needs a clean shutdown.
        //
        // See docs/authoritative-restart.md.
    }

    // ---- phase 6: exec the validator, authoritative ---------------------
    let argv = {
        let mut v = vec![doc.validator.binary.clone()];
        v.extend(doc.validator_args());
        v
    };
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);

    // Fill in the seam variables, but never override one that is already set.
    //
    // systemd's EnvironmentFile is how the operator chooses a state, and
    // state-store.env documents that as the one place to edit. A tool that
    // silently forced AUTHORITATIVE would make that file a lie -- somebody
    // who had deliberately commented a line out would get it anyway. So the
    // defaults here apply only where the environment is silent, and the
    // effective mode is printed either way.
    let mut defaults = vec![
        ("AGAVE_STATE_STORE_PATH", store_path.display().to_string()),
        ("AGAVE_STATE_STORE_ACTIVE_ACCOUNTS", active.to_string()),
        ("AGAVE_STATE_STORE_RECORD_CAPACITY", capacity.to_string()),
        ("AGAVE_STATE_STORE_SERVE", "1".to_string()),
        ("AGAVE_STATE_STORE_AUTHORITATIVE", "1".to_string()),
        ("AGAVE_STATE_STORE_ACCEPT_NO_PROGRAM_SCANS", "1".to_string()),
    ];
    for (k, v) in defaults.drain(..) {
        match std::env::var(k) {
            Ok(existing) => say("env", &format!("{k}={existing} (from the environment)")),
            Err(_) => {
                say("env", &format!("{k}={v} (default)"));
                cmd.env(k, v);
            }
        }
    }

    // Printed after the env decisions, so `--no-exec` is a usable preview of
    // the mode the node would come up in -- which is the main reason to have
    // it. It used to return before any of this was worked out.
    // Written BEFORE the exec, because after it this process is the
    // validator and will never run another line of this code.
    if !no_exec {
        let checkpoint = std::fs::read_to_string(state_path(&store_path))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("checkpoint_slot=")?.parse::<u64>().ok())
            });
        set_phase(&store_path, Phase::Running, |st| {
            st.checkpoint_slot = checkpoint;
        });
    }

    // Authoritative mode fixes which snapshot the node may boot from: the
    // store's checkpoint. If Agave is allowed to fetch, it will take a newer
    // one -- observed on the first real start, a store at slot 475287653 and a
    // download for 475387677 -- and reconstruct the bank at a slot the store
    // knows nothing about. The index is answered from the store, so that is a
    // guaranteed verification failure reached after 126 GB of download.
    //
    // Checked here because this is the only place that knows both the mode and
    // the argv.
    let authoritative_effective = std::env::var("AGAVE_STATE_STORE_AUTHORITATIVE")
        .map(|v| v == "1")
        .unwrap_or(true);
    if authoritative_effective && !argv.iter().any(|a| a == "--no-snapshot-fetch") {
        eprintln!(
            "error: authoritative mode without --no-snapshot-fetch. The node would \
             look for a snapshot newer than the store's checkpoint, boot a bank at \
             that slot, and have its accounts answered from a store that stops at an \
             earlier one. Set \"no_snapshot_fetch\": true in the validator section."
        );
        set_phase(&store_path, Phase::Failed, |st| {
            st.error = Some("authoritative without --no-snapshot-fetch".to_string());
        });
        return ExitCode::FAILURE;
    }

    // Say so at the start, not at the next restart.
    //
    // The refusal below fires when the damage is already done -- the store has
    // moved past every bank and the only way back is a rebuild. This is the
    // same condition caught one run earlier, while it is still free to fix: an
    // authoritative node that writes no bank snapshots is building towards
    // being unrestartable, and the first flush is the point of no return.
    //
    // A warning rather than a refusal, because this start is fine. It is the
    // *next* one that will not be.
    if authoritative_effective
        && !argv.iter().any(|a| a == "--snapshots-on-request-only")
    {
        let how = if argv.iter().any(|a| a == "--no-snapshots") {
            "no_snapshots leaves Agave in SnapshotUsage::LoadOnly, which refuses even a              snapshot asked for explicitly"
        } else {
            "no snapshot generation is configured"
        };
        eprintln!(
            "warning: this node will not be restartable. In authoritative mode the store is              the durable tier and moves forward on every flush, but the bank's capitalization,              lattice hash and blockhash queue come only from a snapshot -- and {how}. From the              first flush onwards the two describe different moments, and the only way back is              to re-bootstrap the store from an archive. Set \"snapshots_on_request_only\":              true in the validator section instead, and have something ask for a bank snapshot              periodically."
        );
    }

    // The mirror of the check above, and the one that was missing.
    //
    // In authoritative mode the store *is* the durable tier, so it moves
    // forward as slots are flushed -- but the bank does not. The bank's
    // capitalization, lattice hash and blockhash queue come from a snapshot,
    // and once the store's checkpoint passes the newest snapshot's slot the
    // two describe different moments. Agave then rebuilds the bank at the
    // snapshot's slot, asks the store for the index, and refuses to start:
    //
    //     capitalization mismatch: expected 638407310879519670,
    //                             calculated 638407349506301848
    //
    // Observed for real with a store at slot 475287705 and the only archive at
    // 475287653. The message names neither the store nor the snapshot, so it
    // tells an operator nothing about what to do. Refusing here, before a
    // four-minute bank rebuild, says what is wrong and what fixes it.
    //
    // A bank snapshot in the ledger at or after the store's checkpoint makes
    // the pair coherent again -- that is what fastboot loads -- so the refusal
    // only stands when there is none.
    if authoritative_effective {
        let checkpoint = std::fs::read_to_string(state_path(&store_path))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("checkpoint_slot=")?.parse::<u64>().ok())
            });
        let archives_dir = doc
            .shadow
            .snapshot_archives_dir
            .clone()
            .or_else(|| doc.validator.snapshots.as_ref().map(PathBuf::from))
            .map(|d| if d.join("remote").is_dir() { d.join("remote") } else { d });
        let archive_slot = archives_dir.as_deref().and_then(newest_archive).map(|a| a.slot);
        // Agave hangs the bank snapshots directory off `--snapshots`, falling
        // back to the ledger. Not off `shadow.snapshot_archives_dir`, which is
        // this flow's own setting for where the *archives* are.
        let bank_snapshots_parent = doc
            .validator
            .snapshots
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| doc.validator.ledger.as_ref().map(PathBuf::from));
        if let (Some(checkpoint), Some(archive_slot)) = (checkpoint, archive_slot)
            && checkpoint > archive_slot
            && newest_bank_snapshot_slot(bank_snapshots_parent.as_deref())
                .is_none_or(|bank_slot| bank_slot != checkpoint)
        {
            eprintln!(
                "error: the store has moved past every bank this node can boot. Its \
                 checkpoint is slot {checkpoint}; the newest snapshot archive is slot \
                 {archive_slot}, and there is no bank snapshot at slot {checkpoint}. \
                 It has to be that slot exactly: a bank carries the capitalization and \
                 lattice hash of one moment, and the store holds the accounts of one \
                 moment, so a bank from any other slot disagrees with it in one \
                 direction or the other. Agave would rebuild the bank at \
                 {archive_slot}, take the accounts index from the store at \
                 {checkpoint}, and refuse to start on a capitalization mismatch.\n\
                 \n\
                 This is what \"no_snapshots\": true costs in authoritative mode: the \
                 store advances on every flush and nothing ever writes a bank to match \
                 it, so the node is unrestartable from its first flush onwards. Either \
                 fetch a snapshot archive at slot {checkpoint} or later and re-bootstrap \
                 the store from it, or let the node write bank snapshots so a restart \
                 has something to fastboot from."
            );
            set_phase(&store_path, Phase::Failed, |st| {
                st.error = Some(format!(
                    "store at {checkpoint} is ahead of the newest bank at {archive_slot}"
                ));
            });
            return ExitCode::FAILURE;
        }
    }

    say("run", &format!("exec {}", argv[0]));
    if no_exec {
        say("run", "--no-exec given, stopping here");
        return ExitCode::SUCCESS;
    }

    let err = cmd.exec();
    eprintln!("error: could not exec {}: {err}", argv[0]);
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout worth pinning, because the first version of this looked
    /// under `<ledger>/snapshot` and would have passed every node as having no
    /// bank snapshot: they live in `<snapshots dir>/snapshots/<slot>/`.
    #[test]
    fn the_newest_bank_snapshot_is_found_beside_the_archives() {
        assert_eq!(newest_bank_snapshot_slot(None), None, "nothing configured");

        let dir = std::env::temp_dir().join(format!("follower-up-bank-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(
            newest_bank_snapshot_slot(Some(&dir)),
            None,
            "a snapshots directory with no bank snapshots directory has no bank"
        );

        let banks = dir.join(BANK_SNAPSHOTS_DIR);
        std::fs::create_dir_all(&banks).unwrap();
        assert_eq!(
            newest_bank_snapshot_slot(Some(&dir)),
            None,
            "an empty bank snapshots directory is the same answer"
        );

        for slot in ["475287653", "475287705", "475287690"] {
            std::fs::create_dir_all(banks.join(slot)).unwrap();
        }
        // Agave leaves these behind; a check that panics on one is worse than
        // no check. Observed on the real box.
        std::fs::create_dir_all(banks.join("tmp-snapshot-archive-UT0ymr")).unwrap();
        assert_eq!(newest_bank_snapshot_slot(Some(&dir)), Some(475287705));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

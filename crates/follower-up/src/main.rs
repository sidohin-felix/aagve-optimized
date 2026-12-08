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
//! It does use what the fetch brought down, though: if an incremental archive
//! based on the newest full one is sitting beside it, both are loaded, and the
//! store ends up at the incremental's slot rather than the full archive's.
//! That is tens of thousands of slots the node does not have to replay, for a
//! few hundred MB -- and it is the difference that decides whether the node's
//! replay stays ahead of the blockstore window trimming underneath it. The
//! pair is verified to the same standard a full archive alone is, because
//! both kinds of archive carry the whole-state accounts lattice hash at their
//! own slot: `SnapshotPackage::new` computes it before it looks at the
//! snapshot kind.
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
        /// Set only when an incremental was paired with the full archive.
        /// Then it, not `archive_slot`, is the slot the store ends up at.
        pub incremental_slot: Option<u64>,
        pub incremental_checksum: Option<String>,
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
            if let Some(v) = self.incremental_slot {
                let _ = writeln!(out, "incremental_slot={v}");
            }
            if let Some(v) = &self.incremental_checksum {
                let _ = writeln!(out, "incremental_checksum={v}");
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
#[derive(Clone, Debug, PartialEq, Eq)]
struct Archive {
    path: PathBuf,
    /// The slot the archive's state is as of.
    slot: u64,
    checksum: String,
    /// `Some(base)` for an incremental archive: the slot of the full archive
    /// it builds on. Its own storages cover `(base, slot]`.
    base_slot: Option<u64>,
}

/// Bank snapshots live in `<snapshots dir>/snapshots/<slot>/`.
///
/// Agave calls this `BANK_SNAPSHOTS_DIR` and hangs it off `--snapshots` (the
/// ledger directory when that is not given), so the path doubles the word:
/// `/data/solana/snapshots/snapshots/475287705`. Easy to get wrong -- the
/// first version of this looked under `<ledger>/snapshot`, which exists on no
/// node.
const BANK_SNAPSHOTS_DIR: &str = "snapshots";

/// Where `boot-follower` lives, so the rebuild path can hand back to it.
///
/// Beside this binary first, which is how both are installed
/// (`/data/solana/bin`), then `BOOT_FOLLOWER` for anyone who puts it
/// elsewhere. Returns `None` rather than guessing a path that does not exist:
/// the caller says so and degrades, instead of exec'ing into nothing.
fn boot_follower_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("BOOT_FOLLOWER") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let beside = std::env::current_exe()
        .ok()?
        .parent()?
        .join("boot-follower");
    beside.is_file().then_some(beside)
}

/// The newest bank snapshot slot Agave could actually LOAD, if any.
///
/// A bank snapshot is what fastboot loads: the serialized bank without an
/// archive. It is the only thing that can put a bank back at the slot an
/// authoritative store has reached.
///
/// `None` covers "nothing configured", "no such directory" and "no loadable
/// bank snapshot in it" alike, because all three mean the same to the caller:
/// there is nothing here to boot a bank from. A non-numeric entry is skipped
/// rather than fatal -- Agave leaves `tmp-snapshot-archive-*` directories in
/// there, and a check that panics on one is worse than no check.
///
/// Loadability is the `version` file, not the directory name. This counted
/// directories until 2026-12-05, and that is the mistake `0033` exists
/// because of: it shipped twenty-six bank snapshots that existed, looked
/// right, and could not be loaded by any of them, because
/// `is_bank_snapshot_loadable` returns false without that file. The window is
/// real and routinely open -- ABS creates the directory, writes the bank, and
/// adds `version` last, so for the seconds in between the newest directory is
/// not yet a bank. Counting it then is wrong in both directions: it can report
/// a bank Agave will refuse, and it can hide an older loadable bank that does
/// match the checkpoint, which turns a clean restart into an 80-minute
/// rebuild.
fn newest_bank_snapshot_slot(snapshots_dir: Option<&Path>) -> Option<u64> {
    let dir = snapshots_dir?.join(BANK_SNAPSHOTS_DIR);
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| {
            let e = e.ok()?;
            let slot = e.file_name().to_str()?.parse::<u64>().ok()?;
            e.path().join("version").is_file().then_some(slot)
        })
        .max()
}

/// `snapshot-<slot>-<checksum>.tar.zst`
fn parse_archive(path: &Path) -> Option<Archive> {
    let name = path.file_name()?.to_str()?;
    // Checked before the full form, because the full form's prefix is a
    // suffix of this one: `incremental-snapshot-` contains `snapshot-`, and
    // `strip_prefix` on the shorter name would simply fail -- but relying on
    // that is relying on an accident of the two names.
    if let Some(rest) = name.strip_prefix("incremental-snapshot-") {
        let stem = rest.strip_suffix(".tar.zst")?;
        // `<base>-<slot>-<checksum>`; the checksum is base58 and contains no
        // dashes, so splitting twice from the left is unambiguous.
        let (base, rest) = stem.split_once('-')?;
        let (slot, checksum) = rest.split_once('-')?;
        return Some(Archive {
            path: path.to_path_buf(),
            slot: slot.parse().ok()?,
            checksum: checksum.to_string(),
            base_slot: Some(base.parse().ok()?),
        });
    }
    let rest = name.strip_prefix("snapshot-")?;
    let stem = rest.strip_suffix(".tar.zst")?;
    let (slot, checksum) = stem.split_once('-')?;
    Some(Archive {
        path: path.to_path_buf(),
        slot: slot.parse().ok()?,
        checksum: checksum.to_string(),
        base_slot: None,
    })
}

/// The newest full snapshot archive under `dir`, by slot.
fn newest_archive(dir: &Path) -> Option<Archive> {
    let mut best: Option<Archive> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        if let Some(a) = parse_archive(&entry.path())
            && a.base_slot.is_none()
            && best.as_ref().is_none_or(|b| a.slot > b.slot)
        {
            best = Some(a);
        }
    }
    best
}

/// The slot Agave can rebuild a bank at from the archives in `dir`.
///
/// The incremental's slot when the pair is there, the full archive's
/// otherwise. Not the same as [`newest_archive`]'s slot, and the difference
/// is load-bearing: after a paired bootstrap the store sits at the
/// incremental's slot, so a guard comparing the checkpoint against the *full*
/// archive's slot concludes the store has outrun the only bank this node can
/// boot -- and refuses every restart. Agave rebuilt that exact slot on the
/// first start and can do it again.
fn effective_boot_slot(dir: &Path) -> Option<u64> {
    let full = newest_archive(dir)?;
    Some(
        newest_incremental_for(dir, full.slot)
            .map(|inc| inc.slot)
            .unwrap_or(full.slot),
    )
}

/// The newest incremental archive built on the full archive at `full_slot`.
///
/// Matching on the base slot is Agave's own rule for whether an incremental
/// belongs to a full snapshot (`snapshot_utils::...`, which compares
/// `full.slot() == incremental.base_slot()`), and it is the only thing that
/// makes the merge sound: the incremental holds the storages for
/// `(base_slot, slot]`, so pairing it with any other full archive would leave
/// a hole between that archive's slot and `base_slot` which nothing in the
/// store would ever fill. The hash check downstream would catch it, but it is
/// better not to spend an hour loading something that cannot be right.
///
/// An incremental left over from a previous bootstrap is therefore ignored
/// rather than mistaken for this one's.
fn newest_incremental_for(dir: &Path, full_slot: u64) -> Option<Archive> {
    let mut best: Option<Archive> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        if let Some(a) = parse_archive(&entry.path())
            && a.base_slot == Some(full_slot)
            && a.slot > full_slot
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
            // This open only reads, so the claim is not at stake here. It is
            // set anyway: the rule is that every opener of this store names
            // the owners it would maintain, because the one that forgets is
            // the one that quietly narrows the claim for everybody.
            indexed_owners: state_store::index_owners_of_interest(),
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
        let full = archives_dir.as_deref().and_then(newest_archive);
        let incremental = full.as_ref().and_then(|a| {
            archives_dir
                .as_deref()
                .and_then(|d| newest_incremental_for(d, a.slot))
        });
        match &full {
            Some(a) => {
                say(
                    "check",
                    &format!("archive: slot {} checksum {}", a.slot, a.checksum),
                );
                match &incremental {
                    Some(inc) => say(
                        "check",
                        &format!(
                            "incremental: slot {} checksum {} -- the store would end up \
                             at {}, saving {} slots of replay",
                            inc.slot,
                            inc.checksum,
                            inc.slot,
                            inc.slot - a.slot
                        ),
                    ),
                    None => say(
                        "check",
                        "incremental: none based on that archive; the store would end \
                         up at the full archive's slot",
                    ),
                }
            }
            None => say("check", "archive: none found"),
        }
        say(
            "check",
            if bootstrapped {
                "would skip extraction and bootstrap, and exec the validator"
            } else if incremental.is_some() {
                "would extract the pair and bootstrap the store, then exec"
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

        // An incremental based on this full archive, if the fetch brought one
        // down. Its storages cover (archive.slot, incremental.slot], so
        // loading both leaves the store at the incremental's slot and saves
        // replaying the difference -- tens of thousands of slots, for a few
        // hundred MB.
        //
        // `target` is whichever archive describes the state the store should
        // end up holding, and it is the one whose checksum the result is
        // checked against. Both kinds carry the whole-state accounts lattice
        // hash at their own slot -- `SnapshotPackage::new` computes it before
        // it looks at the snapshot kind -- so the pair is verified to exactly
        // the standard a full archive alone is.
        let incremental = newest_incremental_for(&archives_dir, archive.slot);
        if let Some(inc) = &incremental {
            say(
                "archive",
                &format!(
                    "incremental slot {} checksum {}, covering {} slots above the full \
                     archive",
                    inc.slot,
                    inc.checksum,
                    inc.slot - archive.slot
                ),
            );
        } else {
            say(
                "archive",
                "no incremental based on this archive; the store will end up at the \
                 full archive's slot",
            );
        }
        let target = incremental.as_ref().unwrap_or(&archive);

        set_phase(&store_path, Phase::Extracting, |st| {
            st.archive_slot = Some(archive.slot);
            st.archive_checksum = Some(archive.checksum.clone());
            st.incremental_slot = incremental.as_ref().map(|i| i.slot);
            st.incremental_checksum = incremental.as_ref().map(|i| i.checksum.clone());
        });

        // ---- phase 3: extract, unless already extracted ----------------
        let work = store_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("follower-up-extracted");
        // The incremental goes in its own directory rather than on top of the
        // full one. Both archives carry a `snapshots/<slot>/` bank manifest
        // and extracting one over the other would interleave two banks in one
        // tree; the loader only reads `accounts/`, but a directory that looks
        // like one snapshot and is two is a trap for everything else that
        // might look in there -- including a person at an awkward hour.
        let inc_work = work.with_extension("incremental");
        // The marker names the whole pair. Extracting a full archive and then
        // pairing an incremental with it on a later run must re-extract, and a
        // marker holding only the full's checksum would skip that silently and
        // bootstrap a store one incremental short of what the state file
        // claims.
        let identity = match &incremental {
            Some(inc) => format!("{}+{}", archive.checksum, inc.checksum),
            None => archive.checksum.clone(),
        };
        let marker = work.join(".extracted-ok");
        if marker.exists() && std::fs::read_to_string(&marker).unwrap_or_default().trim() == identity {
            say("extract", "already extracted for this pair, skipping");
        } else {
            for dir in [&work, &inc_work] {
                if dir.exists() {
                    say("extract", &format!("clearing a previous extraction at {dir:?}"));
                    if let Err(e) = std::fs::remove_dir_all(dir) {
                        eprintln!("error: cannot clear {dir:?}: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            let t = Instant::now();
            let mut jobs: Vec<(&PathBuf, &PathBuf)> = vec![(&archive.path, &work)];
            if let Some(inc) = &incremental {
                jobs.push((&inc.path, &inc_work));
            }
            for (src, dst) in jobs {
                if let Err(e) = std::fs::create_dir_all(dst) {
                    eprintln!("error: cannot create {dst:?}: {e}");
                    return ExitCode::FAILURE;
                }
                say("extract", &format!("{src:?} -> {dst:?}"));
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
                    .arg(src)
                    .arg("-C")
                    .arg(dst)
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
                    .arg(dst)
                    .status();
            }

            // The marker is written only after every tar succeeds, so an
            // interrupted extraction is never mistaken for a finished one --
            // and it names the pair, not just the full archive.
            let _ = std::fs::write(&marker, &identity);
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
            st.incremental_slot = incremental.as_ref().map(|i| i.slot);
            st.incremental_checksum = incremental.as_ref().map(|i| i.checksum.clone());
        });
        let t = Instant::now();
        let mut store = match StateStore::open(
            &store_path,
            StoreConfig {
                active_accounts: active,
                record_capacity: capacity,
                // Not `default()`. `bulk_load` maintains the owner index only
                // for the owners its config names, and narrows the store's
                // claim to exactly what it maintained -- so loading with an
                // empty list builds no index and then *deletes* the claim.
                // The store comes out with all three totals correct and
                // unable to answer startup's question, which costs a full
                // scan of every record on the first start: 1.24 billion of
                // them on this store.
                //
                // The scan is why this matters rather than being a tidiness
                // argument. It is also why the owners come from the store
                // crate: `store-bootstrap` had this right and this path did
                // not, because the list was defined somewhere only
                // `store-bootstrap` could reach.
                indexed_owners: state_store::index_owners_of_interest(),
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
        let mut dirs: Vec<PathBuf> = vec![work.clone()];
        if incremental.is_some() {
            dirs.push(inc_work.clone());
        }
        let report = snapshot_reader::bucketed::load_bucketed_across(
            &mut store,
            &dirs,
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
        if got != target.checksum {
            eprintln!(
                "error: hash mismatch.\n  the {} archive says {}\n  the store produced \
                 {got}\nThe store does not hold the state that snapshot describes.",
                if incremental.is_some() {
                    "incremental"
                } else {
                    "full"
                },
                target.checksum
            );
            drop(store);
            let _ = std::fs::remove_file(store_path.join("mdbx.dat"));
            let _ = std::fs::remove_file(store_path.join("mdbx.lck"));
            let _ = std::fs::remove_file(store_path.join(IN_PROGRESS));
            eprintln!("note: removed the store, since its contents are wrong.");
            set_phase(&store_path, Phase::Failed, |st| {
                st.error = Some(format!(
                    "hash mismatch: archive says {}, store produced {got}",
                    target.checksum
                ));
                st.store_hash = Some(got.clone());
                st.archive_checksum = Some(archive.checksum.clone());
                st.incremental_slot = incremental.as_ref().map(|i| i.slot);
                st.incremental_checksum = incremental.as_ref().map(|i| i.checksum.clone());
            });
            return ExitCode::FAILURE;
        }
        say(
            "bootstrap",
            if incremental.is_some() {
                "hash matches the incremental archive's filename, so the pair composed \
                 correctly"
            } else {
                "hash matches the archive filename"
            },
        );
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
            st.incremental_slot = incremental.as_ref().map(|i| i.slot);
            st.incremental_checksum = incremental.as_ref().map(|i| i.checksum.clone());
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
        // The slot Agave can actually rebuild a bank at, which is the
        // incremental's when the pair is there -- not the full archive's.
        // Getting this wrong refuses every restart after a paired bootstrap:
        // the store sits at the incremental's slot, `newest_archive` returns
        // the full's by design, and the guard below concludes the store has
        // outrun the node's only bank when in fact the pair rebuilds exactly
        // that slot. Agave does it on the first start; it can do it again.
        let archive_slot = archives_dir.as_deref().and_then(effective_boot_slot);
        // Agave hangs the bank snapshots directory off `--snapshots`, falling
        // back to the ledger. Not off `shadow.snapshot_archives_dir`, which is
        // this flow's own setting for where the *archives* are.
        let bank_snapshots_parent = doc
            .validator
            .snapshots
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| doc.validator.ledger.as_ref().map(PathBuf::from));
        // A bank ahead of the store is unusable, so drop it.
        //
        // The guard below catches the store running past every bank. This
        // is the same incoherence from the other side, and it was missing:
        // Agave fastboots from the newest bank snapshot it finds, so a
        // bank at a slot the store has not reached makes it load a moment
        // the store cannot answer for and refuse:
        //
        //     failed to load bank from snapshot '.../476157945/476157945':
        //     capitalization mismatch
        //
        // Seen after an automatic rebuild: the store came back at
        // 476134701 and a bank at 476157945 was still on disk, so the node
        // crash-looped six times until systemd gave up -- having just
        // spent eighty minutes rebuilding correctly.
        //
        // Nothing is lost by removing it. A bank is only ever useful beside
        // a store at its own slot; this store cannot roll forward to meet
        // it, and no other store will be opened here. Reachable by any
        // step that moves the store backwards while banks remain -- a
        // rebuild, a filesystem rollback, a restore by hand -- which is
        // why it belongs here rather than only in the rebuild path.
        if let (Some(checkpoint), Some(dir)) = (checkpoint, bank_snapshots_parent.as_deref()) {
            let banks = dir.join("snapshots");
            if let Ok(entries) = std::fs::read_dir(&banks) {
                let mut ahead: Vec<(u64, PathBuf)> = Vec::new();
                for e in entries.flatten() {
                    if let Some(slot) = e
                        .file_name()
                        .to_str()
                        .and_then(|n| n.parse::<u64>().ok())
                        && slot > checkpoint
                    {
                        ahead.push((slot, e.path()));
                    }
                }
                ahead.sort_unstable_by_key(|(slot, _)| *slot);
                for (slot, path) in &ahead {
                    if std::fs::remove_dir_all(path).is_ok() {
                        say(
                            "store",
                            &format!(
                                "dropped bank snapshot {slot}, which is ahead of the store at \
                                 {checkpoint} and cannot be loaded with it"
                            ),
                        );
                    }
                }
            }
        }

        // Bound once, so every message below can name the bank rather than
        // standing in the archive's slot for it.
        let newest_bank = newest_bank_snapshot_slot(bank_snapshots_parent.as_deref());
        let bank_says = match newest_bank {
            Some(slot) => slot.to_string(),
            None => "none loadable".to_string(),
        };
        if let (Some(checkpoint), Some(archive_slot)) = (checkpoint, archive_slot)
            && checkpoint > archive_slot
            && newest_bank.is_none_or(|bank_slot| bank_slot != checkpoint)
        {
            // Recover rather than stop, when the archives to recover from are
            // right here.
            //
            // This condition means the store is unbootable: its checkpoint is
            // past every bank, and a collapsed view keyed by pubkey cannot be
            // rolled back to meet one. Nothing is lost by rebuilding it -- the
            // state it holds is unreachable either way. What refusing costs is
            // an operator reading an error and typing the rebuild by hand,
            // which is the difference between a delay and an outage.
            //
            // So: drop the store and re-exec. The next pass finds no store,
            // takes the bootstrap path it already has, and comes up on its own.
            // It is the same work either way, minus the wait for a human.
            //
            // Only when a full archive is actually present. Without one there
            // is nothing to rebuild from and the refusal below is the honest
            // answer.
            let can_rebuild = archives_dir
                .as_deref()
                .map(|d| newest_archive(d).is_some())
                .unwrap_or(false);
            if can_rebuild {
                eprintln!(
                    "warning: the store has moved past every bank this node can boot \
                     (checkpoint {checkpoint}, newest loadable bank {bank_says}, newest \
                     archive {archive_slot}). Rebuilding it from the archive, because the \
                     state it holds is unreachable either way and the archives are \
                     already here. This takes as long as the original bootstrap."
                );
                set_phase(&store_path, Phase::Failed, |st| {
                    st.error = Some(format!(
                        "store at {checkpoint} was ahead of the newest loadable bank \
                         ({bank_says}); rebuilding from the archive"
                    ));
                });
                for f in ["mdbx.dat", "mdbx.lck", "follower-up.state"] {
                    let _ = std::fs::remove_file(store_path.join(f));
                }
                // The bank snapshots have to go too.
                //
                // They describe the store that is being thrown away. Leave
                // them and Agave fastboots from the newest one -- which is
                // ahead of the slot the rebuild lands on -- and refuses with a
                // capitalization mismatch, in a restart loop, having just
                // spent 80 minutes rebuilding. Seen exactly that: a rebuild to
                // 476134701 against a leftover bank at 476157945, six
                // restarts.
                //
                // A bank is only ever useful alongside a store at its own
                // slot, so a bank from the discarded lineage is never useful
                // again. The archive the rebuild uses carries its own.
                if let Some(dir) = bank_snapshots_parent.as_deref() {
                    let banks = dir.join("snapshots");
                    match std::fs::read_dir(&banks) {
                        Ok(entries) => {
                            let mut dropped = 0usize;
                            for e in entries.flatten() {
                                if std::fs::remove_dir_all(e.path()).is_ok() {
                                    dropped += 1;
                                }
                            }
                            if dropped > 0 {
                                say(
                                    "store",
                                    &format!(
                                        "dropped {dropped} bank snapshot(s) of the discarded store"
                                    ),
                                );
                            }
                        }
                        Err(_) => {}
                    }
                }
                // Re-run through `boot-follower`, NOT through ourselves.
                //
                // This used to re-exec `current_exe()`, which meant the rebuild
                // took whatever archive happened to be on disk without asking
                // how old it was. `boot-follower` is where that question is
                // asked -- it compares the archive's landing slot against the
                // cluster tip and discards anything past
                // MAX_ARCHIVE_AGE_SLOTS -- and skipping it made that check
                // unreachable from the path that needs it most.
                //
                // What it cost, on blockchain3 on 2026-12-08: the unit was
                // SIGKILLed after a stop timed out, which left the checkpoint
                // above the newest loadable bank (the millisecond race `0049`
                // does not close). follower-up correctly dropped the store and
                // re-ran itself -- and bootstrapped from the 6 December
                // archives, landing the node at slot 477692495 against a
                // cluster at 478895476. **1.2 million slots behind**, which no
                // amount of replay recovers, so it wedged: repair asked for
                // nothing, no bank was ever frozen, and it sat there for six
                // hours looking active.
                //
                // Handing back to `boot-follower` makes the rebuild take the
                // same decision as a cold start: discard a stale archive and
                // fetch a current one. It terminates, because boot-follower
                // execs follower-up once the archive question is settled, and
                // its own fetch-attempt counter bounds the case where a
                // rebuilt store is immediately unbootable again.
                say(
                    "store",
                    "dropped the unbootable store, handing back to boot-follower so the \
                     archive's age is checked before rebuilding",
                );
                let exe = match boot_follower_path() {
                    Some(p) => p,
                    None => {
                        // Falling back to ourselves is worse than failing only
                        // if the archive is stale, and we cannot tell without
                        // boot-follower. Say so loudly and carry on rather than
                        // leaving the node down: a rebuild from a stale archive
                        // is recoverable by hand, a unit that refuses to start
                        // needs the same hand sooner.
                        eprintln!(
                            "warning: cannot find boot-follower; rebuilding through this \
                             binary instead, which does NOT check the archive's age. If \
                             the node comes up far behind the tip, empty the store and \
                             start the unit so boot-follower can fetch a current archive."
                        );
                        match std::env::current_exe() {
                            Ok(e) => e,
                            Err(e) => {
                                eprintln!("error: cannot find own path to re-run: {e}");
                                return ExitCode::FAILURE;
                            }
                        }
                    }
                };
                let mut again = std::process::Command::new(exe);
                again.args(std::env::args_os().skip(1));
                let err = again.exec();
                eprintln!("error: could not re-run to rebuild the store: {err}");
                return ExitCode::FAILURE;
            }
            eprintln!(
                "error: the store has moved past every bank this node can boot. Its \
                 checkpoint is slot {checkpoint}; the newest snapshot archive is slot \
                 {archive_slot}; the newest bank snapshot it could load is {bank_says}, \
                 and there is none at slot {checkpoint}. \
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
                    "store at {checkpoint} is ahead of the newest loadable bank \
                     ({bank_says})"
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
        assert_eq!(
            newest_bank_snapshot_slot(Some(&dir)),
            None,
            "directories alone are not banks: without `version` Agave will not load one"
        );

        for slot in ["475287653", "475287690"] {
            std::fs::write(banks.join(slot).join("version"), "1.2.0").unwrap();
        }
        assert_eq!(
            newest_bank_snapshot_slot(Some(&dir)),
            Some(475287690),
            "the newest LOADABLE bank, not the newest directory -- 475287705 has no \
             version file, which is exactly the window ABS leaves open while it writes"
        );

        std::fs::write(banks.join("475287705").join("version"), "1.2.0").unwrap();
        assert_eq!(
            newest_bank_snapshot_slot(Some(&dir)),
            Some(475287705),
            "once ABS finishes, the newest directory is a bank after all"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_archive_names_itself() {
        let full = parse_archive(Path::new("/x/snapshot-475587729-Dmnaozuk.tar.zst"))
            .expect("a full archive");
        assert_eq!(full.slot, 475587729);
        assert_eq!(full.checksum, "Dmnaozuk");
        assert_eq!(full.base_slot, None, "a full archive has no base");

        let inc = parse_archive(Path::new(
            "/x/incremental-snapshot-475587729-475630137-3FAWv2Fz.tar.zst",
        ))
        .expect("an incremental archive");
        assert_eq!(
            inc.slot, 475630137,
            "the SECOND number is the slot it is as of"
        );
        assert_eq!(inc.base_slot, Some(475587729), "the first is its base");
        assert_eq!(inc.checksum, "3FAWv2Fz");

        for not_one in [
            "/x/snapshot-475587729.tar.zst",       // no checksum
            "/x/incremental-snapshot-100-abc.tar.zst", // only one number
            "/x/snapshot-notaslot-abc.tar.zst",
            "/x/tmp-snapshot-archive-UT0ymr",
            "/x/snapshot-100-abc.tar.bz2",
        ] {
            assert!(
                parse_archive(Path::new(not_one)).is_none(),
                "{not_one} is not an archive this tool can use"
            );
        }
    }

    /// The pairing rule, and the regression that comes with teaching
    /// `parse_archive` the incremental form: `newest_archive` picks by slot,
    /// and an incremental's slot is always higher than its base's, so without
    /// the `base_slot.is_none()` filter the newest "full" archive would be an
    /// incremental -- and the bootstrap would extract it alone and load a
    /// fraction of the state, with no full archive underneath it.
    #[test]
    fn an_incremental_is_paired_only_with_the_full_it_is_based_on() {
        let dir = std::env::temp_dir().join(format!("follower-up-pair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "snapshot-90-fullA.tar.zst",
            "snapshot-100-fullB.tar.zst",
            "incremental-snapshot-100-150-incA.tar.zst",
            "incremental-snapshot-100-160-incB.tar.zst",
            "incremental-snapshot-90-95-incC.tar.zst",
        ] {
            std::fs::write(dir.join(name), b"not really an archive").unwrap();
        }

        let full = newest_archive(&dir).expect("a full archive");
        assert_eq!(
            full.slot, 100,
            "the newest FULL archive, not the newest archive -- 160 is an incremental"
        );
        assert_eq!(full.checksum, "fullB");

        let inc = newest_incremental_for(&dir, 100).expect("an incremental for it");
        assert_eq!(inc.slot, 160, "the newest incremental based on slot 100");
        assert_eq!(inc.checksum, "incB");

        assert_eq!(
            newest_incremental_for(&dir, 90).map(|a| a.slot),
            Some(95),
            "the one based on 90 belongs to the other full archive"
        );
        assert_eq!(
            newest_incremental_for(&dir, 120).map(|a| a.slot),
            None,
            "an incremental based on no archive here is not a pair"
        );

        // The slot a bank can be rebuilt at is the incremental's, which is
        // what a restart after a paired bootstrap depends on.
        assert_eq!(
            effective_boot_slot(&dir),
            Some(160),
            "with a pair, the bank can be rebuilt at the incremental's slot"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

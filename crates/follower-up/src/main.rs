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
    snapshot_reader::Loader,
    state_store::{StateStore, StoreConfig},
    std::{
        path::{Path, PathBuf},
        process::ExitCode,
        time::Instant,
    },
};

fn say(phase: &str, msg: &str) {
    println!("follower-up [{phase}] {msg}");
}

/// A snapshot archive, as its filename describes itself.
struct Archive {
    path: PathBuf,
    slot: u64,
    checksum: String,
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
    let mut no_place = false;
    let mut check = false;
    for a in &args {
        match a.as_str() {
            "--check" => check = true,
            "--no-exec" => no_exec = true,
            "--no-place" => no_place = true,
            "-h" | "--help" => {
                println!(
                    "follower-up [config.json] [--check] [--no-exec] [--no-place]\n\n\
                     Brings the store up and then execs the validator.\n\n\
                     --check     REPORT ONLY. Says what it would do and changes nothing.\n\
                     \x20           Use this to inspect a node. It is the only safe flag\n\
                     \x20           to run against a box that is already busy.\n\
                     --no-exec   DOES THE WORK -- extract and bootstrap -- then stops\n\
                     \x20           instead of starting the validator. Not a preview;\n\
                     \x20           mistaking it for one costs a second extraction.\n\
                     --no-place  do not move the extracted snapshot into the accounts\n\
                     \x20           directory (Agave will then decompress it itself)"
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

        let flush_every = env_usize("AGAVE_STATE_STORE_FLUSH_EVERY", 1_000_000).min(capacity / 2);
        let report = Loader::new().flush_every(flush_every).load(&mut store, &work);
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
            return ExitCode::FAILURE;
        }
        say("bootstrap", "hash matches the archive filename");
        if let Err(e) = std::fs::remove_file(store_path.join(IN_PROGRESS)) {
            eprintln!(
                "error: the load succeeded but the in-progress marker could not be \
                 removed ({e}); the source will keep refusing this store."
            );
            return ExitCode::FAILURE;
        }

        // ---- phase 5: hand the unpacked snapshot to Agave --------------
        // Agave would otherwise decompress the same 127 GB again. What it
        // produces is exactly what we already have, so move it into place --
        // a rename within one filesystem, not a copy.
        if !no_place {
            if let (Some(accounts), Some(snapshots)) =
                (doc.validator.accounts.as_ref(), doc.validator.snapshots.as_ref())
            {
                match place(&work, Path::new(accounts), Path::new(snapshots), archive.slot) {
                    Ok(n) => say("place", &format!("moved {n} storage files into {accounts}")),
                    Err(e) => say(
                        "place",
                        &format!("skipped ({e}); Agave will unpack the archive itself"),
                    ),
                }
            }
        }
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
    say("run", &format!("exec {}", argv[0]));
    if no_exec {
        say("run", "--no-exec given, stopping here");
        return ExitCode::SUCCESS;
    }

    let err = cmd.exec();
    eprintln!("error: could not exec {}: {err}", argv[0]);
    ExitCode::FAILURE
}

/// Move an extracted snapshot into the layout a running Agave uses.
///
/// Returns how many storage files were moved. Refuses rather than merging if
/// the accounts directory already holds storage files, because mixing two
/// snapshots' append-vecs produces a state that never existed.
fn place(work: &Path, accounts: &Path, snapshots: &Path, slot: u64) -> Result<usize, String> {
    let run = accounts.join("run");
    std::fs::create_dir_all(&run).map_err(|e| format!("cannot create {run:?}: {e}"))?;
    let existing = std::fs::read_dir(&run)
        .map_err(|e| format!("cannot read {run:?}: {e}"))?
        .flatten()
        .count();
    if existing > 0 {
        return Err(format!("{run:?} already holds {existing} files"));
    }

    let src = work.join("accounts");
    let mut moved = 0usize;
    for entry in std::fs::read_dir(&src)
        .map_err(|e| format!("cannot read {src:?}: {e}"))?
        .flatten()
    {
        let to = run.join(entry.file_name());
        if std::fs::rename(entry.path(), &to).is_ok() {
            moved += 1;
        }
    }

    // The bank manifest, without which Agave cannot rebuild a bank from this.
    let bank_src = work.join("snapshots").join(slot.to_string());
    if bank_src.is_dir() {
        let bank_dst = snapshots.join(slot.to_string());
        let _ = std::fs::create_dir_all(snapshots);
        let _ = std::fs::rename(&bank_src, &bank_dst);
    }
    for extra in ["status_cache", "version"] {
        let from = work.join("snapshots").join(extra);
        let from = if from.exists() { from } else { work.join(extra) };
        if from.exists() {
            let _ = std::fs::rename(&from, snapshots.join(extra));
        }
    }
    Ok(moved)
}

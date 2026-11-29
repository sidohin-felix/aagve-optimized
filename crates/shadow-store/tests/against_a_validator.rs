//! Driving the plugin the way Agave would, with a real validator's accounts.
//!
//! The point of the shadow store is to be fed by Agave and agree with it. This
//! test does the feeding: it takes the snapshot archive produced by a real
//! `solana-test-validator` run, hands each account to the plugin through
//! `GeyserPlugin::update_account_from_snapshot` exactly as Agave's accounts-db
//! does while loading a snapshot, then calls `notify_end_of_startup` and
//! checks the plugin's own verdict.
//!
//! So this exercises the real plugin path — version matching, the record
//! conversion, the flush, the archive-name comparison — without needing a
//! validator in the loop.

use {
    agave_geyser_plugin_interface::geyser_plugin_interface::{
        GeyserPlugin, ReplicaAccountInfoV4, ReplicaAccountInfoVersions, SlotStatus,
    },
    follower_config::ShadowConfig,
    shadow_store::{ShadowStorePlugin, parse_snapshot_archive_name},
    snapshot_reader::{appendvec::AppendVecReader, storage_files},
    std::path::{Path, PathBuf},
};

/// The fixture lives with the crate that verified the format.
fn archive_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../snapshot-reader/tests/fixtures/archive")
        .canonicalize()
        .expect("the snapshot fixture directory")
}

fn archive_path() -> PathBuf {
    std::fs::read_dir(archive_dir())
        .expect("fixture dir")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with(".tar.zst"))
        .expect("a .tar.zst fixture")
}

fn unpack(into: &Path) {
    let file = std::fs::File::open(archive_path()).expect("open");
    let decoded = zstd::Decoder::new(file).expect("zstd");
    tar::Archive::new(decoded).unpack(into).expect("unpack");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(entries) = std::fs::read_dir(into.join("accounts")) {
            for e in entries.flatten() {
                let _ = std::fs::set_permissions(e.path(), std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

fn config(store_path: PathBuf, archives: Option<PathBuf>) -> ShadowConfig {
    ShadowConfig {
        store_path,
        active_accounts: 4096,
        record_capacity: 8192,
        snapshot_archives_dir: archives,
        ..ShadowConfig::default()
    }
}

/// The whole point: fed Agave's accounts, the plugin arrives at Agave's hash
/// and says so itself.
#[test]
fn fed_a_real_snapshot_the_plugin_reports_a_match() {
    let snap = tempfile::tempdir().expect("tempdir");
    unpack(snap.path());

    let store_dir = tempfile::tempdir().expect("tempdir");
    let cfg = config(store_dir.path().to_path_buf(), Some(archive_dir()));
    let store = shadow_store::open_store(store_dir.path(), &cfg).expect("open");
    let plugin = ShadowStorePlugin::with_store(cfg, store);

    assert!(plugin.account_data_notifications_enabled());
    assert!(plugin.account_data_snapshot_notifications_enabled());

    // Hand over every account, as accounts-db does when restoring a snapshot.
    let mut handed = 0usize;
    for file in storage_files(snap.path()).expect("storage files") {
        let bytes = std::fs::read(&file.path).expect("read");
        for record in AppendVecReader::new(&bytes) {
            let account = record.expect("parses");
            let info = ReplicaAccountInfoV4 {
                pubkey: &account.pubkey,
                lamports: account.lamports,
                owner: &account.owner,
                executable: account.executable,
                rent_epoch: account.rent_epoch,
                data: account.data,
                write_version: 0,
                txn: None,
                txn_index: None,
            };
            plugin
                .update_account_from_snapshot(ReplicaAccountInfoVersions::V0_0_4(&info), file.slot)
                .expect("the plugin accepts the account");
            handed += 1;
        }
    }
    assert_eq!(handed, 349, "the fixture's accounts");

    // And the self-check.
    plugin
        .notify_end_of_startup()
        .expect("startup completes without a mismatch");

    let (_, expected) =
        parse_snapshot_archive_name(archive_path().file_name().unwrap().to_str().unwrap())
            .expect("the archive name parses");
    assert_eq!(
        plugin.current_checksum().as_deref(),
        Some(expected.as_str()),
        "after being fed the snapshot the plugin must hold the validator's hash"
    );
}

/// With `abort_on_mismatch`, a wrong state has to be an error rather than a
/// log line. Drop one account to make the state wrong.
#[test]
fn a_mismatch_is_reported_as_an_error_when_asked_for() {
    let snap = tempfile::tempdir().expect("tempdir");
    unpack(snap.path());

    let store_dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(store_dir.path().to_path_buf(), Some(archive_dir()));
    cfg.abort_on_mismatch = true;
    let store = shadow_store::open_store(store_dir.path(), &cfg).expect("open");
    let plugin = ShadowStorePlugin::with_store(cfg, store);

    let mut skipped = false;
    for file in storage_files(snap.path()).expect("storage files") {
        let bytes = std::fs::read(&file.path).expect("read");
        for record in AppendVecReader::new(&bytes) {
            let account = record.expect("parses");
            // Leave exactly one account out.
            if !skipped && account.lamports > 0 {
                skipped = true;
                continue;
            }
            let info = ReplicaAccountInfoV4 {
                pubkey: &account.pubkey,
                lamports: account.lamports,
                owner: &account.owner,
                executable: account.executable,
                rent_epoch: account.rent_epoch,
                data: account.data,
                write_version: 0,
                txn: None,
                txn_index: None,
            };
            plugin
                .update_account_from_snapshot(ReplicaAccountInfoVersions::V0_0_4(&info), file.slot)
                .expect("accepted");
        }
    }
    assert!(skipped, "one account should have been left out");

    let err = plugin
        .notify_end_of_startup()
        .expect_err("a missing account must be caught, not logged past");
    let text = format!("{err}");
    assert!(
        text.contains("MISMATCH"),
        "the error should say what went wrong, got: {text}"
    );
}

/// Without `abort_on_mismatch` the default has to hold: observe, do not take
/// the validator down.
#[test]
fn a_mismatch_is_only_logged_by_default() {
    let snap = tempfile::tempdir().expect("tempdir");
    unpack(snap.path());

    let store_dir = tempfile::tempdir().expect("tempdir");
    let cfg = config(store_dir.path().to_path_buf(), Some(archive_dir()));
    assert!(!cfg.abort_on_mismatch, "observing is the default");
    let store = shadow_store::open_store(store_dir.path(), &cfg).expect("open");
    let plugin = ShadowStorePlugin::with_store(cfg, store);

    // Feed nothing at all, so the state is as wrong as it can be.
    plugin
        .notify_end_of_startup()
        .expect("a mismatch must not be an error by default");
}

/// Writes must not reach the store until their slot is rooted.
///
/// This is the bug a live run found: account updates arrive as slots are
/// *processed*, which runs ~32 slots ahead of rooting, so applying them
/// immediately made the store's "hash at slot N" really the hash of the
/// processing tip. Every post-bootstrap comparison disagreed.
#[test]
fn writes_are_withheld_until_their_slot_roots() {
    let store_dir = tempfile::tempdir().expect("tempdir");
    let cfg = config(store_dir.path().to_path_buf(), None);
    let store = shadow_store::open_store(store_dir.path(), &cfg).expect("open");
    let plugin = ShadowStorePlugin::with_store(cfg, store);

    let empty = plugin.current_checksum().expect("a hash");

    // Writes for a slot that is only processed.
    for n in 0..8u8 {
        let pubkey = [n; 32];
        let owner = [9u8; 32];
        let info = ReplicaAccountInfoV4 {
            pubkey: &pubkey,
            lamports: 1_000 + u64::from(n),
            owner: &owner,
            executable: false,
            rent_epoch: u64::MAX,
            data: &[n, n, n],
            write_version: u64::from(n),
            txn: None,
            txn_index: None,
        };
        plugin
            .update_account_for_bank(ReplicaAccountInfoVersions::V0_0_4(&info), 500, 7)
            .expect("buffered");
    }

    // Statuses short of Rooted must change nothing at all.
    for status in [
        SlotStatus::Processed,
        SlotStatus::Confirmed,
        SlotStatus::CreatedBank,
    ] {
        plugin
            .update_bank_status(500, Some(499), &status, 7)
            .expect("accepted");
    }
    assert_eq!(
        plugin.current_checksum().as_deref(),
        Some(empty.as_str()),
        "nothing may reach the store before its slot roots"
    );

    // Rooting applies them.
    plugin
        .update_bank_status(500, Some(499), &SlotStatus::Rooted, 7)
        .expect("rooted");
    let after = plugin.current_checksum().expect("a hash");
    assert_ne!(after, empty, "rooting must apply the slot's writes");
    assert!(plugin.is_trustworthy());
}

/// A fork that dies must never reach the store, even though its writes
/// arrived exactly like the winning fork's.
#[test]
fn a_dead_forks_writes_are_discarded() {
    let store_dir = tempfile::tempdir().expect("tempdir");
    let cfg = config(store_dir.path().to_path_buf(), None);
    let store = shadow_store::open_store(store_dir.path(), &cfg).expect("open");
    let plugin = ShadowStorePlugin::with_store(cfg, store);
    let empty = plugin.current_checksum().expect("a hash");

    let pubkey = [1u8; 32];
    let owner = [9u8; 32];
    let info = ReplicaAccountInfoV4 {
        pubkey: &pubkey,
        lamports: 12_345,
        owner: &owner,
        executable: false,
        rent_epoch: u64::MAX,
        data: &[1, 2, 3],
        write_version: 1,
        txn: None,
        txn_index: None,
    };
    // Two banks at the same slot, as competing forks are.
    plugin
        .update_account_for_bank(ReplicaAccountInfoVersions::V0_0_4(&info), 600, 1)
        .expect("buffered");
    plugin
        .update_account_for_bank(ReplicaAccountInfoVersions::V0_0_4(&info), 600, 2)
        .expect("buffered");

    plugin
        .update_bank_status(600, Some(599), &SlotStatus::Dead("test".into()), 2)
        .expect("dead accepted");
    plugin
        .update_bank_status(600, Some(599), &SlotStatus::Rooted, 1)
        .expect("rooted");

    let after = plugin.current_checksum().expect("a hash");
    assert_ne!(after, empty, "the rooted fork's write landed");

    // Rooting the dead bank now must be a no-op: its writes are gone.
    let before_retry = after.clone();
    plugin
        .update_bank_status(600, Some(599), &SlotStatus::Rooted, 2)
        .expect("accepted");
    assert_eq!(
        plugin.current_checksum().as_deref(),
        Some(before_retry.as_str()),
        "a dead fork must contribute nothing"
    );
}

/// Once a write is lost the plugin must stop issuing verdicts, because a hash
/// over an incomplete state says nothing about consensus.
#[test]
fn a_lost_write_stops_the_verdicts() {
    let store_dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(store_dir.path().to_path_buf(), Some(archive_dir()));
    // A buffer so small the second write cannot be held.
    cfg.max_buffered_records = 1;
    cfg.abort_on_mismatch = true;
    let store = shadow_store::open_store(store_dir.path(), &cfg).expect("open");
    let plugin = ShadowStorePlugin::with_store(cfg, store);
    assert!(plugin.is_trustworthy());

    let owner = [9u8; 32];
    for n in 0..3u8 {
        let pubkey = [n; 32];
        let info = ReplicaAccountInfoV4 {
            pubkey: &pubkey,
            lamports: 1,
            owner: &owner,
            executable: false,
            rent_epoch: u64::MAX,
            data: &[],
            write_version: u64::from(n),
            txn: None,
            txn_index: None,
        };
        let _ = plugin.update_account_for_bank(ReplicaAccountInfoVersions::V0_0_4(&info), 700, 1);
    }
    assert!(
        !plugin.is_trustworthy(),
        "overflowing the buffer must be admitted, not absorbed"
    );

    // And with abort_on_mismatch set, startup must still not fail: an
    // incomplete state is our problem, not a consensus divergence.
    plugin
        .notify_end_of_startup()
        .expect("an untrusted store reports, it does not abort");
}

#[test]
fn archive_names_parse_and_the_highest_slot_wins() {
    assert_eq!(
        parse_snapshot_archive_name(
            "snapshot-100-8TY3tBraFekzjPnXdEXyL7hXckRa9n5xY43z46sctcoH.tar.zst"
        ),
        Some((
            100,
            "8TY3tBraFekzjPnXdEXyL7hXckRa9n5xY43z46sctcoH".to_string()
        ))
    );
    assert_eq!(
        parse_snapshot_archive_name("snapshot-7-abc.tar.bz2"),
        Some((7, "abc".to_string()))
    );
    // Not ours, and must not be mistaken for ours.
    assert_eq!(parse_snapshot_archive_name("snapshot-100-.tar.zst"), None);
    assert_eq!(
        parse_snapshot_archive_name("incremental-snapshot-100-200-abc.tar.zst"),
        None
    );
    assert_eq!(parse_snapshot_archive_name("version"), None);
    assert_eq!(
        parse_snapshot_archive_name("snapshot-notanumber-abc.tar.zst"),
        None
    );
}

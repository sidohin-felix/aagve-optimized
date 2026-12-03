//! The read-path check, including the case that makes it non-trivial.

use {
    colored_index::{AccountRecord, Pubkey},
    follower_config::ShadowConfig,
    shadow_store::{LoadedAccount, Pending, ReadVerdict, ReadVerifier},
    state_store::StateStore,
};

fn key(n: u8) -> Pubkey {
    [n; 32]
}

fn open(dir: &std::path::Path) -> StateStore {
    shadow_store::open_store(
        dir,
        &ShadowConfig {
            store_path: dir.to_path_buf(),
            active_accounts: 1024,
            record_capacity: 4096,
            ..ShadowConfig::default()
        },
    )
    .expect("open")
}

fn record(n: u8, lamports: u64, data: &[u8]) -> AccountRecord {
    AccountRecord {
        pre_image: colored_index::PreImage::Unknown,
        slot: 0,
        key: key(n),
        lamports,
        owner: [7u8; 32],
        executable: false,
        rent_epoch: u64::MAX,
        data: std::sync::Arc::new(data.to_vec()),
    }
}

fn loaded<'a>(lamports: u64, owner: &'a [u8], data: &'a [u8]) -> LoadedAccount<'a> {
    LoadedAccount {
        lamports,
        owner,
        executable: false,
        data,
    }
}

#[test]
fn matching_answers_agree_and_absence_counts_as_agreement() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open(dir.path());
    store.put(record(1, 500, &[1, 2, 3])).expect("put");
    store.flush(1).expect("flush");

    let pending = Pending::new();
    let v = ReadVerifier::new();
    let owner = [7u8; 32];

    assert_eq!(
        v.observe(
            &store,
            &pending,
            &key(1),
            Some(loaded(500, &owner, &[1, 2, 3]))
        ),
        ReadVerdict::Agree
    );
    // An account neither side has is an answer both agree on.
    assert_eq!(
        v.observe(&store, &pending, &key(9), None),
        ReadVerdict::Agree
    );
    let s = v.stats();
    assert_eq!((s.agree, s.stale, s.diverged), (2, 0, 0));
}

/// The case that would otherwise drown the signal: our value is behind
/// because the write has not rooted. Expected, and must not be called a
/// divergence.
#[test]
fn a_value_behind_a_pending_write_is_stale_not_diverged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open(dir.path());
    store.put(record(1, 500, &[1])).expect("put");
    store.flush(1).expect("flush");

    let mut pending = Pending::new();
    // A newer write for the same account, waiting for its slot to root.
    pending
        .buffer(42, 1, record(1, 9_999, &[2]), 100)
        .expect("buffered");

    let v = ReadVerifier::new();
    let owner = [7u8; 32];
    // The validator answers from the processing tip, so it already sees 9_999.
    assert_eq!(
        v.observe(&store, &pending, &key(1), Some(loaded(9_999, &owner, &[2]))),
        ReadVerdict::Stale
    );
    let s = v.stats();
    assert_eq!((s.agree, s.stale, s.diverged), (0, 1, 0));

    // Once the write lands, the same comparison must agree.
    let batch = pending.take(42, 1).expect("rooted");
    for r in batch {
        store.put(r).expect("put");
    }
    store.flush(42).expect("flush");
    assert_eq!(
        v.observe(&store, &pending, &key(1), Some(loaded(9_999, &owner, &[2]))),
        ReadVerdict::Agree
    );
}

/// A difference with nothing pending is the only thing that means a bug.
#[test]
fn an_unexplained_difference_is_a_divergence_and_says_what_differed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open(dir.path());
    store.put(record(1, 500, &[1, 2, 3])).expect("put");
    store.put(record(2, 100, &[])).expect("put");
    store.flush(1).expect("flush");

    let pending = Pending::new();
    let v = ReadVerifier::new();
    let owner = [7u8; 32];
    let other_owner = [8u8; 32];

    // Wrong lamports.
    assert_eq!(
        v.observe(
            &store,
            &pending,
            &key(1),
            Some(loaded(501, &owner, &[1, 2, 3]))
        ),
        ReadVerdict::Diverged
    );
    // Wrong owner.
    assert_eq!(
        v.observe(
            &store,
            &pending,
            &key(1),
            Some(loaded(500, &other_owner, &[1, 2, 3]))
        ),
        ReadVerdict::Diverged
    );
    // Wrong data.
    assert_eq!(
        v.observe(
            &store,
            &pending,
            &key(1),
            Some(loaded(500, &owner, &[1, 2]))
        ),
        ReadVerdict::Diverged
    );
    // We have an account they do not.
    assert_eq!(
        v.observe(&store, &pending, &key(2), None),
        ReadVerdict::Diverged
    );
    // They have one we do not.
    assert_eq!(
        v.observe(&store, &pending, &key(7), Some(loaded(1, &owner, &[]))),
        ReadVerdict::Diverged
    );

    let s = v.stats();
    assert_eq!((s.agree, s.stale, s.diverged), (0, 0, 5));

    let examples = v.examples();
    assert_eq!(examples.len(), 5, "each divergence is described");
    assert!(
        examples.iter().any(|e| e.contains("lamports 500 vs 501")),
        "the report must name the field: {examples:?}"
    );
    assert!(examples.iter().any(|e| e.contains("owner ")));
    assert!(examples.iter().any(|e| e.contains("data 3 B vs 2 B")));
    assert!(examples.iter().any(|e| e.contains("they have no account")));
    assert!(examples.iter().any(|e| e.contains("we have no account")));
    assert!(v.line().contains("diverged=5"));
}

/// A zero-lamport account is absent on both sides, which has to agree rather
/// than look like one side inventing an account.
#[test]
fn a_closed_account_is_absent_on_both_sides() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open(dir.path());
    store.put(record(1, 500, &[1])).expect("put");
    store.flush(1).expect("flush");
    store.put(record(1, 0, &[])).expect("close");
    store.flush(2).expect("flush");

    let pending = Pending::new();
    let v = ReadVerifier::new();
    // AccountsDb::load filters zero-lamport accounts, so it answers None too.
    assert_eq!(
        v.observe(&store, &pending, &key(1), None),
        ReadVerdict::Agree
    );
    assert_eq!(v.stats().diverged, 0);
}

// ---------------------------------------------------------------------------
// Bounded RAM
// ---------------------------------------------------------------------------

/// A run that writes far more distinct accounts than the RAM tier can hold
/// must stay bounded and stay correct, rather than ending as UNTRUSTED.
///
/// Before eviction was wired in, the tier held every distinct account ever
/// written, so this test would have exhausted `record_capacity` and the
/// plugin would have declared itself untrustworthy. That is the failure it
/// exists to prevent.
#[test]
fn a_long_run_stays_within_the_ram_tier() {
    use agave_geyser_plugin_interface::geyser_plugin_interface::{
        GeyserPlugin, ReplicaAccountInfoV4, ReplicaAccountInfoVersions, SlotStatus,
    };
    use shadow_store::ShadowStorePlugin;

    let store_dir = tempfile::tempdir().expect("tempdir");
    // Deliberately tiny, so a few thousand accounts overrun it many times.
    let cfg = ShadowConfig {
        store_path: store_dir.path().to_path_buf(),
        active_accounts: 2_048,
        record_capacity: 4_096,
        ..ShadowConfig::default()
    };
    let capacity = cfg.active_accounts;
    let store = shadow_store::open_store(store_dir.path(), &cfg).expect("open");
    let plugin = ShadowStorePlugin::with_store(cfg, store);

    let owner = [7u8; 32];
    let mut written = 0u64;
    for slot in 1..=120u64 {
        for i in 0..200u64 {
            let n = slot * 1_000 + i;
            let mut pubkey = [0u8; 32];
            pubkey[..8].copy_from_slice(&n.to_le_bytes());
            let data = [(n & 0xff) as u8; 48];
            let info = ReplicaAccountInfoV4 {
                pubkey: &pubkey,
                lamports: 1_000 + n,
                owner: &owner,
                executable: false,
                rent_epoch: u64::MAX,
                data: &data,
                write_version: n,
                txn: None,
                txn_index: None,
            };
            plugin
                .update_account_for_bank(ReplicaAccountInfoVersions::V0_0_4(&info), slot, 1)
                .expect("buffered");
            written += 1;
        }
        plugin
            .update_bank_status(slot, Some(slot - 1), &SlotStatus::Rooted, 1)
            .expect("rooted");

        let (resident, _slab) = plugin.residency().expect("a store");
        assert!(
            resident <= capacity,
            "slot {slot}: {resident} resident exceeds the {capacity} the index              was sized for"
        );
    }

    assert_eq!(written, 24_000, "far more than the tier holds");
    assert!(
        plugin.is_trustworthy(),
        "a long run must not end as untrustworthy"
    );
    assert!(
        plugin.evicted() > 0,
        "eviction must actually have happened, or this proves nothing"
    );

    let (resident, slab) = plugin.residency().expect("a store");
    assert!(
        resident <= capacity,
        "{resident} resident after the run, above the {capacity} the index was          sized for (slab holds {slab})"
    );

    // The index had to grow to keep inserts working; record by how much,
    // because that is the cost of the clustering problem documented in
    // docs/shadow-store.md.
    let grown = plugin.index_grown();
    let final_index = plugin.index_report().expect("a store");

    // MDBX holds an exclusive lock, so the plugin's store must be closed
    // before anything reopens the same path.
    drop(plugin);

    // And the state is still right: every account is readable from MDBX and
    // the incrementally maintained hash still matches a full rescan.
    let store = shadow_store::open_store(
        store_dir.path(),
        &ShadowConfig {
            store_path: store_dir.path().to_path_buf(),
            active_accounts: 2_048,
            record_capacity: 4_096,
            ..ShadowConfig::default()
        },
    )
    .expect("reopen");
    assert_eq!(
        *store.lt_hash(),
        store.recompute_lt_hash().expect("rescan"),
        "eviction must not disturb the hash"
    );
    // A spot check that an evicted account is still served from disk.
    let mut pubkey = [0u8; 32];
    pubkey[..8].copy_from_slice(&1_000u64.to_le_bytes());
    let found = store.get_uncached(&pubkey).expect("read").expect("present");
    assert_eq!(found.lamports, 1_000 + 1_000);

    // Not an assertion about what is acceptable -- a record of what happened.
    // The index ending far larger than its live set is the open question, not
    // a design target.
    eprintln!(
        "index grew {grown} times to {} slots for {} live ({:.1}% occupancy)",
        final_index.slots,
        final_index.live,
        final_index.occupancy * 100.0
    );
}

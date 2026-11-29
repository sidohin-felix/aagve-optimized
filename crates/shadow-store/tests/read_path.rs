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
        key: key(n),
        lamports,
        owner: [7u8; 32],
        executable: false,
        rent_epoch: u64::MAX,
        data: data.to_vec().into_boxed_slice(),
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

//! The precondition the config-level guards cannot see.
//!
//! Serving or being authoritative from a store that was never bootstrapped is
//! never valid, and asking for it in the environment is exactly how it would
//! otherwise happen. These tests exercise the real constructor against a real
//! (empty) MDBX store.

use {
    agave_state_store_source::{Config, StateStoreSource},
    solana_accounts_db::shadow_account_source::ShadowAccountSource,
};

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("sss-guard-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn config(path: std::path::PathBuf, serve: bool, authoritative: bool) -> Config {
    Config {
        path,
        active_accounts: 4096,
        record_capacity: 8192,
        serve,
        authoritative,
        accept_no_program_scans: true,
        report_every: 0,
    }
}

#[test]
fn an_empty_store_refuses_to_be_authoritative_even_when_asked() {
    let dir = tmpdir("auth");
    let source = StateStoreSource::open(&config(dir.clone(), true, true)).expect("opens");
    assert!(
        !source.is_authoritative(),
        "a store with no checkpoint must not be the durable tier: \
         generate_index_from would answer with an identity hash and zero \
         capitalization, i.e. a node with no state"
    );
    assert!(
        !source.is_serving(),
        "nor may it serve reads, which would answer every one from an empty table"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_store_refuses_to_serve_even_when_asked() {
    let dir = tmpdir("serve");
    let source = StateStoreSource::open(&config(dir.clone(), true, false)).expect("opens");
    assert!(!source.is_serving());
    assert!(!source.is_authoritative());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn observing_is_still_allowed_because_that_is_how_it_gets_populated() {
    let dir = tmpdir("observe");
    let source = StateStoreSource::open(&config(dir.clone(), false, false)).expect("opens");
    assert!(!source.is_serving());
    assert!(!source.is_authoritative());
    // The write path is what fills it, and that is not gated on the checkpoint.
    source.store(1, &solana_pubkey::Pubkey::new_unique(), 42, &solana_pubkey::Pubkey::default(), false, &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The control. A guard that refused unconditionally would make authoritative
/// mode unreachable and would pass every test above, so this is the one that
/// proves the check discriminates.
#[test]
fn a_bootstrapped_store_is_accepted() {
    let dir = tmpdir("bootstrapped");

    // Give it a checkpoint the way snapshot-reader does: bulk_load persists
    // the slot it was loaded at.
    {
        let mut store = state_store::StateStore::open(
            &dir,
            state_store::StoreConfig {
                active_accounts: 4096,
                record_capacity: 8192,
                ..Default::default()
            },
        )
        .expect("opens");
        store
            .bulk_load(100, [colored_index::AccountRecord::empty([1u8; 32], 5)])
            .expect("bulk load");
        assert!(store.checkpoint().unwrap().is_some(), "now it has one");
    }

    let source = StateStoreSource::open(&config(dir.clone(), true, true)).expect("reopens");
    assert!(
        source.is_authoritative(),
        "a bootstrapped store asked to be authoritative must be allowed to be"
    );
    assert!(source.is_serving());
    let _ = std::fs::remove_dir_all(&dir);
}

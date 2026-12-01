//! Known-answer tests against Agave's own vectors.
//!
//! The byte layout fed into BLAKE3 is the one thing here that can be wrong
//! without anything failing locally: a follower with a subtly different input
//! would compute a self-consistent hash that disagrees with the cluster's, and
//! would only find out by diverging. So the layout is pinned against Agave's
//! own test fixtures rather than against this repo's reading of its source.

use accounts_lt_hash::{Delta, LtHash, account_lt_hash, decode, encode, record_lt_hash};
use colored_index::{AccountRecord, Pubkey};

/// Sequential bytes, exactly as Agave's `test_hash_stored_account` builds them.
fn bytes_from(start: u8) -> Pubkey {
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = start + i as u8;
    }
    k
}

/// Agave `accounts-db/src/accounts_db/tests/impl.rs::test_hash_stored_account`.
///
/// The fixture is deliberately adversarial: every field is a distinct run of
/// sequential bytes, so getting the order or the inclusion of a field wrong
/// changes the answer. `rent_epoch` is set to `0x4142434445464748` and is
/// *not* part of the hash -- if this test passes, we are not hashing it.
#[test]
fn the_account_hash_matches_agaves_known_answer() {
    let pubkey = bytes_from(0x19);
    let owner = bytes_from(0x49);
    let lamports = 0x39_3a_3b_3c_3d_3e_3f_40u64;
    let data = [0x69u8, 0x6a, 0x6b];
    let executable = false;

    // Agave asserts on the 32-byte checksum of the account's lt hash.
    let expected: [u8; 32] = [
        160, 29, 105, 138, 56, 166, 40, 55, 224, 231, 29, 208, 68, 46, 190, 89, 141, 20, 65, 86,
        115, 14, 182, 125, 174, 181, 165, 0, 72, 175, 105, 177,
    ];

    let hash = account_lt_hash(&pubkey, lamports, &data, executable, &owner);
    assert_eq!(
        hash.checksum().0,
        expected,
        "the hash input layout does not match Agave's"
    );

    // And through the record path the store actually uses.
    let record = AccountRecord {
        slot: 0,
        key: pubkey,
        lamports,
        owner,
        executable,
        // The value Agave's fixture uses, present precisely to prove it is
        // not hashed.
        rent_epoch: 0x41_42_43_44_45_46_47_48,
        data: std::sync::Arc::new(data.to_vec()),
    };
    assert_eq!(record_lt_hash(&record).checksum().0, expected);
}

/// If `rent_epoch` were hashed, this would change the answer. It must not.
#[test]
fn rent_epoch_is_not_part_of_the_hash() {
    let base = AccountRecord {
        slot: 0,
        key: bytes_from(0x19),
        lamports: 42,
        owner: bytes_from(0x49),
        executable: false,
        rent_epoch: 0,
        data: std::sync::Arc::new(vec![1, 2, 3]),
    };
    let other = AccountRecord {
        rent_epoch: u64::MAX,
        data: base.data.clone(),
        ..base.clone()
    };
    assert_eq!(record_lt_hash(&base), record_lt_hash(&other));
}

/// Each hashed field must actually affect the hash, or a divergence could hide.
#[test]
fn every_hashed_field_changes_the_hash() {
    let base = AccountRecord {
        slot: 0,
        key: bytes_from(0x19),
        lamports: 42,
        owner: bytes_from(0x49),
        executable: false,
        rent_epoch: u64::MAX,
        data: std::sync::Arc::new(vec![1, 2, 3]),
    };
    let h = record_lt_hash(&base);

    let mut key_changed = base.clone();
    key_changed.key[31] ^= 1;
    assert_ne!(record_lt_hash(&key_changed), h, "pubkey");

    let mut lamports_changed = base.clone();
    lamports_changed.lamports += 1;
    assert_ne!(record_lt_hash(&lamports_changed), h, "lamports");

    let mut owner_changed = base.clone();
    owner_changed.owner[0] ^= 1;
    assert_ne!(record_lt_hash(&owner_changed), h, "owner");

    let mut exec_changed = base.clone();
    exec_changed.executable = true;
    assert_ne!(record_lt_hash(&exec_changed), h, "executable");

    let mut data_changed = base.clone();
    data_changed.data = std::sync::Arc::new(vec![1, 2, 4]);
    assert_ne!(record_lt_hash(&data_changed), h, "data");
}

#[test]
fn a_zero_lamport_account_hashes_to_the_identity() {
    // Not "a hash of an empty account" -- the identity itself, so that a dead
    // account contributes nothing and deletion is just mixing the old hash out.
    let dead = AccountRecord {
        slot: 0,
        key: bytes_from(0x19),
        lamports: 0,
        owner: bytes_from(0x49),
        executable: false,
        rent_epoch: u64::MAX,
        data: std::sync::Arc::new(vec![9, 9, 9]),
    };
    assert_eq!(record_lt_hash(&dead), LtHash::identity());

    // Even with different contents, since the contents are never hashed.
    let dead2 = AccountRecord {
        data: std::sync::Arc::new(vec![]),
        key: bytes_from(0x01),
        ..dead.clone()
    };
    assert_eq!(record_lt_hash(&dead2), LtHash::identity());
}

/// The property the whole design rests on: order does not matter, and mixing
/// out undoes mixing in.
#[test]
fn the_total_is_order_independent_and_invertible() {
    let records: Vec<AccountRecord> = (0..200u64)
        .map(|i| AccountRecord {
            slot: i,
            key: {
                let mut k = [0u8; 32];
                k[..8].copy_from_slice(&i.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes());
                k[31] = i as u8;
                k
            },
            lamports: 1_000 + i,
            owner: bytes_from(0x49),
            executable: i % 7 == 0,
            rent_epoch: u64::MAX,
            data: std::sync::Arc::new(vec![i as u8; (i % 13) as usize]),
        })
        .collect();

    let mut forward = LtHash::identity();
    for r in &records {
        forward.mix_in(&record_lt_hash(r));
    }

    let mut backward = LtHash::identity();
    for r in records.iter().rev() {
        backward.mix_in(&record_lt_hash(r));
    }

    assert_eq!(forward, backward, "insertion order must not matter");

    // Remove them all again; the state is empty, so the hash must be identity.
    for r in &records {
        forward.mix_out(&record_lt_hash(r));
    }
    assert_eq!(
        forward,
        LtHash::identity(),
        "emptying the state must return the identity"
    );
}

#[test]
fn a_delta_that_replaces_an_account_equals_removing_then_adding() {
    let key = bytes_from(0x19);
    let before = account_lt_hash(&key, 100, &[1], false, &bytes_from(0x49));
    let after = account_lt_hash(&key, 200, &[1, 2], false, &bytes_from(0x49));

    // Start from a state holding the old value, then apply the change.
    let mut with_delta = LtHash::identity();
    with_delta.mix_in(&before);
    let mut delta = Delta::new();
    delta.change(&before, &after);
    assert_eq!(delta.changes(), 1);
    delta.apply_to(&mut with_delta);

    // Versus a state built directly from the new value.
    let mut direct = LtHash::identity();
    direct.mix_in(&after);

    assert_eq!(with_delta, direct);
}

#[test]
fn a_delta_batches_many_changes_into_one_pair() {
    let keys: Vec<Pubkey> = (0u8..50).map(bytes_from).collect();
    let olds: Vec<LtHash> = keys
        .iter()
        .map(|k| account_lt_hash(k, 10, &[1], false, &bytes_from(0x49)))
        .collect();
    let news: Vec<LtHash> = keys
        .iter()
        .map(|k| account_lt_hash(k, 20, &[2], false, &bytes_from(0x49)))
        .collect();

    let mut batched = LtHash::identity();
    for o in &olds {
        batched.mix_in(o);
    }
    let mut one_at_a_time = batched.clone();

    let mut delta = Delta::new();
    for (o, n) in olds.iter().zip(&news) {
        delta.change(o, n);
    }
    delta.apply_to(&mut batched);

    for (o, n) in olds.iter().zip(&news) {
        one_at_a_time.mix_out(o);
        one_at_a_time.mix_in(n);
    }

    assert_eq!(
        batched, one_at_a_time,
        "batching must not change the result"
    );
    assert_eq!(delta.changes(), 50);
}

#[test]
fn an_unchanged_account_costs_nothing() {
    let key = bytes_from(0x19);
    let h = account_lt_hash(&key, 100, &[1], false, &bytes_from(0x49));
    let mut delta = Delta::new();
    delta.change(&h, &h);
    assert!(delta.is_empty(), "an identical old and new is not a change");

    let mut total = LtHash::identity();
    total.mix_in(&h);
    let before = total.clone();
    delta.apply_to(&mut total);
    assert_eq!(total, before);
}

#[test]
fn a_hash_round_trips_through_the_checkpoint_encoding() {
    let key = bytes_from(0x19);
    let hash = account_lt_hash(&key, 123_456, &[7; 40], true, &bytes_from(0x49));
    let bytes = encode(&hash);
    assert_eq!(bytes.len(), accounts_lt_hash::SERIALISED_LEN);
    assert_eq!(decode(&bytes).expect("round trip"), hash);

    assert_eq!(encode(&LtHash::identity()), vec![0u8; 2048]);
    assert!(
        decode(&[0u8; 100]).is_err(),
        "a short buffer must be refused"
    );
}

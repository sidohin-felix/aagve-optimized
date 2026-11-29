//! Writes an AppendVec with Agave's own writer, and prints what it put in it.
//!
//! Fixture generator for an independent reader: Agave produces the bytes, the
//! reader must reproduce the accounts. Each line carries that account's own
//! lattice-hash checksum, which covers lamports, data, executable, owner and
//! pubkey together -- so one comparison validates every hashed field at once.
//! `rent_epoch` is printed separately because Agave does not hash it.
//!
//!   cargo run --release -p solana-accounts-db --example gen_appendvec \
//!       --features dev-context-only-utils,agave-unstable-api -- <out-dir> <slot>

use {
    solana_account::{AccountSharedData, ReadableAccount, WritableAccount},
    solana_accounts_db::{accounts_db::AccountsDb, append_vec::AppendVec},
    solana_pubkey::Pubkey,
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Deterministic key so the fixture is reproducible.
fn key(tag: u8) -> Pubkey {
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = tag.wrapping_add(i as u8).wrapping_mul(3).wrapping_add(7);
    }
    Pubkey::new_from_array(k)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out_dir = args.next().expect("usage: <out-dir> <slot>");
    let slot: u64 = args.next().expect("slot").parse().expect("slot is a u64");
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    // The cases that break a hand-written reader: data lengths that make the
    // 136-byte record unaligned, an empty account, a large one, executable
    // set, both extremes of rent_epoch, and a zero-lamport account -- which
    // Agave writes as a *default* account, not as the account handed to it.
    let specs: Vec<(u8, u64, usize, bool, u64, u8)> = vec![
        // (tag, lamports, data_len, executable, rent_epoch, data fill)
        (1, 1, 0, false, u64::MAX, 0x00),
        (2, 2, 1, false, u64::MAX, 0xff),
        (3, 3, 7, false, 0, 0xa5),
        (4, 4, 8, false, 1, 0x5a),
        (5, 5, 9, false, u64::MAX, 0x11),
        (6, 1_000_000_000, 165, false, u64::MAX, 0x7e),
        (7, 42, 10_240, false, u64::MAX, 0x3c),
        (8, 5_000, 36, true, u64::MAX, 0x99),
        (9, u64::MAX, 128, false, 12_345, 0x01),
        // Zero lamports: Agave stores a default account in its place.
        (10, 0, 64, false, u64::MAX, 0xde),
    ];

    let accounts: Vec<(Pubkey, AccountSharedData)> = specs
        .iter()
        .map(|&(tag, lamports, data_len, executable, rent_epoch, fill)| {
            let mut account = AccountSharedData::new_with_data(
                lamports,
                vec![fill; data_len],
                &key(tag.wrapping_add(100)),
            );
            account.set_executable(executable);
            #[allow(deprecated)]
            account.set_rent_epoch(rent_epoch);
            (key(tag), account)
        })
        .collect();

    let refs: Vec<(&Pubkey, &AccountSharedData)> =
        accounts.iter().map(|(k, a)| (k, a)).collect();

    // AppendVec removes its own file when dropped, so write to a scratch path
    // and copy the written bytes out while it is still alive.
    let scratch = std::path::Path::new(&out_dir).join(format!("scratch-{slot}.1"));
    let path = std::path::Path::new(&out_dir).join(format!("{slot}.1"));
    let _ = std::fs::remove_file(&scratch);
    let _ = std::fs::remove_file(&path);
    // Generous size; the written length is what matters.
    let av = AppendVec::new(&scratch, 4 * 1024 * 1024);
    let info = av
        .append_accounts(&(slot, refs.as_slice()))
        .expect("every account fits");
    av.flush().expect("flush");

    assert_eq!(
        info.offsets.len(),
        accounts.len(),
        "all {} accounts must be written",
        accounts.len()
    );

    // Copy out exactly the written bytes. The file on disk is 4 MiB with a
    // zero tail; a real loader learns the written length from the bank's
    // storage manifest, so the fixture carries only that much.
    let written = av.len();
    let all = std::fs::read(&scratch).expect("read back");
    std::fs::write(&path, &all[..written]).expect("write fixture");

    // What the reader must reproduce. Printed in written order.
    println!("# appendvec fixture written by agave {}", env!("CARGO_PKG_VERSION"));
    println!("# file={} slot={} written_len={}", path.display(), slot, av.len());
    println!("# pubkey lamports owner executable rent_epoch data_len lt_hash_checksum");
    for (pubkey, account) in &accounts {
        // A zero-lamport account is NOT stored as handed over: Agave's
        // `account_default_if_zero_lamport` substitutes a default account,
        // keeping only the pubkey. So its owner, data and rent_epoch are gone
        // from the file, and the manifest must say so or the reader would be
        // checked against something that was never written.
        let stored: AccountSharedData = if account.lamports() == 0 {
            AccountSharedData::default()
        } else {
            account.clone()
        };
        let account = &stored;
        let lt = AccountsDb::lt_hash_account(account, pubkey);
        println!(
            "{} {} {} {} {} {} {}",
            hex(pubkey.as_ref()),
            account.lamports(),
            hex(account.owner().as_ref()),
            u8::from(account.executable()),
            account.rent_epoch(),
            account.data().len(),
            hex(&lt.0.checksum().0),
        );
    }
    println!("# written_len={written}");
    let _ = std::fs::remove_file(&scratch);
}

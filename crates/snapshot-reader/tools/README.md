# Fixture generation

`gen_appendvec.rs` is not part of this crate's build. It is an **Agave**
example — it uses `AppendVec::append_accounts`, Agave's own writer — and it is
kept here so the fixture in `../tests/fixtures/` can be regenerated rather than
trusted.

That is the whole point of the fixture: Agave produces the bytes, this crate's
reader has to reproduce the accounts from them. A fixture whose generator was
lost would still pass the tests while proving nothing, because it could have
been written by the reader it is meant to check.

To regenerate, copy it into an Agave checkout and run it there:

```bash
cp gen_appendvec.rs <agave>/accounts-db/examples/
cd <agave> && cargo run --release -p solana-accounts-db --example gen_appendvec \
    --features dev-context-only-utils,agave-unstable-api -- /tmp/fixture 777
```

Two traps it already encodes:

* `AppendVec` **deletes its backing file on drop**, so the bytes have to be
  copied out while it is still alive.
* The manifest describes the account **as stored**, not as offered. A
  zero-lamport account is stored as a default account, so its manifest line is
  the default's fields — an earlier version recorded the input and made the
  reader look wrong.

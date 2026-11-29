# Vendored crates

## `mdbx-sys`

A copy of `mdbx-sys 14.4.0` with **one line changed**: its build-dependency on
`bindgen` asks for `0.72` instead of `0.73`.

### Why

Linking this project's crates into a forked Agave broke the **RocksDB** build.
RocksDB is Agave's blockstore — it holds the ledger and has nothing to do with
the accounts store — but every `agave-validator` links it, so it is always in
the graph.

`librocksdb-sys` uses `bindgen 0.72`; `mdbx-sys` asks for `0.73`. Two bindgen
versions in one graph depend on a single `clang-sys`, whose features Cargo
unions, and the build script then panics:

```text
a `libclang` shared library is not loaded on this thread
```

Asking for the same bindgen as RocksDB leaves one in the graph and the
collision disappears. Every bindgen API `mdbx-sys`'s `build.rs` uses —
`Formatter`, `allowlist_*`, `size_t_is_usize`, `prepend_enum_name`,
`parse_callbacks` — exists in 0.72.

### What was ruled out first

- A missing `libclang`: present, and `LIBCLANG_PATH` changes nothing.
- A parallel-build race: `-j1` on that crate alone fails identically.
- An old `clang-sys`: moving the lock from 1.2.2 to 1.9.1 changes only the
  line number in the panic.
- Feature flags on either side: both bindgens already request
  `clang-sys/runtime`, so there is nothing to turn off.

A fresh build with this project's crates removed succeeds, which is what
established that the cause is ours rather than the environment's.

### Keeping it honest

The vendored tree is otherwise byte-for-byte upstream, including
`libmdbx/LICENSE`. `git diff` against a fresh `cargo package` extract of
`mdbx-sys 14.4.0` should show only the `Cargo.toml` stanza above.

This should go away: either `mdbx-sys` moves to a bindgen that agrees with
RocksDB's, or the MDBX bindings get pre-generated so no bindgen is needed at
build time at all.

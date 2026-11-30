# The snapshot whose bank-hash lineage disagreed with the cluster

Downloaded 2026-11-30 from peer `84.32.186.102`. The node bootstrapped from it
successfully -- the store's lattice hash matched the archive's own checksum --
and then panicked on slot **475587730**, the first slot it replayed:

```
The cluster bank hash is 81UH44vzNWx4iMJc1D3YSmWAHGQyPC5Z4ftYBWDJEkHJ
however we computed      AX5yuLgG5mh8QVdeeU3qAmhS4TAXqmekkgxVZybnPSPW
```

Slot 475587730 executed **identically to the cluster**: all 339 lamport
changes present and equal, all 268 token-balance changes present and equal,
the same 88 transactions failing. Its lattice hash was reproduced exactly from
the store's own records. Its blockhash and signature count matched the cluster.
So did slot 475587729's. The only remaining input to the bank hash is
475587729's `parent_hash` -- slot 475587728's bank hash -- which comes from
this archive's manifest, is verified by nothing, and is exposed by no RPC.

Bank hashes chain, so nothing built on this archive can ever match the
cluster. See `docs/bank-hash-divergence-475587730.md` in the repository for
the full method.

## Files

| File | What it is |
| --- | --- |
| `snapshot-475587729-Dmnaozuk...tar.zst` | The archive itself, 119 GB. Kept because it is the only way to confirm the diagnosis directly: loading it under *stock* Agave (`agave-ledger-tool bank-hash --halt-at-slot 475587729`) would say whether our fork's load is faithful to the manifest. That costs a 25 GB index build and about 40 minutes, and was not spent. |
| `475587730-AX5yuLgG...json` | Agave's own `bank_hash_details` for the diverging slot: all four hash inputs and every one of the 897 accounts written, with data. |
| `slot-475587730-poststate.txt` | The same post-state, base64 decoded, as `lt-hash-check` consumes it. |
| `the-mismatch.txt` | The `bank frozen: 475587729` line and the panic, together. |
| `validator.log.bad-lineage-run` | The run's log. |

## The one thing this does not establish

The diagnosis is by elimination, not observation. The cluster's bank hash for
475587729 could not be read: no RPC serves one, the blockstore held no
certificate for that slot, and `ledger/events` was empty. If it is ever worth
closing that gap, the archive above is what closes it.

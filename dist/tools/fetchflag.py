#!/usr/bin/env python3
"""Set validator.no_snapshot_fetch in the follower config. Argument: on|off.

`on` means fetching enabled (no_snapshot_fetch = False), for the fetch phase.
`off` restores no_snapshot_fetch = True, which DEPLOY.md trap 3 says must be
back on before the final start or Agave re-downloads a newer snapshot and
boots a bank above the store's checkpoint.
"""
import json
import sys

want = sys.argv[1]
if want not in ("on", "off"):
    sys.exit("usage: fetchflag.py on|off")
path = "/data/solana/config.json"
d = json.load(open(path))
d["validator"]["no_snapshot_fetch"] = want == "off"
json.dump(d, open(path, "w"), indent=2)
print(f"no_snapshot_fetch = {d['validator']['no_snapshot_fetch']}")

#!/usr/bin/env python3
"""Derive everything needed to rebuild the fork from the patch series itself.

`git format-patch` records, for every file a patch touches, the blob SHA before
and after that patch. Three things fall out of those numbers:

  base-fingerprint.txt  the pre-image of each file the FIRST time any patch
                        touches it -- i.e. that file's upstream blob. One
                        commit in Agave's history matches them all.
  apply-order.txt       the real apply order. Filename order is wrong from 0017
                        on, because those patches were exported one at a time.
                        A patch is applicable when every file it touches is at
                        the blob it expects, so replaying that rule in a greedy
                        pass recovers the order -- and reveals 0021, which never
                        becomes applicable because it branches off 0017's parent
                        and was never in the series.
  expected-final.txt    the blob each file ends at. Checking the rebuilt tree
                        against these is the only thing that proves it is the
                        fork: `git am` matches context, not blob SHAs, so a
                        patch applied out of order can report success while
                        producing a tree that merely looks right.

Usage: derive.py <repo-root> <out-dir>
"""
import os, re, sys, glob

def parse(path):
    """-> {file: (pre, post, created)} for one patch."""
    out, cur, newfile = {}, None, False
    with open(path, encoding='utf-8', errors='replace') as fh:
        for line in fh:
            m = re.match(r'^diff --git a/(\S+) b/(\S+)', line)
            if m:
                cur, newfile = m.group(1), False
                continue
            if line.startswith('new file mode'):
                newfile = True
                continue
            if line.startswith('deleted file mode'):
                newfile = False
                continue
            m = re.match(r'^index ([0-9a-f]{7,40})\.\.([0-9a-f]{7,40})', line)
            if m and cur:
                pre, post = m.group(1), m.group(2)
                out[cur] = (pre, post, newfile or set(pre) == {'0'})
                cur = None
    return out

def main():
    root, outdir = sys.argv[1], sys.argv[2]
    os.makedirs(outdir, exist_ok=True)
    # tier2-follower is 0001-0004 and comes first; route2-read-seam is 0005+.
    paths = sorted(glob.glob(os.path.join(root, 'patches/tier2-follower/0*.patch'))) + \
            sorted(glob.glob(os.path.join(root, 'patches/route2-read-seam/0*.patch')))
    if not paths:
        sys.exit(f"no patches under {root}/patches")
    patches = [(os.path.relpath(p, root), parse(p)) for p in paths]

    # Upstream blobs: first touch of each file, in filename order. Filename
    # order is wrong for the later patches, but every file's FIRST toucher is
    # the same under either order, so this is safe to read off directly.
    upstream, created = {}, set()
    for _, d in patches:
        for f, (pre, post, new) in d.items():
            if new:
                created.add(f)
            elif f not in upstream and f not in created:
                upstream[f] = pre

    state = {}
    def applicable(d):
        for f, (pre, post, new) in d.items():
            cur = state.get(f)
            if new:
                if cur is not None:
                    return False
            elif cur is not None:
                n = min(len(cur), len(pre))
                if cur[:n] != pre[:n]:
                    return False
            elif f in upstream:
                n = min(len(upstream[f]), len(pre))
                if upstream[f][:n] != pre[:n]:
                    return False
        return True

    order, remaining = [], list(patches)
    while remaining:
        for i, (name, d) in enumerate(remaining):
            if applicable(d):
                for f, (pre, post, new) in d.items():
                    state[f] = post
                order.append(name)
                remaining.pop(i)
                break
        else:
            break

    w = lambda n, rows: open(os.path.join(outdir, n), 'w').write(''.join(rows))
    w('base-fingerprint.txt', [f"{b} {f}\n" for f, b in sorted(upstream.items())])
    w('apply-order.txt',      [f"{n}\n" for n in order])
    w('expected-final.txt',   [f"{b} {f}\n" for f, b in sorted(state.items())])

    print(f"{len(upstream)} upstream blobs -> base-fingerprint.txt")
    print(f"{len(order)} patches in order -> apply-order.txt")
    print(f"{len(state)} final blobs      -> expected-final.txt")
    if remaining:
        print(f"\nnot in the series ({len(remaining)}), which is expected for 0021:")
        for n, _ in remaining:
            print(f"  {os.path.basename(n)}")

if __name__ == '__main__':
    main()

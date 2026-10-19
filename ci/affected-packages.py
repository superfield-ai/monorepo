#!/usr/bin/env python3
"""Choose the packages a feature CI run must test: the changed ones and everything that depends on them.

The set comes from `cargo metadata`, never from a hand-written list. A package's tests can only change when its
own files change or a package it depends on changes. So the changed packages plus their reverse dependencies, through
normal, dev, and build edges, cover every test a change can affect.

A change this script cannot place in a package could affect anything, so it selects everything. That covers the
lock file, the workspace manifest, the CI scripts and image, the plan configuration, the test data at the root, and a
file outside every package. A document under a package's docs folder is the one exception: it can only reach a test
that embeds it with include_str!, so it selects the packages that hold those readers, which the `docs` mode of
scripts/ci-gates.sh already lists.

A test that builds another package itself, with `cargo build -p NAME`, depends on it without a Cargo edge. Such a
package declares it next to the code, in its Cargo.toml:

  [package.metadata.ci]
  builds = ["ccsd-core"]

and those names count as dependencies here. `--check-builds` fails when a test or source file names a package after
`"-p",` that its package neither depends on nor declares, so an undeclared edge cannot hide.

Usage:
  ci/affected-packages.py --metadata META.json --changed FILES.txt --scope NAME[,NAME...] [--readers FILE]
  ci/affected-packages.py --metadata META.json --check-builds
  ci/affected-packages.py --selftest

--metadata  the output of `cargo metadata --format-version 1` (with dependencies resolved)
--changed   a file of changed paths relative to the workspace root, one per line
--scope     the packages `ci` tests at all. The answer is the affected set inside this scope.
--readers   a file of Rust paths that embed a document, one per line

Prints one package name per line, sorted. Prints `ALL` on the first line instead when the change selects everything.
Prints the reasons on stderr.
"""

import argparse
import json
import os
import re
import sys

BUILDS_P = re.compile(r'"-p",\s*"([A-Za-z0-9_-]+)"')


def owner(pkg_dirs, path):
    """The package whose directory holds `path`, the deepest one, or None."""
    best = None
    for name, d in pkg_dirs.items():
        if d == "":
            continue
        if path == d or path.startswith(d + "/"):
            if best is None or len(d) > len(pkg_dirs[best]):
                best = name
    return best


def affected(meta, changed, scope, readers):
    root = meta["workspace_root"]
    members = set(meta["workspace_members"])
    pkgs = {p["id"]: p for p in meta["packages"] if p["id"] in members}
    by_name = {p["name"]: p["id"] for p in pkgs.values()}
    pkg_dirs = {}
    for p in pkgs.values():
        rel = os.path.relpath(os.path.dirname(p["manifest_path"]), root)
        pkg_dirs[p["name"]] = "" if rel == "." else rel.replace(os.sep, "/")

    # Reverse edges between workspace packages: who depends on whom.
    rdeps = {name: set() for name in pkg_dirs}
    for p in pkgs.values():
        edges = [d["name"] for d in p["dependencies"]]
        edges += (p.get("metadata") or {}).get("ci", {}).get("builds", [])
        for dep in edges:
            if dep in rdeps and dep != p["name"]:
                rdeps[dep].add(p["name"])

    reader_pkgs = set()
    for path in readers:
        o = owner(pkg_dirs, path)
        if o:
            reader_pkgs.add(o)

    seeds, reasons = set(), []
    for path in changed:
        o = owner(pkg_dirs, path)
        if o and not path.endswith("Cargo.lock"):
            seeds.add(o)
            continue
        parts = path.split("/")
        if (path.endswith(".md") or "docs" in parts[:-1]) and not path.startswith(("ci/", "scripts/")):
            # A document outside a crate: only an include_str! reader can see it.
            seeds |= reader_pkgs
            reasons.append(f"{path}: a document, selects the readers {sorted(reader_pkgs)}")
            continue
        return None, [f"{path}: outside every package and not a document, so it can affect any test"]

    closure, stack = set(), list(seeds)
    while stack:
        n = stack.pop()
        if n in closure:
            continue
        closure.add(n)
        stack.extend(rdeps.get(n, ()))
    reasons.append(f"changed packages {sorted(seeds)}")
    reasons.append(f"with reverse dependencies: {len(closure)} packages")
    return sorted(closure & set(scope)), reasons


def check_builds(meta):
    """Packages named after `"-p",` in a package's own Rust files that it does not depend on or declare."""
    root = meta["workspace_root"]
    members = set(meta["workspace_members"])
    bad = []
    names = {p["name"] for p in meta["packages"] if p["id"] in members}
    for p in meta["packages"]:
        if p["id"] not in members:
            continue
        pdir = os.path.dirname(p["manifest_path"])
        known = {d["name"] for d in p["dependencies"]} | set((p.get("metadata") or {}).get("ci", {}).get("builds", []))
        known.add(p["name"])
        for base, dirs, files in os.walk(pdir):
            dirs[:] = [d for d in dirs if d not in ("target", "node_modules", ".git")]
            if base != pdir and os.path.exists(os.path.join(base, "Cargo.toml")):
                dirs[:] = []
                continue
            for f in files:
                if not f.endswith(".rs"):
                    continue
                path = os.path.join(base, f)
                for name in BUILDS_P.findall(open(path, encoding="utf-8", errors="replace").read()):
                    if name in names and name not in known:
                        bad.append(f"{os.path.relpath(path, root)} builds {name}, which {p['name']} does not declare")
    return bad


def selftest():
    def pkg(name, d, deps):
        return {
            "id": name,
            "name": name,
            "manifest_path": f"/w/{d}/Cargo.toml",
            "dependencies": [{"name": x} for x in deps],
        }

    meta = {
        "workspace_root": "/w",
        "workspace_members": ["leaf", "mid", "top", "other", "docsreader"],
        "packages": [
            pkg("leaf", "crates/leaf", []),
            pkg("mid", "crates/mid", ["leaf"]),
            pkg("top", "melt/crates/top", ["mid"]),
            pkg("other", "melt/crates/other", []),
            pkg("docsreader", "melt/crates/docsreader", []),
        ],
    }
    scope = ["top", "other", "docsreader", "mid"]
    readers = ["melt/crates/docsreader/src/new.rs"]

    def run(changed):
        got, _ = affected(meta, changed, scope, readers)
        return got

    # A leaf change reaches everything built on it, and nothing else.
    assert run(["crates/leaf/src/lib.rs"]) == ["mid", "top"], run(["crates/leaf/src/lib.rs"])
    # A top-level change reaches only itself.
    assert run(["melt/crates/top/src/lib.rs"]) == ["top"]
    # An unrelated package stays out.
    assert "other" not in run(["crates/leaf/src/lib.rs"])
    # Two changes join their sets.
    assert run(["melt/crates/other/src/a.rs", "melt/crates/top/src/a.rs"]) == ["other", "top"]
    # The lock file, the workspace manifest, CI, and a root file select everything.
    for path in ["Cargo.lock", "Cargo.toml", "ci/Dockerfile", "scripts/ci-gates.sh", ".forgectl.yaml", "models/x.bin"]:
        assert run([path]) is None, path
    # A document outside a crate selects only the readers.
    assert run(["melt/docs/design/deploy.md"]) == ["docsreader"]
    assert run(["docs/engineering-strategy.md"]) == ["docsreader"]
    # A document under ci/ is not a harmless document.
    assert run(["ci/README.md"]) is None
    # A package that builds another one in its tests, declared in its metadata, is reached by that package's changes.
    meta2 = json.loads(json.dumps(meta))
    meta2["packages"][3]["metadata"] = {"ci": {"builds": ["leaf"]}}
    got, _ = affected(meta2, ["crates/leaf/src/lib.rs"], scope, readers)
    assert got == ["mid", "other", "top"], got
    # Defeat: a leaf change must not be dropped because the changed package is outside the scope.
    assert run(["crates/leaf/src/lib.rs"]) != []
    print("affected-packages selftest: ok")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--metadata")
    ap.add_argument("--changed")
    ap.add_argument("--scope")
    ap.add_argument("--readers")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--check-builds", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        selftest()
        return
    if a.check_builds:
        bad = check_builds(json.load(open(a.metadata)))
        for b in bad:
            print(b, file=sys.stderr)
        sys.exit(1 if bad else 0)
    if not (a.metadata and a.changed and a.scope):
        ap.error("--metadata, --changed and --scope are required")
    meta = json.load(open(a.metadata))
    changed = [l.strip() for l in open(a.changed) if l.strip()]
    readers = [l.strip() for l in open(a.readers)] if a.readers else []
    scope = [s for s in a.scope.split(",") if s]
    got, reasons = affected(meta, changed, scope, readers)
    for r in reasons:
        print(r, file=sys.stderr)
    if got is None:
        print("ALL")
    else:
        for n in got:
            print(n)


if __name__ == "__main__":
    main()

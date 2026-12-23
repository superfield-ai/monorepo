#!/usr/bin/env bash
# SCOUT(orphan-code-keep-or-delete-decisions) REMOVE: decision pending: deleted with melt-inference, with its selftest
# and its two lines in scripts/ci-gates.sh.
# check-melt-inference-deps.sh — melt-inference's dependency rules (feature melt-inference-client).
#
# For every dependency melt-inference declares, and every crate that only melt-inference brings into Cargo.lock
# (with every feature on, so the optional bought adapter counts):
#   1. the manifest pins the version exactly (`=x.y.z`), for path dependencies too;
#   2. the licence is permissive. The repository has no cargo-deny configuration, so the allow list below is the
#      licence policy this check applies (melt/docs/decisions.md, 2026-11-04);
#   3. melt/docs/deps.md has a reason line that names it.
# And for the crate's dependency tree, with every feature combination it offers (none, each feature, all):
#   4. no reqwest, native-tls, openssl or aws-lc-sys, and only hyper 1, the one major melt-http uses. The Melt HTTP
#      stack is hyper with hyper-rustls on ring;
#   5. no database crate: melt-auth, melt-data, melt-pg or postgres-protocol. melt-inference is database-free, so a
#      worker that links it links no Postgres client (melt/docs/design/inference.md). melt-http's default `auth`
#      feature brings melt-auth, so melt-inference links melt-http with default features off.
# And for the whole workspace Cargo.lock:
#   6. no lopdf and no pdf-extract. Melt reads no file format: a consumer extracts its own PDF text
#      (melt/docs/decisions.md, 2026-12-17).
#
# It reads the manifest, Cargo.lock, `cargo tree` and `cargo metadata`, offline. It needs no network and builds nothing.
#
# Overrides, for tests/melt-inference-deps-selftest.sh:
#   MELT_INFERENCE_MANIFEST  a manifest to read instead of melt/crates/melt-inference/Cargo.toml
#   MELT_INFERENCE_TREE      a file of `cargo tree --prefix none -e normal` output to read instead of running it
#   MELT_INFERENCE_LOCK      a lockfile to read instead of Cargo.lock
#   MELT_INFERENCE_METADATA  a file of `cargo metadata --format-version 1 --all-features` output
#
# Run locally:  bash scripts/check-melt-inference-deps.sh
# Selftest:     bash tests/melt-inference-deps-selftest.sh
# Exits 0 when every rule holds, 1 otherwise.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

manifest="${MELT_INFERENCE_MANIFEST:-melt/crates/melt-inference/Cargo.toml}"
lock="${MELT_INFERENCE_LOCK:-Cargo.lock}"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

tree="${MELT_INFERENCE_TREE:-}"
if [ -z "$tree" ]; then
  tree="$work/tree.txt"
  : >"$tree"
  # Every feature combination: none, each declared feature alone, and all of them.
  features=$(python3 -c 'import sys, tomllib; print(" ".join(tomllib.load(open(sys.argv[1], "rb")).get("features", {})))' \
    melt/crates/melt-inference/Cargo.toml)
  cargo tree --offline -q -p melt-inference -e normal --prefix none >>"$tree"
  for feature in $features; do
    [ "$feature" = default ] && continue
    cargo tree --offline -q -p melt-inference --features "$feature" -e normal --prefix none >>"$tree"
  done
  cargo tree --offline -q -p melt-inference --all-features -e normal --prefix none >>"$tree"
fi
metadata="${MELT_INFERENCE_METADATA:-}"
if [ -z "$metadata" ]; then
  metadata="$work/metadata.json"
  cargo metadata --offline --format-version 1 --all-features >"$metadata"
fi

python3 - "$manifest" "$tree" "$metadata" melt/docs/deps.md "$lock" <<'PY'
import json
import re
import sys
import tomllib

manifest_path, tree_path, metadata_path, deps_md_path, lock_path = sys.argv[1:6]
CRATE = "melt-inference"
BANNED = {"reqwest", "native-tls", "openssl", "openssl-sys", "aws-lc-sys", "aws-lc-rs"}
DATABASE = {"melt-auth", "melt-data", "melt-pg", "postgres-protocol"}
PDF_READERS = {"lopdf", "pdf-extract"}
ALLOWED = {
    "MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause", "BSD-3-Clause", "ISC",
    "Unicode-3.0", "Unicode-DFS-2016", "Unlicense", "Zlib", "CC0-1.0", "0BSD",
    # webpki-roots, the Mozilla root bundle melt-http links for `trust_public_roots`: a permissive data licence
    # accepted for the root bundle (melt/docs/decisions.md, 2026-11-13, the amendment of 2026-10-09).
    "CDLA-Permissive-2.0",
}
problems = []


def word_in(doc, name):
    pat = r"(?<![A-Za-z0-9_-])" + re.escape(name) + r"(?![A-Za-z0-9_-])"
    return re.search(pat, doc) is not None


def licence_ok(expr):
    """True when the SPDX expression can be satisfied with allowed licences."""
    tokens = re.findall(r"\(|\)|[^\s()]+", expr.replace("/", " OR "))
    pos = 0

    def atom():
        nonlocal pos
        if tokens[pos] == "(":
            pos += 1
            v = disj()
            pos += 1  # ")"
            return v
        name = tokens[pos]
        pos += 1
        if pos < len(tokens) and tokens[pos] == "WITH":
            name = f"{name} WITH {tokens[pos + 1]}"
            pos += 2
        return name in ALLOWED or name.split(" WITH ")[0] in ALLOWED

    def conj():
        nonlocal pos
        v = atom()
        while pos < len(tokens) and tokens[pos] == "AND":
            pos += 1
            v = atom() and v
        return v

    def disj():
        nonlocal pos
        v = conj()
        while pos < len(tokens) and tokens[pos] == "OR":
            pos += 1
            v = conj() or v
        return v

    try:
        return bool(tokens) and disj() and pos == len(tokens)
    except IndexError:
        return False


# 6. No PDF reader anywhere in the workspace lockfile.
with open(lock_path, "rb") as f:
    for package in tomllib.load(f).get("package", []):
        if package["name"] in PDF_READERS:
            problems.append(
                f"{lock_path} holds {package['name']} {package['version']}; Melt reads no PDF, a consumer does"
            )

# 1. Exact pins, and no banned crate declared.
with open(manifest_path, "rb") as f:
    manifest = tomllib.load(f)
declared = {}
for table in ("dependencies", "dev-dependencies", "build-dependencies"):
    for name, spec in manifest.get(table, {}).items():
        version = spec if isinstance(spec, str) else spec.get("version")
        package = name if isinstance(spec, str) else spec.get("package", name)
        declared[package] = version
        if package in BANNED:
            problems.append(f"{table}: {package} is declared; the Melt HTTP stack is hyper with hyper-rustls on ring")
        if not version or not re.fullmatch(r"=\d+\.\d+\.\d+", version):
            problems.append(f"{table}: {package} is not pinned exactly (version {version!r}, want =x.y.z)")

# 4 and 5. The tree: no banned crate, no database crate, one hyper major.
hyper_majors = set()
with open(tree_path) as f:
    for line in f:
        parts = line.split()
        if len(parts) < 2 or not parts[1].startswith("v"):
            continue
        name, version = parts[0], parts[1][1:]
        if name in BANNED:
            problems.append(f"cargo tree -p {CRATE} shows {name} {version}")
        if name in DATABASE:
            problems.append(
                f"cargo tree -p {CRATE} shows database crate {name} {version}; melt-inference is database-free "
                "(link melt-http with default-features = false)"
            )
        if name == "hyper":
            hyper_majors.add(version.split(".")[0])
if hyper_majors - {"1"}:
    problems.append(f"cargo tree -p {CRATE} shows hyper majors {sorted(hyper_majors)}; melt-http uses hyper 1 only")

# 2 and 3. Licences and deps.md lines for the declared crates and the crates only melt-inference brings.
with open(metadata_path) as f:
    meta = json.load(f)
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}


def normal_deps(node_id):
    out = []
    for d in nodes[node_id]["deps"]:
        if any(k.get("kind") in (None, "normal") for k in d.get("dep_kinds", [])):
            out.append(d["pkg"])
    return out


def closure(roots):
    seen, stack = set(), list(roots)
    while stack:
        n = stack.pop()
        if n in seen:
            continue
        seen.add(n)
        stack.extend(normal_deps(n))
    return seen


ours = [m for m in meta["workspace_members"] if packages[m]["name"] == CRATE]
if not ours:
    problems.append(f"cargo metadata has no workspace member {CRATE}")
else:
    others = [m for m in meta["workspace_members"] if m not in ours]
    only_ours = closure(ours) - closure(others) - set(ours)
    direct = {packages[d]["name"] for d in normal_deps(ours[0])}
    names = {packages[p]["name"]: packages[p] for p in only_ours}
    for p in nodes[ours[0]]["deps"]:
        pkg = packages[p["pkg"]]
        names.setdefault(pkg["name"], pkg)
    with open(deps_md_path) as f:
        deps_md = f.read()
    for name in sorted(names):
        pkg = names[name]
        lic = pkg.get("license") or ""
        if not licence_ok(lic):
            problems.append(f"{name} {pkg['version']}: licence {lic!r} is not on the allow list")
        if not word_in(deps_md, name):
            problems.append(f"{name}: no reason line in melt/docs/deps.md")
    missing = {n for n in declared if n not in names and n not in {packages[p]["name"] for p in packages}}
    for n in sorted(missing):
        problems.append(f"{n}: declared, and cargo metadata does not resolve it")
    print(f"checked {len(names)} crates ({len(direct)} direct normal dependencies, {len(only_ours)} only melt-inference brings)")

if problems:
    for p in dict.fromkeys(problems):
        print(f"FAIL  {p}")
    sys.exit(1)
print("melt-inference dependency rules hold")
PY

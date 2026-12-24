#!/usr/bin/env python3
"""Choose the packages a feature CI run must test: the changed ones and everything that depends on them.

The set comes from `cargo metadata`, never from a hand-written list. A package's tests can only change when its
own files change or a package it depends on changes. So the changed packages plus their reverse dependencies, through
normal, dev, and build edges, cover every test a change can affect.

A change this script cannot place in a package could affect anything, so it selects everything. That covers the
lock file, the workspace manifest, the CI scripts and image, the plan configuration, the test data at the root, and a
file outside every package. A document outside every package is the one exception: it can only reach a test that embeds
it with include_str! or include_bytes!, so it selects the packages whose readers embed that exact file, and none when no
reader does. A reader that is missing, or holds an embed whose target is not one plain string literal, cannot be ruled
out, so its package stays selected for every such document.

A test that builds another package itself, with `cargo build -p NAME`, depends on it without a Cargo edge. Such a
package declares it next to the code, in its Cargo.toml:

  [package.metadata.ci]
  builds = ["ccsd-core"]

and those names count as dependencies here. `--check-builds` fails when a test or source file names a package after
`"-p",` that its package neither depends on nor declares, so an undeclared edge cannot hide.

Non-Cargo code is placed too (`ci-merge-runs-select-by-package-graph`, owner decision of 24 October 2026). A bun or
TypeScript package is a directory with a package.json. It is a node of the same graph: it depends on the other
package.json packages named in its dependencies, and a Cargo package whose tests read it declares that next to the code:

  [package.metadata.ci]
  bun = ["superfield-studio"]

so a change under the bun package selects that Cargo package.

A test that reads another package's files at run time, with no Cargo edge to it, declares the paths it reads,
relative to the workspace root (`ci-selector-includes-working-tree-and-runtime-readers`):

  [package.metadata.ci]
  reads = ["ctl/scripts/install-flowd.sh"]

A path is a file or a directory, and a directory covers everything under it. A changed path under one selects the
declaring package, beside whatever else the change selects, and everything that depends on it.

A test that only walks files as data, such as a source scan for a banned call, declares them under `scans` instead:

  [package.metadata.ci]
  scans = ["ctl/crates", "ctl/src"]

A changed path under a `scans` path selects the declaring package alone. Its dependents compile and run the package's
code, never the files its test walks, so a scanned file cannot change their result. Use `reads` when shipped code, not
just a test, consumes the file at run time. A package that depends on the changed package, or owns the file, is still
selected through that edge. `--check-builds` fails when a declared path does not exist,
so a typo cannot hide a reader.

A test that starts a container, uses the network or reads an environment variable that cargo does not set has an input
no file shows. The package lists its test target, so that a pass is never reused on another tree:

  [package.metadata.ci]
  uncached = ["store_live"]

A name covers every test binary of that target: a library's unit tests and its doc tests share one name. It selects no
package. scripts/gate-proofs.py reads it. `--check-builds` fails on a name that is no test binary of the package.

Blueprint is a lane: its Python and
YAML under blueprint/ is tested by blueprint/ci/gates.sh, which every mode of scripts/ci-gates.sh runs, so a change
there selects no Cargo package. Any other file the graph cannot place selects everything.

Usage:
  ci/affected-packages.py --metadata META.json --changed FILES.txt --scope NAME[,NAME...] [--readers FILE]
                          [--nodes FILE] [--forgectl-yaml FILE] [--record OUT.json]
  ci/affected-packages.py --metadata META.json --check-builds [--nodes FILE]
  ci/affected-packages.py --metadata META.json --closure [--nodes FILE]
  ci/affected-packages.py --attach-symbol SHARP.json [--symbol-error TEXT] --record RECORD.json
  ci/affected-packages.py --shadow-report --record RECORD.json --test-log LOG --metadata META.json
  ci/affected-packages.py --selftest

--metadata       the output of `cargo metadata --format-version 1` (with dependencies resolved)
--changed        a file of changed paths relative to the workspace root, one per line
--scope          the packages `ci` tests at all. The answer is the affected set inside this scope.
--readers        a file of Rust paths that embed a document, one per line. Each is read from the working directory
--nodes          a file of package.json paths relative to the workspace root, one per line
--forgectl-yaml  trunk's .forgectl.yaml. Its `docs` profile says which paths are documents, so a document is what
                 forgectl's own docs profile calls one (crates/fastenv/docs is not: a test embeds a JSON file in it)
--record         write the selection record, JSON: every package in scope with selected or skipped and the reason
--closure        print, as JSON, every package's forward dependency closure over the same graph, and the lanes.
                 forgectl runs trunk's copy of this script to fingerprint each check's inputs
                 (`ci-per-check-evidence-carry-forward`); the metadata may come from `cargo metadata --no-deps`

Level three, the symbol graph (`ci-merge-runs-select-by-symbol-graph`), runs in shadow mode. It never changes what
runs: the package selection above decides that, until the owner approves a shadow report.
--attach-symbol  the JSON `sharp symbol-selection` printed (empty when it did not run). It is checked and stored in
                 the record as `symbol_selection`. Anything wrong with it, or --symbol-error, records a fallback to
                 the package set with the reason.
--shadow-report  read the `cargo test` log of the package run and store `symbol_selection.shadow_diff` in the
                 record: how many tests the package run executed, how many of them the symbol selection names, and
                 every failing test it misses. Prints the report.

Prints one package name per line, sorted. Prints `ALL` on the first line instead when the change selects everything.
Prints the reasons on stderr.
"""


import argparse
import json
import os
import posixpath
import re
import sys
import tempfile

BUILDS_P = re.compile(r'"-p",\s*"([A-Za-z0-9_-]+)"')
# An embedding macro call, and the one argument form that names its target: a single plain string literal.
EMBED = re.compile(r"\binclude_(?:str|bytes)\s*!\s*[(\[{]")
EMBED_LITERAL = re.compile(r'\s*"([^"\\\n]+)"\s*,?\s*[)\]}]')

# Directories whose tests are a lane of their own that every mode of scripts/ci-gates.sh runs, so a change there
# selects no Cargo package. blueprint/ci/gates.sh is Blueprint's gate (the `blueprint-import-ci-lane` feature).
LANES = ("blueprint/",)

NODE_DEP_KEYS = ("dependencies", "devDependencies", "peerDependencies", "optionalDependencies")


def owner(dirs, path):
    """The package whose directory holds `path`, the deepest one, or None."""
    best = None
    for name, d in dirs.items():
        if d == "":
            continue
        if path == d or path.startswith(d + "/"):
            if best is None or len(d) > len(dirs[best]):
                best = name
    return best


def glob_regex(glob):
    """forgectl's `when_only` glob as a regular expression: `**/` any directories, `**` anything, `*` within a name."""
    out, i = "", 0
    while i < len(glob):
        if glob.startswith("**/", i):
            out += "(?:.*/)?"
            i += 3
        elif glob.startswith("**", i):
            out += ".*"
            i += 2
        elif glob[i] == "*":
            out += "[^/]*"
            i += 1
        elif glob[i] == "?":
            out += "[^/]"
            i += 1
        else:
            out += re.escape(glob[i])
            i += 1
    return re.compile("^" + out + "$")


def docs_globs(yaml_text):
    """The `when_only` globs of the profile named `docs` in a .forgectl.yaml, compiled. None when it names none."""
    import yaml

    config = yaml.safe_load(yaml_text) or {}
    for profile in (config.get("ci") or {}).get("profiles") or []:
        if profile.get("name") == "docs" and profile.get("when_only"):
            return [glob_regex(g) for g in profile["when_only"]]
    return None


def is_document(path, globs):
    """A document can only reach a test that embeds it. Anything under ci/ or scripts/ is code, whatever its name."""
    if path.startswith(("ci/", "scripts/")):
        return False
    if globs is not None:
        return any(g.match(path) for g in globs)
    parts = path.split("/")
    return path.endswith(".md") or "docs" in parts[:-1]


def embedded_files(reader):
    """The files the Rust file `reader` embeds, as paths from the repository root, or None when they cannot all be
    told: the file cannot be read, or an embed's target is not one plain relative string literal. A target resolves
    against the folder of `reader`. `reader` is read from the working directory."""
    try:
        with open(reader, encoding="utf-8", errors="replace") as fh:
            text = fh.read()
    except OSError:
        return None
    out = set()
    for call in EMBED.finditer(text):
        m = EMBED_LITERAL.match(text, call.end())
        if not m or posixpath.isabs(m.group(1)):
            return None
        out.add(posixpath.normpath(posixpath.join(posixpath.dirname(reader), m.group(1))))
    return out


def load_nodes(root, package_json_paths):
    """The bun and TypeScript packages: {id: {"dir", "name", "deps"}}, id being `bun:<package name>`."""
    nodes = {}
    for rel in package_json_paths:
        with open(os.path.join(root, rel), encoding="utf-8") as fh:
            data = json.load(fh)
        d = os.path.dirname(rel)
        name = data.get("name") or d
        deps = set()
        for key in NODE_DEP_KEYS:
            deps |= set((data.get(key) or {}).keys())
        nodes[f"bun:{name}"] = {"dir": d, "name": name, "deps": deps}
    return nodes


def package_graph(meta, nodes=None):
    """The package graph the selector walks: ({name: dir}, {name: set of names that depend on it},
    {declared run-time read path: set of names that read it}, {declared scan path: set of names that scan it}).

    Cargo edges come from the manifests (normal, dev and build), the `builds` list and the `bun` list are declared
    next to the code, and a bun package depends on the package.json packages it names. `nodes` are the bun packages,
    keyed `bun:<name>`. The read paths are the `reads` lists and the scan paths the `scans` lists, declared next to the code.
    """
    root = meta["workspace_root"]
    members = set(meta["workspace_members"])
    pkgs = {p["id"]: p for p in meta["packages"] if p["id"] in members}
    dirs = {}
    for p in pkgs.values():
        rel = os.path.relpath(os.path.dirname(p["manifest_path"]), root)
        dirs[p["name"]] = "" if rel == "." else rel.replace(os.sep, "/")
    nodes = nodes or {}
    for nid, n in nodes.items():
        dirs[nid] = n["dir"]

    rdeps = {name: set() for name in dirs}
    reads = {}
    scans = {}
    by_node_name = {n["name"]: nid for nid, n in nodes.items()}
    for p in pkgs.values():
        ci = (p.get("metadata") or {}).get("ci", {})
        for path in ci.get("reads", []):
            reads.setdefault(path.rstrip("/"), set()).add(p["name"])
        for path in ci.get("scans", []):
            scans.setdefault(path.rstrip("/"), set()).add(p["name"])
        edges = [d["name"] for d in p["dependencies"]] + list(ci.get("builds", []))
        for dep in edges:
            if dep in rdeps and dep != p["name"]:
                rdeps[dep].add(p["name"])
        for dep in ci.get("bun", []):
            if dep in by_node_name:
                rdeps[by_node_name[dep]].add(p["name"])
    for nid, n in nodes.items():
        for dep in n["deps"]:
            if dep in by_node_name and by_node_name[dep] != nid:
                rdeps[by_node_name[dep]].add(nid)

    return dirs, rdeps, reads, scans


def run_readers(reads, path):
    """The packages that declare a run-time read of `path`: it is a declared path, or under one."""
    out = set()
    for prefix, names in reads.items():
        if path == prefix or path.startswith(prefix + "/"):
            out |= names
    return out


def closures(meta, nodes=None):
    """Every package's forward dependency closure, for forgectl's evidence fingerprints
    (`ci-per-check-evidence-carry-forward`).

    The same graph `selection` walks backwards, walked forwards: a package's closure is itself and every package it
    reaches through normal, dev and build edges, `builds` and `bun` declarations, and bun package dependencies. A
    change outside the closure cannot reach the package's tests through any edge this graph knows. forgectl hashes the
    files of the closure's directories, so two candidates whose closures differ never share a fingerprint.

    Returns {"packages": {name: {"dir": dir, "closure": [names, sorted]}}, "lanes": [...]}.
    """
    # The `reads` paths are not packages, so the closure (a list of package names) cannot name them.
    dirs, rdeps, _, _ = package_graph(meta, nodes)
    deps = {name: set() for name in dirs}
    for dep, users in rdeps.items():
        for user in users:
            deps[user].add(dep)
    out = {}
    for name in sorted(dirs):
        seen, stack = {name}, [name]
        while stack:
            for d in deps.get(stack.pop(), ()):
                if d not in seen:
                    seen.add(d)
                    stack.append(d)
        out[name] = {"dir": dirs[name], "closure": sorted(seen)}
    return {"packages": out, "lanes": list(LANES)}


def selection(meta, changed, scope, readers, docs=None, nodes=None):
    """Which packages in `scope` a change reaches, and why, for every package.

    Returns {"all": bool, "all_reason": str, "packages": {name: {"selected": bool, "reason": str}}, "lanes": [...]}.
    """
    dirs, rdeps, reads, scans = package_graph(meta, nodes)

    reader_files = []  # (package, reader path, the files it embeds or None)
    for path in readers:
        o = owner(dirs, path)
        if o:
            reader_files.append((o, path, embedded_files(path)))

    def everything(reason):
        return {
            "all": True,
            "all_reason": reason,
            "packages": {n: {"selected": True, "reason": reason} for n in sorted(scope)},
            "lanes": [],
        }

    seeds, lanes = {}, []
    scan_only = {}  # name -> the changed files only its own tests scan: the package, and none of its dependents
    for path in changed:
        # A test that walks this file as data (`scans`) is re-run, and nothing downstream of its package is: the file
        # is the test's input, not code a dependent compiles or runs (`workctl-resume-ci-gate-under-ten-minutes`).
        for r in sorted(run_readers(scans, path)):
            scan_only.setdefault(r, []).append(f"{path} (a file {r} scans in its own tests)")
        # A test that reads this file at run time is reached by it, wherever the file itself is placed (CTL-N-4).
        for r in sorted(run_readers(reads, path)):
            seeds.setdefault(r, []).append(f"{path} (a file {r} reads at run time)")
        o = owner(dirs, path)
        if o and not path.endswith("Cargo.lock"):
            seeds.setdefault(o, []).append(path)
            continue
        if path.startswith(LANES):
            lanes.append(path)
            continue
        if is_document(path, docs):
            # A document outside every package: only a reader that embeds this file can see it. A reader whose
            # embeds cannot be told stays selected.
            found = {}
            for r, via, embedded in reader_files:
                if embedded is None:
                    found.setdefault(r, f"{path} (a document {r} may embed: {via} cannot be resolved)")
                elif path in embedded:
                    found.setdefault(r, f"{path} (a document {r} embeds, through {via})")
            for r, why_seed in found.items():
                seeds.setdefault(r, []).append(why_seed)
            continue
        return everything(f"{path} sits in no package, lane or document the graph can place, so it can affect any test")

    why = {}  # name -> (parent or None, the changed seed that reached it)
    scanned = {n: f for n, f in scan_only.items() if n not in seeds}
    stack = []
    for s in sorted(seeds):
        why[s] = (None, s)
        stack.append(s)
    while stack:
        n = stack.pop()
        for r in sorted(rdeps.get(n, ())):
            if r not in why:
                why[r] = (n, why[n][1])
                stack.append(r)

    def reason(n):
        parent, seed = why[n]
        if parent is None:
            files = seeds[n]
            more = f" and {len(files) - 1} more" if len(files) > 1 else ""
            return f"changed: {files[0]}{more}"
        return f"depends on {parent}, reached from the changed {seed}"

    packages = {}
    for n in sorted(scope):
        if n in why:
            packages[n] = {"selected": True, "reason": reason(n)}
        elif n in scanned:
            more = f" and {len(scanned[n]) - 1} more" if len(scanned[n]) > 1 else ""
            packages[n] = {"selected": True, "reason": f"changed: {scanned[n][0]}{more}"}
        else:
            packages[n] = {
                "selected": False,
                "reason": "no file changed in it, and nothing it depends on changed",
            }
    return {"all": False, "all_reason": "", "packages": packages, "lanes": sorted(lanes)}


def affected(meta, changed, scope, readers, docs=None, nodes=None):
    """The sorted selected packages, or None when the change selects everything, and the reasons."""
    sel = selection(meta, changed, scope, readers, docs, nodes)
    if sel["all"]:
        return None, [sel["all_reason"]]
    chosen = [n for n, v in sel["packages"].items() if v["selected"]]
    reasons = [f"{n}: {v['reason']}" for n, v in sel["packages"].items() if v["selected"]]
    if sel["lanes"]:
        reasons.append(f"lane, run in every mode: {', '.join(sel['lanes'][:3])}")
    return chosen, reasons


def check_builds(meta, nodes=None):
    """Packages named after `"-p",` in a package's own Rust files that it does not depend on or declare, and
    declared `builds`, `bun` or `uncached` names that name nothing."""
    root = meta["workspace_root"]
    members = set(meta["workspace_members"])
    bad = []
    names = {p["name"] for p in meta["packages"] if p["id"] in members}
    node_names = {n["name"] for n in (nodes or {}).values()}
    for p in meta["packages"]:
        if p["id"] not in members:
            continue
        ci = (p.get("metadata") or {}).get("ci", {})
        for b in ci.get("builds", []):
            if b not in names:
                bad.append(f"{p['name']} declares builds = [{b!r}], which is no package in this workspace")
        for b in ci.get("bun", []):
            if nodes is not None and b not in node_names:
                bad.append(f"{p['name']} declares bun = [{b!r}], which is no package.json package in this repository")
        for key in ("reads", "scans"):
            for r in ci.get(key, []):
                if not os.path.exists(os.path.join(root, r)):
                    bad.append(f"{p['name']} declares {key} = [{r!r}], which is no file or directory in this workspace")
        uncached = ci.get("uncached", [])
        tests = {t["name"] for t in p.get("targets", []) if t.get("test") or t.get("doctest")}
        for t in uncached if isinstance(uncached, list) else [uncached]:
            if not isinstance(uncached, list) or t not in tests:
                bad.append(f"{p['name']} declares uncached = [{t!r}], which is no test binary of the package")
        pdir = os.path.dirname(p["manifest_path"])
        known = {d["name"] for d in p["dependencies"]} | set(ci.get("builds", []))
        known.add(p["name"])
        for base, subdirs, files in os.walk(pdir):
            subdirs[:] = [d for d in subdirs if d not in ("target", "node_modules", ".git")]
            if base != pdir and os.path.exists(os.path.join(base, "Cargo.toml")):
                subdirs[:] = []
                continue
            for f in files:
                if not f.endswith(".rs"):
                    continue
                path = os.path.join(base, f)
                for name in BUILDS_P.findall(open(path, encoding="utf-8", errors="replace").read()):
                    if name in names and name not in known:
                        bad.append(f"{os.path.relpath(path, root)} builds {name}, which {p['name']} does not declare")
    return bad


def symbol_fallback(record, reason, sharp=None):
    """The symbol record of a run where the package set stands: every selected package, for `reason`."""
    return {
        "mode": "shadow",
        "gates": False,
        "fallback": True,
        "fallback_reason": reason,
        "changed_items": (sharp or {}).get("changed_items", []),
        "selected_tests": [],
        "selected_packages": sorted(p["name"] for p in record["packages"] if p["selected"]),
        "shadow_diff": None,
    }


def attach_symbol(record, sharp, error=""):
    """Store Sharp's symbol selection in the selection record, fail closed.

    `sharp` is the parsed output of `sharp symbol-selection`, or None. Each level only narrows the one before it, so a
    selection that names a package the package graph did not choose is a fallback too. A symbol selection that may
    reach doctests (`doctests`: a changed or reached item is `pub`, or a doc comment changed) adds the doctests of every
    selected package, because rust-analyzer does not index the code in doc comments.
    """
    pkgs = sorted(p["name"] for p in record["packages"] if p["selected"])
    if record.get("mode") == "all":
        sym = symbol_fallback(record, record.get("all_reason") or "every package runs")
    elif error:
        sym = symbol_fallback(record, error)
    elif not isinstance(sharp, dict) or not isinstance(sharp.get("fallback"), bool):
        sym = symbol_fallback(record, "sharp printed no symbol selection")
    elif sharp["fallback"]:
        sym = symbol_fallback(record, sharp.get("fallback_reason") or "sharp fell back without a reason", sharp)
    else:
        reached = set(sharp.get("selected_packages") or [])
        outside = sorted(reached - set(pkgs))
        if outside:
            sym = symbol_fallback(
                record, f"symbol selection reached {', '.join(outside)}, outside the package selection", sharp
            )
        else:
            tests = list(sharp.get("selected_tests") or [])
            args = [list(a) for a in sharp.get("cargo_test_args") or []]
            if sharp.get("doctests"):
                tests += [f"{p}/doc" for p in pkgs]
                args += [["-p", p, "--doc"] for p in pkgs]
                reached |= set(pkgs)
            sym = {
                "mode": "shadow",
                "gates": False,
                "fallback": False,
                "fallback_reason": None,
                "changed_items": sharp.get("changed_items", []),
                "selected_tests": sorted(tests),
                "selected_packages": sorted(reached),
                "doctests": bool(sharp.get("doctests")),
                "trait_impl_edges": sharp.get("trait_impl_edges", True),
                "cargo_test_args": args,
                "items_visited": sharp.get("items_visited"),
                "elapsed_ms": sharp.get("elapsed_ms"),
                "shadow_diff": None,
            }
    record["symbol_selection"] = sym
    return sym


RUNNING = re.compile(r"^\s*Running (?:unittests )?(\S+) \((?:\S*/)?deps/(\S+?)-[0-9a-f]+\)\s*$")
DOC_TESTS = re.compile(r"^\s*Doc-tests (\S+)\s*$")
TEST_LINE = re.compile(r"^test (.+?) \.\.\. (ok|FAILED|ignored)")


def parse_test_log(text, meta):
    """Every test result in a `cargo test` log: (binary, test name, outcome, is_doc).

    `binary` is `<package>/<target source>` (for example `leaf/src/lib.rs`), the form Sharp names a test's target in,
    or `<package>/doc` for doctests, or None when the log's binary matches no workspace target.
    """
    by_bin, by_doc = {}, {}
    members = set(meta.get("workspace_members") or [])
    for p in meta["packages"]:
        if members and p["id"] not in members:
            continue
        pdir = os.path.dirname(p["manifest_path"])
        for t in p.get("targets", []):
            norm = t["name"].replace("-", "_")
            by_bin[(norm, os.path.relpath(t["src_path"], pdir))] = p["name"]
            if {"lib", "proc-macro", "rlib"} & set(t.get("kind", [])):
                by_doc[norm] = p["name"]
    out, current, doc = [], None, False
    for line in text.splitlines():
        m = RUNNING.match(line)
        if m:
            src, binary = m.groups()
            pkg = by_bin.get((binary.replace("-", "_"), src))
            current, doc = (f"{pkg}/{src}" if pkg else None), False
            continue
        m = DOC_TESTS.match(line)
        if m:
            pkg = by_doc.get(m.group(1).replace("-", "_"))
            current, doc = (f"{pkg}/doc" if pkg else None), True
            continue
        m = TEST_LINE.match(line)
        if m:
            out.append((current, m.group(1), m.group(2), doc))
    return out


def shadow_report(record, log_text, meta):
    """Compare the package run's results with the symbol selection, and store the result in the record.

    A failing test the symbol selection does not name is a miss. A test whose binary matches no workspace target counts
    as not named, so a naming gap shows up as a miss and never hides one. A fallback names every test the package run
    ran. The report is advisory: it never changes the verdict (owner approval comes before symbol selection gates).
    """
    sym = record.get("symbol_selection") or symbol_fallback(record, "no symbol selection was recorded")
    record["symbol_selection"] = sym
    chosen = set(sym.get("selected_tests") or [])
    results = parse_test_log(log_text, meta)
    executed = [r for r in results if r[2] in ("ok", "FAILED")]

    def named(binary, name, doc):
        if sym.get("fallback"):
            return True
        if binary is None:
            return False
        return (binary in chosen) if doc else (f"{binary}::{name}" in chosen)

    def ident(binary, name):
        return f"{binary or '<unplaced binary>'}::{name}"

    failures = [ident(b, n) for b, n, o, _ in executed if o == "FAILED"]
    misses = [ident(b, n) for b, n, o, d in executed if o == "FAILED" and not named(b, n, d)]
    seen = {f"{b}::{n}" for b, n, _, d in results if b and not d} | {b for b, _, _, d in results if b and d}
    not_seen = sorted(t for t in chosen if t not in seen) if not sym.get("fallback") else []
    diff = {
        "package_test_count": len(executed),
        "symbol_test_count": sum(1 for b, n, _, d in executed if named(b, n, d)),
        "package_failures": failures,
        "misses": misses,
        "unplaced_results": sum(1 for b, *_ in results if b is None),
        "selected_not_seen": not_seen,
    }
    sym["shadow_diff"] = diff
    return diff


def shadow_lines(sym):
    """The shadow report as log lines."""
    d = sym.get("shadow_diff") or {}
    lines = ["symbol shadow report (shadow mode: recorded beside the package selection, never gates)"]
    if sym.get("fallback"):
        lines.append(f"  symbol selection fell back to the package set: {sym.get('fallback_reason')}")
    else:
        lines.append(f"  symbol selection: {len(sym.get('selected_tests') or [])} tests in "
                     f"{', '.join(sym.get('selected_packages') or []) or 'no package'}")
    lines.append(f"  package selection executed {d.get('package_test_count', 0)} tests, "
                 f"{len(d.get('package_failures') or [])} failed; the symbol selection names "
                 f"{d.get('symbol_test_count', 0)} of them")
    misses = d.get("misses") or []
    lines.append(f"  misses (failing tests the symbol selection does not name): {', '.join(misses) or 'none'}")
    if d.get("selected_not_seen"):
        lines.append(f"  selected but not in the log: {', '.join(d['selected_not_seen'])}")
    return lines


def selftest():
    def pkg(name, d, deps, ci=None):
        return {
            "id": name,
            "name": name,
            "manifest_path": f"/w/{d}/Cargo.toml",
            "dependencies": [{"name": x} for x in deps],
            "metadata": {"ci": ci} if ci else None,
        }

    meta = {
        "workspace_root": "/w",
        "workspace_members": ["leaf", "mid", "top", "other", "docsreader", "viaweb", "inner"],
        "packages": [
            pkg("leaf", "crates/leaf", []),
            pkg("mid", "crates/mid", ["leaf"]),
            pkg("top", "melt/crates/top", ["mid"]),
            pkg("other", "melt/crates/other", []),
            pkg("docsreader", "melt/crates/docsreader", []),
            pkg("viaweb", "web/server", [], {"bun": ["webapp"]}),
            pkg("inner", "web/inner", []),
        ],
    }
    nodes = {
        "bun:webapp": {"dir": "web", "name": "webapp", "deps": {"webkit"}},
        "bun:webkit": {"dir": "webkit", "name": "webkit", "deps": set()},
    }
    scope = ["top", "other", "docsreader", "mid", "viaweb", "inner"]
    readers = ["melt/crates/docsreader/src/new.rs"]

    def run(changed, **kw):
        got, _ = affected(meta, changed, scope, readers, nodes=kw.get("nodes", nodes), docs=kw.get("docs"))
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
    # A document outside a crate selects the readers. This reader file is not on disk, so its embeds cannot be told and
    # its package stays selected.
    assert not os.path.exists(readers[0])
    assert run(["melt/docs/design/deploy.md"]) == ["docsreader"]
    assert run(["docs/engineering-strategy.md"]) == ["docsreader"]
    # Readers on disk, read from the working directory, given as a plain list of `.rs` paths. The first is the fixture
    # of tests/ci-select-selftest.sh, so the two agree: the embedded guide selects its package, another document none.
    with tempfile.TemporaryDirectory() as tmp:
        cwd = os.getcwd()
        os.chdir(tmp)
        try:
            src = "melt/crates/docsreader/src"
            os.makedirs(src)

            def reads_of(body, changed):
                with open(f"{src}/lib.rs", "w", encoding="utf-8") as fh:
                    fh.write(body)
                got, _ = affected(meta, changed, scope, [f"{src}/lib.rs"], nodes=nodes)
                return got

            guide = 'pub fn d() { let _ = include_str!("../../../../docs/guide.md"); }'
            assert reads_of(guide, ["docs/guide.md"]) == ["docsreader"]
            assert reads_of(guide, ["docs/other.md"]) == []
            assert reads_of(guide, ["elsewhere/docs/guide.md"]) == []
            # include_bytes! counts, over several lines with a trailing comma too.
            wrapped = 'const B: &[u8] = include_bytes!(\n    "../../../../docs/guide.md",\n);'
            assert reads_of(wrapped, ["docs/guide.md"]) == ["docsreader"]
            assert reads_of(wrapped, ["docs/other.md"]) == []
            # An embed whose target is not one plain string literal cannot be ruled out, beside one that can.
            built = guide + '\nconst C: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/x.md"));'
            assert reads_of(built, ["docs/other.md"]) == ["docsreader"]
        finally:
            os.chdir(cwd)
    # A document under ci/ is not a harmless document.
    assert run(["ci/README.md"]) is None
    # A package that builds another one in its tests, declared in its metadata, is reached by that package's changes.
    meta2 = json.loads(json.dumps(meta))
    meta2["packages"][3]["metadata"] = {"ci": {"builds": ["leaf"]}}
    got, _ = affected(meta2, ["crates/leaf/src/lib.rs"], scope, readers)
    assert got == ["mid", "other", "top"], got
    # Defeat: a leaf change must not be dropped because the changed package is outside the scope.
    assert run(["crates/leaf/src/lib.rs"]) != []
    # A run-time reader: `other` reads a script that `leaf` holds. A change to it selects `other` beside leaf's set,
    # a directory declaration covers the files under it, and a change elsewhere in leaf does not select `other`.
    meta4 = json.loads(json.dumps(meta))
    meta4["packages"][3]["metadata"] = {"ci": {"reads": ["crates/leaf/scripts/x.sh", "webkit/"]}}
    got, _ = affected(meta4, ["crates/leaf/scripts/x.sh"], scope, readers, nodes=nodes)
    assert got == ["mid", "other", "top"], got
    got, _ = affected(meta4, ["webkit/sub/y.ts"], scope, readers, nodes=nodes)
    assert got == ["other", "viaweb"], got
    got, _ = affected(meta4, ["crates/leaf/src/lib.rs"], scope, readers, nodes=nodes)
    assert got == ["mid", "top"], got
    sel4 = selection(meta4, ["crates/leaf/scripts/x.sh"], scope, readers, nodes=nodes)
    assert sel4["packages"]["other"]["reason"] == (
        "changed: crates/leaf/scripts/x.sh (a file other reads at run time)"), sel4["packages"]["other"]
    # A scan: `leaf` has a test that walks `other`'s sources as data, and `mid` and `top` depend on leaf. A change there
    # selects leaf and other alone. The same path declared as `reads` also selects leaf's dependents, so the
    # narrowing is the `scans` key and nothing else. Leaf's own source still reaches its dependents.
    meta5 = json.loads(json.dumps(meta))
    meta5["packages"][0]["metadata"] = {"ci": {"scans": ["melt/crates/other/src"]}}
    got, _ = affected(meta5, ["melt/crates/other/src/a.rs"], scope, readers, nodes=nodes)
    assert got == ["other"], got
    scope5 = scope + ["leaf"]
    got, _ = affected(meta5, ["melt/crates/other/src/a.rs"], scope5, readers, nodes=nodes)
    assert got == ["leaf", "other"], got
    got, _ = affected(meta5, ["crates/leaf/src/lib.rs"], scope5, readers, nodes=nodes)
    assert got == ["leaf", "mid", "top"], got
    meta5["packages"][0]["metadata"] = {"ci": {"reads": ["melt/crates/other/src"]}}
    got, _ = affected(meta5, ["melt/crates/other/src/a.rs"], scope5, readers, nodes=nodes)
    assert got == ["leaf", "mid", "other", "top"], got
    # A declared read of a lane file selects the reader too, and the lane still runs.
    meta4["packages"][3]["metadata"] = {"ci": {"reads": ["blueprint/engine"]}}
    assert run(["blueprint/engine/serve.ts"]) == []
    got, _ = affected(meta4, ["blueprint/engine/serve.ts"], scope, readers, nodes=nodes)
    assert got == ["other"], got
    # Defeat: without the declaration the reader is not selected.
    assert "other" not in run(["crates/leaf/scripts/x.sh"])

    # Non-Cargo code. A bun package reaches the Cargo package that declares it, and the bun packages that name it.
    assert run(["web/src/app.ts"]) == ["viaweb"], run(["web/src/app.ts"])
    assert run(["webkit/index.ts"]) == ["viaweb"], run(["webkit/index.ts"])
    # The deepest directory wins: a Cargo package inside a bun package's directory owns its own files.
    assert run(["web/inner/src/lib.rs"]) == ["inner"], run(["web/inner/src/lib.rs"])
    # A bun package no Cargo test reads selects no Cargo package, and a code file in no package still selects all.
    assert run(["webkit/x.ts"], nodes={"bun:webkit": nodes["bun:webkit"]}) == []
    assert run(["tests/e2e.ts"]) is None
    # A lane's files select no Cargo package: its own gate runs in every mode.
    assert run(["blueprint/rules/a.yaml"]) == []
    assert run(["blueprint/rules/a.yaml", "crates/leaf/src/lib.rs"]) == ["mid", "top"]
    # Defeat: a lane file does not hide a file that no lane or package places.
    assert run(["blueprint/rules/a.yaml", "Cargo.lock"]) is None

    # A document is what forgectl's docs profile says, read from trunk's .forgectl.yaml. A JSON file under a docs
    # folder that the profile leaves out (fastenv embeds one) is code, so it selects everything.
    globs = docs_globs("ci:\n  profiles:\n    - name: docs\n      when_only: ['**/*.md', 'docs/**']\n")
    assert run(["README.md"], docs=globs) == ["docsreader"]
    assert run(["docs/a.json"], docs=globs) == ["docsreader"]
    assert run(["other/docs/a.json"], docs=globs) is None
    assert docs_globs("ci:\n  profiles: []\n") is None

    # The record names every package in scope with its reason, selected or skipped.
    sel = selection(meta, ["crates/leaf/src/lib.rs"], scope, readers, nodes=nodes)
    assert sel["packages"]["mid"]["selected"]
    assert sel["packages"]["mid"]["reason"] == "depends on leaf, reached from the changed leaf", sel["packages"]["mid"]
    assert sel["packages"]["other"] == {
        "selected": False,
        "reason": "no file changed in it, and nothing it depends on changed",
    }
    full = selection(meta, ["Cargo.lock"], scope, readers, nodes=nodes)
    assert full["all"] and all(v["selected"] for v in full["packages"].values())
    assert "Cargo.lock" in full["all_reason"]

    # An undeclared name in the declarations fails the check: a typo would otherwise hide an edge.
    meta3 = json.loads(json.dumps(meta))
    meta3["packages"][3]["metadata"] = {"ci": {"builds": ["no-such-package"]}}
    meta3["packages"][4]["metadata"] = {"ci": {"bun": ["no-such-bun"]}}
    meta3["packages"][5]["metadata"] = {"ci": {"bun": ["webapp"], "reads": ["no/such/path-for-selftest"]}}
    problems = check_builds(meta3, nodes)
    assert any("no-such-package" in b for b in problems) and any("no-such-bun" in b for b in problems), problems
    assert any("no/such/path-for-selftest" in b for b in problems), problems

    # An `uncached` name is a test binary of its own package, else the check fails: a typo would leave a pass reusable.
    def uncached_problems(value):
        m = json.loads(json.dumps(meta))
        m["packages"][0]["targets"] = [{"name": "leaf", "test": True, "doctest": True}, {"name": "live", "test": True},
                                       {"name": "off", "test": False}, {"name": "build-script-build", "test": False}]
        m["packages"][1]["targets"] = [{"name": "elsewhere", "test": True}]
        m["packages"][0]["metadata"] = {"ci": {"uncached": value}}
        return [b for b in check_builds(m, nodes) if "uncached" in b]
    assert uncached_problems(["leaf", "live"]) == [], uncached_problems(["leaf", "live"])
    for name in ("typo", "off", "build-script-build", "elsewhere"):
        assert len(uncached_problems(["live", name])) == 1 and name in uncached_problems(["live", name])[0], name
    assert uncached_problems("live"), "a name outside a list passed"

    # The forward closure forgectl fingerprints: the same edges walked the other way.
    cl = closures(meta, nodes)["packages"]
    assert cl["top"]["closure"] == ["leaf", "mid", "top"], cl["top"]
    assert cl["leaf"]["closure"] == ["leaf"] and cl["top"]["dir"] == "melt/crates/top", cl["leaf"]
    assert cl["viaweb"]["closure"] == ["bun:webapp", "bun:webkit", "viaweb"], cl["viaweb"]
    assert cl["other"]["closure"] == ["other"]
    # A `builds` declaration is an edge of the closure too.
    assert closures(meta2, nodes)["packages"]["other"]["closure"] == ["leaf", "other"]
    # Defeat: every package a change selects has the changed package in its closure, so no edge is one-way.
    for changed in (["crates/leaf/src/lib.rs"], ["webkit/index.ts"], ["crates/mid/src/a.rs"]):
        seed = owner({n: v["dir"] for n, v in cl.items()}, changed[0])
        for n in run(changed):
            assert seed in cl[n]["closure"], (changed, n, cl[n])
    assert closures(meta, nodes)["lanes"] == ["blueprint/"]

    # Level three: Sharp's answer is stored fail closed, and the shadow report names a miss.
    scoped = {"mode": "scoped", "all_reason": "", "packages": [
        {"name": "leaf", "selected": True, "reason": "changed"}, {"name": "mid", "selected": True, "reason": "dep"},
        {"name": "other", "selected": False, "reason": "no"}]}
    rec = json.loads(json.dumps(scoped))
    sym = attach_symbol(rec, {"fallback": False, "selected_tests": ["leaf/src/lib.rs::tests::a"],
                              "selected_packages": ["leaf"], "cargo_test_args": [["-p", "leaf", "--lib"]]})
    assert not sym["fallback"] and sym["selected_tests"] == ["leaf/src/lib.rs::tests::a"] and not sym["gates"], sym
    # Defeat: no output, an error, a fallback, or a package outside level two all leave the package set standing.
    for sharp, err, want in [
        (None, "", "sharp printed no symbol selection"),
        ({"fallback": False}, "sharp timed out", "sharp timed out"),
        ({"fallback": True, "fallback_reason": "macro change: `m` in a.rs"}, "", "macro change"),
        ({"fallback": False, "selected_tests": [], "selected_packages": ["other"]}, "", "outside the package selection"),
    ]:
        s2 = attach_symbol(json.loads(json.dumps(scoped)), sharp, err)
        assert s2["fallback"] and want in s2["fallback_reason"] and s2["selected_packages"] == ["leaf", "mid"], s2
    full_rec = {"mode": "all", "all_reason": "Cargo.lock changed", "packages": scoped["packages"]}
    assert attach_symbol(full_rec, {"fallback": False})["fallback_reason"] == "Cargo.lock changed"
    # Doctests: a pub reach adds the doctests of every selected package.
    s3 = attach_symbol(json.loads(json.dumps(scoped)), {"fallback": False, "selected_tests": [], "doctests": True,
                                                         "selected_packages": []})
    assert s3["selected_tests"] == ["leaf/doc", "mid/doc"], s3
    log_meta = {"workspace_members": ["leaf", "mid"], "packages": [
        {"id": "leaf", "name": "leaf", "manifest_path": "/w/crates/leaf/Cargo.toml",
         "targets": [{"name": "leaf", "kind": ["lib"], "src_path": "/w/crates/leaf/src/lib.rs"}]},
        {"id": "mid", "name": "mid", "manifest_path": "/w/crates/mid/Cargo.toml",
         "targets": [{"name": "mid", "kind": ["lib"], "src_path": "/w/crates/mid/src/lib.rs"},
                     {"name": "flow-check", "kind": ["test"], "src_path": "/w/crates/mid/tests/flow-check.rs"}]}]}
    log = """     Running unittests src/lib.rs (/t/debug/deps/leaf-0123abcd0123abcd)
test tests::a ... ok
test tests::b ... ok
     Running unittests src/lib.rs (target/debug/deps/mid-89ab89ab89ab89ab)
test tests::m ... FAILED
     Running tests/flow-check.rs (target/debug/deps/flow_check-0011aabb0011aabb)
test runs ... ignored
   Doc-tests leaf
test src/lib.rs - f (line 3) ... ok
"""
    d = shadow_report(rec, log, log_meta)
    assert d["package_test_count"] == 4 and d["symbol_test_count"] == 1, d
    assert d["misses"] == ["mid/src/lib.rs::tests::m"] and d["package_failures"] == d["misses"], d
    assert any("mid/src/lib.rs::tests::m" in line for line in shadow_lines(rec["symbol_selection"]))
    rec_fb = json.loads(json.dumps(scoped))
    attach_symbol(rec_fb, None, "sharp could not be built")
    d = shadow_report(rec_fb, log, log_meta)
    assert d["misses"] == [] and d["symbol_test_count"] == 4, d
    print("affected-packages selftest: ok")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--metadata")
    ap.add_argument("--changed")
    ap.add_argument("--scope")
    ap.add_argument("--readers")
    ap.add_argument("--nodes")
    ap.add_argument("--forgectl-yaml")
    ap.add_argument("--record")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--check-builds", action="store_true")
    ap.add_argument("--attach-symbol")
    ap.add_argument("--symbol-error", default="")
    ap.add_argument("--shadow-report", action="store_true")
    ap.add_argument("--test-log")
    ap.add_argument("--closure", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        selftest()
        return
    if a.attach_symbol is not None or a.shadow_report:
        if not a.record:
            ap.error("--attach-symbol and --shadow-report need --record")
        record = json.load(open(a.record, encoding="utf-8"))
        if a.shadow_report:
            if not (a.test_log and a.metadata):
                ap.error("--shadow-report needs --test-log and --metadata")
            meta = json.load(open(a.metadata))
            shadow_report(record, open(a.test_log, encoding="utf-8", errors="replace").read(), meta)
            print("\n".join(shadow_lines(record["symbol_selection"])))
        else:
            sharp = None
            try:
                text = open(a.attach_symbol, encoding="utf-8").read().strip()
                sharp = json.loads(text) if text else None
            except (OSError, ValueError):
                sharp = None
            sym = attach_symbol(record, sharp, a.symbol_error.strip())
            if sym["fallback"]:
                print(f"symbol selection (shadow): falls back to the package set: {sym['fallback_reason']}")
            else:
                print(f"symbol selection (shadow): {len(sym['selected_tests'])} tests in "
                      f"{len(sym['selected_packages'])} packages: {', '.join(sym['selected_tests']) or 'none'}")
        with open(a.record, "w", encoding="utf-8") as fh:
            json.dump(record, fh, indent=1)
            fh.write("\n")
        return
    meta = json.load(open(a.metadata)) if a.metadata else None
    nodes = None
    if a.nodes:
        paths = [l.strip() for l in open(a.nodes) if l.strip()]
        nodes = load_nodes(meta["workspace_root"], paths)
    if a.closure:
        if meta is None:
            ap.error("--closure needs --metadata")
        json.dump(closures(meta, nodes), sys.stdout, indent=1, sort_keys=True)
        sys.stdout.write("\n")
        return
    if a.check_builds:
        bad = check_builds(meta, nodes)
        for b in bad:
            print(b, file=sys.stderr)
        sys.exit(1 if bad else 0)
    if not (a.metadata and a.changed and a.scope):
        ap.error("--metadata, --changed and --scope are required")
    changed = [l.strip() for l in open(a.changed) if l.strip()]
    readers = [l.strip() for l in open(a.readers)] if a.readers else []
    scope = [s for s in a.scope.split(",") if s]
    docs = docs_globs(open(a.forgectl_yaml, encoding="utf-8").read()) if a.forgectl_yaml else None
    sel = selection(meta, changed, scope, readers, docs, nodes)
    if a.record:
        record = {
            "mode": "all" if sel["all"] else "scoped",
            "all_reason": sel["all_reason"],
            "changed_files": len(changed),
            "lanes": sel["lanes"],
            "packages": [{"name": n, **v} for n, v in sel["packages"].items()],
        }
        with open(a.record, "w", encoding="utf-8") as fh:
            json.dump(record, fh, indent=1)
            fh.write("\n")
    if sel["all"]:
        print(sel["all_reason"], file=sys.stderr)
        print("ALL")
        return
    for n, v in sel["packages"].items():
        print(f"{'select' if v['selected'] else 'skip  '} {n}: {v['reason']}", file=sys.stderr)
    for n, v in sel["packages"].items():
        if v["selected"]:
            print(n)


if __name__ == "__main__":
    main()

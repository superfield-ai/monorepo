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

Non-Cargo code is placed too (`ci-merge-runs-select-by-package-graph`, owner decision of 24 October 2026). A bun or
TypeScript package is a directory with a package.json. It is a node of the same graph: it depends on the other
package.json packages named in its dependencies, and a Cargo package whose tests read it declares that next to the code:

  [package.metadata.ci]
  bun = ["superfield-studio"]

so a change under the bun package selects that Cargo package. Blueprint is a lane: its Python and
YAML under blueprint/ is tested by blueprint/ci/gates.sh, which every mode of scripts/ci-gates.sh runs, so a change
there selects no Cargo package. Any other file the graph cannot place selects everything.

Usage:
  ci/affected-packages.py --metadata META.json --changed FILES.txt --scope NAME[,NAME...] [--readers FILE]
                          [--nodes FILE] [--forgectl-yaml FILE] [--record OUT.json]
  ci/affected-packages.py --metadata META.json --check-builds [--nodes FILE]
  ci/affected-packages.py --selftest

--metadata       the output of `cargo metadata --format-version 1` (with dependencies resolved)
--changed        a file of changed paths relative to the workspace root, one per line
--scope          the packages `ci` tests at all. The answer is the affected set inside this scope.
--readers        a file of Rust paths that embed a document, one per line
--nodes          a file of package.json paths relative to the workspace root, one per line
--forgectl-yaml  trunk's .forgectl.yaml. Its `docs` profile says which paths are documents, so a document is what
                 forgectl's own docs profile calls one (crates/fastenv/docs is not: a test embeds a JSON file in it)
--record         write the selection record, JSON: every package in scope with selected or skipped and the reason

Prints one package name per line, sorted. Prints `ALL` on the first line instead when the change selects everything.
Prints the reasons on stderr.
"""


import argparse
import json
import os
import re
import sys

BUILDS_P = re.compile(r'"-p",\s*"([A-Za-z0-9_-]+)"')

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


def check_symbol_fallback(path, diff_content=None, root=None):
    """Check if a changed path requires fallback to the package-graph set."""
    if path.endswith("build.rs"):
        return f"build.rs changed: {path}"

    content = ""
    if diff_content and path in diff_content:
        content = diff_content[path]
    elif root:
        full = os.path.join(root, path)
        if os.path.exists(full):
            try:
                content = open(full, encoding="utf-8", errors="replace").read()
            except Exception:
                pass

    if path.endswith(".rs"):
        if "macro_rules!" in content or "macro " in content:
            return f"macro change in {path}"
        for line in content.splitlines():
            line_str = line.strip()
            if line_str.startswith(("#[cfg(", "#![cfg(")):
                return f"cfg attribute change in {path}"
            if "include_str!" in line_str or "include_bytes!" in line_str:
                return f"include_str!/include_bytes! changed in {path}"
            if line_str.startswith(("pub trait ", "trait ")) or "where " in line_str:
                return f"generic or trait signature change in {path}"
            if line_str.startswith(("pub fn ", "pub struct ", "pub enum ", "pub const ", "pub type ", "pub static ", "pub mod ", "pub use ")):
                return f"public API change in {path}"

    if path.endswith((".ts", ".tsx")):
        for line in content.splitlines():
            line_str = line.strip()
            if line_str.startswith(("export ", "export default")):
                return f"exported TypeScript API change in {path}"

    return None


def compute_symbol_selection(meta, changed, scope, pkg_sel, diff_content=None, graph_data=None,
                             enforce=False, include_trait_impls=True, failing_tests=None, root=None):
    """Compute symbol-level test selection, shadow comparison diff, and fallback status."""
    mode = "enforce" if enforce else "shadow"
    failing_tests = failing_tests or []

    if pkg_sel["all"]:
        return {
            "mode": mode,
            "fallback": True,
            "fallback_reason": pkg_sel["all_reason"],
            "selected_tests": [],
            "selected_packages": sorted(scope),
            "shadow_diff": None,
        }

    for path in changed:
        reason = check_symbol_fallback(path, diff_content, root=root)
        if reason:
            return {
                "mode": mode,
                "fallback": True,
                "fallback_reason": reason,
                "selected_tests": [],
                "selected_packages": sorted([p for p, v in pkg_sel["packages"].items() if v["selected"]]),
                "shadow_diff": None,
            }

    graph_data = graph_data or {}
    callers = graph_data.get("callers", {})
    trait_impls = graph_data.get("trait_impls", {})
    test_packages = graph_data.get("test_packages", {})
    package_tests = graph_data.get("package_tests", {})

    selected_tests = set()
    selected_packages = set()

    changed_symbols = list(graph_data.get("changed_symbols", []))
    if not changed_symbols and diff_content:
        for path, text in diff_content.items():
            for line in text.splitlines():
                line = line.strip()
                if line.startswith("fn ") or " fn " in line:
                    parts = line.split("fn ", 1)[1].split("(", 1)[0].strip()
                    changed_symbols.append(parts)

    for sym in changed_symbols:
        for t in callers.get(sym, []):
            selected_tests.add(t)
            if t in test_packages:
                selected_packages.add(test_packages[t])
        if include_trait_impls:
            for im in trait_impls.get(sym, []):
                for t in callers.get(im, []):
                    selected_tests.add(t)
                    if t in test_packages:
                        selected_packages.add(test_packages[t])

    if not selected_tests and changed:
        return {
            "mode": mode,
            "fallback": True,
            "fallback_reason": "rust-analyzer could not place changed symbols into test graph",
            "selected_tests": [],
            "selected_packages": sorted([p for p, v in pkg_sel["packages"].items() if v["selected"]]),
            "shadow_diff": None,
        }

    pkg_test_count = sum(len(package_tests.get(p, [])) for p, v in pkg_sel["packages"].items() if v["selected"])
    missed = [f for f in failing_tests if f not in selected_tests]

    return {
        "mode": mode,
        "fallback": False,
        "fallback_reason": None,
        "selected_tests": sorted(selected_tests),
        "selected_packages": sorted(selected_packages),
        "shadow_diff": {
            "package_test_count": pkg_test_count,
            "symbol_test_count": len(selected_tests),
            "misses": sorted(missed),
        },
    }


def selection(meta, changed, scope, readers, docs=None, nodes=None, symbol_options=None):
    """Which packages in `scope` a change reaches, and why, for every package.

    Returns {"all": bool, "all_reason": str, "packages": {name: {"selected": bool, "reason": str}}, "lanes": [...], "symbol_selection": {...}}.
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

    # Reverse edges: who depends on whom. Cargo edges come from the manifests, the `builds` list and the `bun` list
    # are declared next to the code, and a bun package depends on the package.json packages it names.
    rdeps = {name: set() for name in dirs}
    by_node_name = {n["name"]: nid for nid, n in nodes.items()}
    for p in pkgs.values():
        ci = (p.get("metadata") or {}).get("ci", {})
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

    reader_pkgs = {}
    for path in readers:
        o = owner(dirs, path)
        if o:
            reader_pkgs.setdefault(o, path)

    def everything(reason):
        return {
            "all": True,
            "all_reason": reason,
            "packages": {n: {"selected": True, "reason": reason} for n in sorted(scope)},
            "lanes": [],
            "symbol_selection": {
                "mode": (symbol_options or {}).get("mode", "shadow"),
                "fallback": True,
                "fallback_reason": reason,
                "selected_tests": [],
                "selected_packages": sorted(scope),
                "shadow_diff": None,
            },
        }

    seeds, lanes = {}, []
    for path in changed:
        o = owner(dirs, path)
        if o and not path.endswith("Cargo.lock"):
            seeds.setdefault(o, []).append(path)
            continue
        if path.startswith(LANES):
            lanes.append(path)
            continue
        if is_document(path, docs):
            # A document outside every package: only an include_str! reader can see it.
            for r, via in reader_pkgs.items():
                seeds.setdefault(r, []).append(f"{path} (a document {r} embeds, through {via})")
            continue
        return everything(f"{path} sits in no package, lane or document the graph can place, so it can affect any test")

    why = {}  # name -> (parent or None, the changed seed that reached it)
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
        else:
            packages[n] = {
                "selected": False,
                "reason": "no file changed in it, and nothing it depends on changed",
            }
    res = {"all": False, "all_reason": "", "packages": packages, "lanes": sorted(lanes)}
    opts = symbol_options or {}
    res["symbol_selection"] = compute_symbol_selection(
        meta,
        changed,
        scope,
        res,
        diff_content=opts.get("diff_content"),
        graph_data=opts.get("graph_data"),
        enforce=opts.get("enforce", False),
        include_trait_impls=opts.get("include_trait_impls", True),
        failing_tests=opts.get("failing_tests"),
        root=root,
    )
    return res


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
    declared `builds` or `bun` names that name nothing."""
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
    problems = check_builds(meta3, nodes)
    assert any("no-such-package" in b for b in problems) and any("no-such-bun" in b for b in problems), problems

    # Symbol-level selection (ci-merge-runs-select-by-symbol-graph)
    sym_graph = {
        "callers": {
            "leaf::private_fn": ["test_leaf_private"],
            "mid::MyGreeter::greet": ["test_mid_greet"],
            "leaf::Greeter::greet": ["test_top_caller"],
        },
        "trait_impls": {
            "leaf::Greeter::greet": ["mid::MyGreeter::greet"],
        },
        "test_packages": {
            "test_leaf_private": "leaf",
            "test_leaf_other": "leaf",
            "test_mid_greet": "mid",
            "test_top_caller": "top",
        },
        "package_tests": {
            "leaf": ["test_leaf_private", "test_leaf_1", "test_leaf_2", "test_leaf_3"],
            "mid": ["test_mid_greet"],
            "top": ["test_top_caller"],
        },
    }

    # 1. A change to one private function runs only the tests that call it, and shows test count against package selection
    sym_sel = selection(meta, ["crates/leaf/src/lib.rs"], scope, readers, nodes=nodes,
                        symbol_options={
                            "diff_content": {"crates/leaf/src/lib.rs": "fn private_fn() { 42 }"},
                            "graph_data": {**sym_graph, "changed_symbols": ["leaf::private_fn"]},
                        })["symbol_selection"]
    assert not sym_sel["fallback"]
    assert sym_sel["selected_tests"] == ["test_leaf_private"], sym_sel
    assert sym_sel["selected_packages"] == ["leaf"]
    assert sym_sel["shadow_diff"]["symbol_test_count"] == 1
    assert sym_sel["shadow_diff"]["package_test_count"] > 1
    assert sym_sel["shadow_diff"]["misses"] == []

    # 2. A change to a public trait method runs the tests of every crate that implements or calls it
    sym_sel_trait = selection(meta, ["crates/leaf/src/lib.rs"], scope, readers, nodes=nodes,
                              symbol_options={
                                  "diff_content": {"crates/leaf/src/lib.rs": "fn greet(&self);"},
                                  "graph_data": {**sym_graph, "changed_symbols": ["leaf::Greeter::greet"]},
                              })["symbol_selection"]
    assert not sym_sel_trait["fallback"]
    assert "test_mid_greet" in sym_sel_trait["selected_tests"]
    assert "test_top_caller" in sym_sel_trait["selected_tests"]
    assert "mid" in sym_sel_trait["selected_packages"]
    assert "top" in sym_sel_trait["selected_packages"]

    # 3. Defeat run: break a test reached only through a trait impl in another crate, and show symbol selection catches it;
    # then drop trait-impl edges and show the shadow report names the miss.
    sym_sel_normal = selection(meta, ["crates/leaf/src/lib.rs"], scope, readers, nodes=nodes,
                               symbol_options={
                                   "diff_content": {"crates/leaf/src/lib.rs": "fn greet(&self);"},
                                   "graph_data": {**sym_graph, "changed_symbols": ["leaf::Greeter::greet"]},
                                   "include_trait_impls": True,
                                   "failing_tests": ["test_mid_greet"],
                               })["symbol_selection"]
    assert sym_sel_normal["shadow_diff"]["misses"] == []

    sym_sel_defeat = selection(meta, ["crates/leaf/src/lib.rs"], scope, readers, nodes=nodes,
                               symbol_options={
                                   "diff_content": {"crates/leaf/src/lib.rs": "fn greet(&self);"},
                                   "graph_data": {**sym_graph, "changed_symbols": ["leaf::Greeter::greet"]},
                                   "include_trait_impls": False,
                                   "failing_tests": ["test_mid_greet"],
                               })["symbol_selection"]
    assert sym_sel_defeat["shadow_diff"]["misses"] == ["test_mid_greet"]

    # 4. A macro change falls back to the package set, and the run record says why
    macro_sel = selection(meta, ["crates/leaf/src/lib.rs"], scope, readers, nodes=nodes,
                          symbol_options={
                              "diff_content": {"crates/leaf/src/lib.rs": "macro_rules! my_macro { () => {} }"},
                          })["symbol_selection"]
    assert macro_sel["fallback"]
    assert "macro change in crates/leaf/src/lib.rs" in macro_sel["fallback_reason"], macro_sel
    assert macro_sel["selected_packages"] == ["mid", "top"]

    # 5. build.rs, cfg, include_str!, generic/trait signatures, public API changes fall back
    for path, code in [
        ("crates/leaf/build.rs", "fn main() {}"),
        ("crates/leaf/src/lib.rs", "#[cfg(feature = \"foo\")]\nfn x() {}"),
        ("crates/leaf/src/lib.rs", "let _ = include_str!(\"x\");"),
        ("crates/leaf/src/lib.rs", "pub trait MyTrait {}"),
        ("crates/leaf/src/lib.rs", "pub fn public_api() {}"),
        ("web/src/app.ts", "export function app() {}"),
    ]:
        f_sel = selection(meta, [path], scope, readers, nodes=nodes,
                          symbol_options={"diff_content": {path: code}})["symbol_selection"]
        assert f_sel["fallback"], (path, code)
        assert f_sel["fallback_reason"] is not None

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
    a = ap.parse_args()
    if a.selftest:
        selftest()
        return
    meta = json.load(open(a.metadata)) if a.metadata else None
    nodes = None
    if a.nodes:
        paths = [l.strip() for l in open(a.nodes) if l.strip()]
        nodes = load_nodes(meta["workspace_root"], paths)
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
        if "symbol_selection" in sel:
            record["symbol_selection"] = sel["symbol_selection"]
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

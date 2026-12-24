#!/usr/bin/env python3
"""Fail when a Cargo path dependency crosses a product boundary without permission.

A product is a top-level directory. A package at the root of that directory belongs
to it too. The repository root is "core". A crate under crates/ belongs to the product
that the [crates] table of scripts/product-deps.toml names for it. Every crate
directory under crates/ must be named there.

A dependency written as `name = { workspace = true }` is resolved through the
workspace root's [workspace.dependencies] table. The link belongs to the crate that
inherits it, not to the workspace root.

Usage: check-product-deps.py [--root DIR] [--selftest]
"""
import os
import sys
import tempfile
import tomllib

SKIP_DIRS = {"target", "node_modules", ".git", "~", ".agents"}
DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")
CRATES = "crates"


def rel_parts(root, path):
    rel = os.path.relpath(os.path.realpath(path), os.path.realpath(root))
    if rel == ".." or rel.startswith(".." + os.sep):
        return None
    return rel.split(os.sep)


def product_of(root, path, crate_map):
    """The product of a manifest or of a package's directory. Both spellings of one package give one answer."""
    if os.path.basename(path) == "Cargo.toml":
        path = os.path.dirname(path)
    parts = rel_parts(root, path)
    if parts is None:
        return None
    if parts == [os.curdir]:
        return "core"
    if parts[0] == CRATES:
        return crate_map.get(parts[1], "core") if len(parts) > 1 else "core"
    return parts[0]


def manifests(root):
    for base, dirs, files in os.walk(root):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        if "Cargo.toml" in files:
            yield os.path.join(base, "Cargo.toml")


def load(path):
    with open(path, "rb") as fh:
        return tomllib.load(fh)


def workspace_root(root, manifest_dir):
    """Return (dir, doc) of the nearest manifest at or above manifest_dir with [workspace]."""
    here = os.path.realpath(manifest_dir)
    top = os.path.realpath(root)
    while True:
        candidate = os.path.join(here, "Cargo.toml")
        if os.path.isfile(candidate):
            doc = load(candidate)
            if "workspace" in doc:
                return here, doc
        if here == top or os.path.dirname(here) == here:
            return None, None
        here = os.path.dirname(here)


def member_tables(doc):
    tables = [doc.get(t, {}) for t in DEP_TABLES]
    for target in doc.get("target", {}).values():
        tables.extend(target.get(t, {}) for t in DEP_TABLES)
    return tables


def path_deps(root, manifest, doc):
    """Yield (name, path as written, absolute target) for each path dependency of a crate."""
    base = os.path.dirname(manifest)
    ws_dir = ws_deps = None
    for table in member_tables(doc):
        for name, spec in table.items():
            if not isinstance(spec, dict):
                continue
            if "path" in spec:
                yield name, spec["path"], os.path.normpath(os.path.join(base, spec["path"]))
            elif spec.get("workspace") is True:
                if ws_deps is None:
                    ws_dir, ws_doc = workspace_root(root, base)
                    ws_deps = (ws_doc or {}).get("workspace", {}).get("dependencies", {})
                inherited = ws_deps.get(name)
                if isinstance(inherited, dict) and "path" in inherited:
                    rel = inherited["path"]
                    yield name, rel, os.path.normpath(os.path.join(ws_dir, rel))


def check(root):
    allow_file = os.path.join(root, "scripts", "product-deps.toml")
    config = load(allow_file) if os.path.isfile(allow_file) else {}
    allow = config.get("allow", {})
    crate_map = config.get("crates", {})
    errors = []
    crates_dir = os.path.join(root, CRATES)
    if os.path.isdir(crates_dir):
        for name in sorted(os.listdir(crates_dir)):
            if os.path.isfile(os.path.join(crates_dir, name, "Cargo.toml")) and name not in crate_map:
                errors.append(f"crates/{name}: no product named for it in [crates] of scripts/product-deps.toml")
    for manifest in manifests(root):
        doc = load(manifest)
        where = os.path.relpath(manifest, root)
        owner = product_of(root, manifest, crate_map)
        ws_deps = doc.get("workspace", {}).get("dependencies", {})
        for name, spec in ws_deps.items():
            if isinstance(spec, dict) and "path" in spec:
                target = os.path.join(os.path.dirname(manifest), spec["path"])
                if product_of(root, target, crate_map) is None:
                    errors.append(f"{where}: dependency '{name}' points outside the repository ({spec['path']})")
        for name, rel, target in path_deps(root, manifest, doc):
            dest = product_of(root, target, crate_map)
            if dest is None:
                errors.append(f"{where}: dependency '{name}' points outside the repository ({rel})")
            elif dest != owner and dest not in allow.get(owner, []):
                errors.append(f"{where}: product '{owner}' links '{name}' from product '{dest}' ({rel})")
    return errors


def defeat_selftest():
    """Defeat runs: the real manifests and allow list pass. With "flow" deleted from the ctl allow row the lint
    must exit non-zero and name forge-flow or forge-flow-model. With "contextctl" deleted from the melt row it
    must exit non-zero and name contextctl (melt-flow's link to it, feature contextctl-library-for-products)."""
    import shutil
    import subprocess

    repo = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
    with tempfile.TemporaryDirectory() as tmp:
        for manifest in manifests(repo):
            dest = os.path.join(tmp, os.path.relpath(manifest, repo))
            os.makedirs(os.path.dirname(dest), exist_ok=True)
            shutil.copyfile(manifest, dest)
        allow_copy = os.path.join(tmp, "scripts", "product-deps.toml")
        os.makedirs(os.path.dirname(allow_copy), exist_ok=True)
        shutil.copyfile(os.path.join(repo, "scripts", "product-deps.toml"), allow_copy)
        original = open(allow_copy).read()
        me = os.path.realpath(__file__)

        def run():
            return subprocess.run([sys.executable, me, "--root", tmp], capture_output=True, text=True)

        def without(row, entry, replacement):
            """The allow file with `entry` dropped from the `row` row. The row must name it exactly once."""
            lines = original.splitlines(keepends=True)
            hits = [i for i, line in enumerate(lines)
                    if line.startswith(row + " =") and f'"{entry}"' in line]
            assert len(hits) == 1, f"the {row} allow row must name {entry} exactly once"
            lines[hits[0]] = replacement
            with open(allow_copy, "w") as fh:
                fh.writelines(lines)

        done = run()
        assert done.returncode == 0, "the repository's manifests must pass on the copy:\n" + done.stdout
        without("ctl", "flow", "ctl = []\n")
        done = run()
        assert done.returncode != 0, "ctl without the flow entry must fail the lint"
        assert "forge-flow" in done.stdout, "the failure must name forge-flow or forge-flow-model:\n" + done.stdout
        without("melt", "contextctl", 'melt = ["wham", "anomaly", "ccsd", "fastenv", "studio", "flow"]\n')
        done = run()
        assert done.returncode != 0, "melt without the contextctl entry must fail the lint"
        assert "links 'contextctl' from product 'contextctl'" in done.stdout and "melt" in done.stdout, \
            "the failure must name melt-flow's link to contextctl:\n" + done.stdout
        assert "melt-flow" in done.stdout, "the failure must name melt-flow:\n" + done.stdout


def selftest():
    with tempfile.TemporaryDirectory() as tmp:
        def write(rel, text):
            path = os.path.join(tmp, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as fh:
                fh.write(text)

        def remove(rel):
            os.remove(os.path.join(tmp, rel))

        write("melt/crates/a/Cargo.toml", '[package]\nname="a"\n[dependencies]\nb={path="../b"}\n')
        write("melt/crates/b/Cargo.toml", '[package]\nname="b"\n')
        write("wham/crates/w/Cargo.toml", '[package]\nname="w"\n')
        write("scripts/product-deps.toml", '[allow]\nmelt=["wham"]\n')
        assert check(tmp) == [], "same-product dependency must pass"
        write("melt/crates/a/Cargo.toml", '[package]\nname="a"\n[dependencies]\nw={path="../../../wham/crates/w"}\n')
        assert check(tmp) == [], "allowed cross-product dependency must pass"
        write("ccsd/crates/c/Cargo.toml", '[package]\nname="c"\n[dependencies]\nb={path="../../../melt/crates/b"}\n')
        errs = check(tmp)
        assert len(errs) == 1 and "ccsd" in errs[0], "unlisted dependency must fail"
        write("ccsd/crates/c/Cargo.toml", '[package]\nname="c"\n[target.x.dependencies]\nb={path="../../../melt/crates/b"}\n')
        assert len(check(tmp)) == 1, "target-specific dependency must fail"
        remove("ccsd/crates/c/Cargo.toml")
        assert check(tmp) == [], "removing the unlisted dependency must pass again"

        # The crates/ split: each crate directory names its product.
        crates_map = '[crates]\nalpha-db="core"\nalpha-cli="core"\nsharp="sharp"\nfastenv="fastenv"\n'
        write("crates/alpha-db/Cargo.toml", '[package]\nname="alpha-db"\n')
        write("crates/alpha-cli/Cargo.toml", '[package]\nname="alpha-cli"\n[dependencies]\nalpha-db={path="../alpha-db"}\n')
        write("crates/sharp/Cargo.toml", '[package]\nname="sharp"\n')
        write("crates/fastenv/Cargo.toml", '[package]\nname="fastenv"\n')
        write("scripts/product-deps.toml", '[allow]\nmelt=["wham"]\n' + crates_map)
        assert check(tmp) == [], "links inside the core product must pass"
        write("crates/stray/Cargo.toml", '[package]\nname="stray"\n')
        errs = check(tmp)
        assert len(errs) == 1 and "crates/stray" in errs[0], "a crate with no product named must fail"
        remove("crates/stray/Cargo.toml")
        write("crates/sharp/Cargo.toml", '[package]\nname="sharp"\n[dev-dependencies]\nalpha-db={path="../alpha-db"}\n')
        errs = check(tmp)
        assert len(errs) == 1 and "'sharp' links 'alpha-db' from product 'core'" in errs[0], \
            "an unlisted link between crates/ products must fail"
        write("scripts/product-deps.toml", '[allow]\nmelt=["wham"]\nsharp=["core"]\n' + crates_map)
        assert check(tmp) == [], "a listed link between crates/ products must pass"
        write("crates/fastenv/Cargo.toml", '[package]\nname="fastenv"\n[dependencies]\nsharp={path="../sharp"}\n')
        errs = check(tmp)
        assert len(errs) == 1 and "'fastenv' links 'sharp'" in errs[0], "an allowance is per product, not shared"

        # Workspace inheritance: the link belongs to the crate that inherits it.
        write("crates/fastenv/Cargo.toml", '[package]\nname="fastenv"\n')
        write("Cargo.toml", '[workspace]\nmembers=["crates/*"]\n[workspace.dependencies]\n'
                            'sharp={path="crates/sharp"}\nalpha-db={path="crates/alpha-db"}\n')
        assert check(tmp) == [], "workspace.dependencies alone links nothing"
        write("crates/fastenv/Cargo.toml", '[package]\nname="fastenv"\n[dependencies]\nsharp.workspace=true\n')
        errs = check(tmp)
        assert len(errs) == 1 and "crates/fastenv" in errs[0] and "'fastenv' links 'sharp'" in errs[0], \
            "an inherited workspace dependency must be checked as a link"
        write("crates/fastenv/Cargo.toml", '[package]\nname="fastenv"\n[target.x.build-dependencies]\nalpha-db={workspace=true}\n')
        assert len(check(tmp)) == 1, "an inherited target-specific dependency must be checked"
        write("crates/fastenv/Cargo.toml", '[package]\nname="fastenv"\n')
        write("Cargo.toml", '[workspace]\n[workspace.dependencies]\nx={path="../outside"}\n')
        errs = check(tmp)
        assert len(errs) == 1 and "outside the repository" in errs[0], "a workspace path outside the repository must fail"

        # A top-level product links a crate under crates/ (flow-crates-move-to-shared-crates): one error
        # without the allow row, none with it.
        write("Cargo.toml", '[workspace]\n')
        write("crates/sharp/Cargo.toml", '[package]\nname="sharp"\n')
        write("crates/fastenv/Cargo.toml", '[package]\nname="fastenv"\n')
        write("crates/engine/Cargo.toml", '[package]\nname="engine"\n')
        write("tool/crates/t/Cargo.toml", '[package]\nname="t"\n[dependencies]\nengine={path="../../../crates/engine"}\n')
        engine_map = '[crates]\nalpha-db="core"\nalpha-cli="core"\nsharp="sharp"\nfastenv="fastenv"\nengine="engine"\n'
        write("scripts/product-deps.toml", '[allow]\nmelt=["wham"]\n' + engine_map)
        errs = check(tmp)
        assert len(errs) == 1 and "product 'tool' links 'engine' from product 'engine'" in errs[0], \
            f"a top-level product linking a crates/ product with no allow row must fail: {errs}"
        write("scripts/product-deps.toml", '[allow]\nmelt=["wham"]\ntool=["engine"]\n' + engine_map)
        assert check(tmp) == [], "the same link with an allow row must pass"
    defeat_selftest()
    print("SELFTEST PASS  same-product and listed links pass; unlisted, target-specific, inherited, "
          "and unmapped-crate links fail.")


if __name__ == "__main__":
    args = sys.argv[1:]
    if "--selftest" in args:
        selftest()
        sys.exit(0)
    root = args[args.index("--root") + 1] if "--root" in args else os.getcwd()
    errors = check(root)
    if errors:
        print(f"FAIL  {len(errors)} product boundary violation(s):")
        for e in errors:
            print("  - " + e)
        sys.exit(1)
    print("PASS  no Cargo path dependency crosses a product boundary without permission.")

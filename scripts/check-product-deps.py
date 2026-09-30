#!/usr/bin/env python3
"""Fail when a Cargo path dependency crosses a product boundary without permission.

Usage: check-product-deps.py [--root DIR] [--selftest]
"""
import os
import sys
import tempfile
import tomllib

SKIP_DIRS = {"target", "node_modules", ".git", "~", ".agents"}
DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


def product_of(root, path):
    rel = os.path.relpath(os.path.realpath(path), os.path.realpath(root))
    if rel.startswith(".."):
        return None
    if os.sep not in rel:
        return "core"
    top = rel.split(os.sep)[0]
    return "core" if top == "crates" else top


def manifests(root):
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
        if "Cargo.toml" in files:
            yield os.path.join(base, "Cargo.toml")


def path_deps(doc):
    tables = [doc.get(t, {}) for t in DEP_TABLES]
    ws = doc.get("workspace", {})
    tables.append(ws.get("dependencies", {}))
    for target in doc.get("target", {}).values():
        tables.extend(target.get(t, {}) for t in DEP_TABLES)
    for table in tables:
        for name, spec in table.items():
            if isinstance(spec, dict) and "path" in spec:
                yield name, spec["path"]


def check(root):
    allow_file = os.path.join(root, "scripts", "product-deps.toml")
    allow = {}
    if os.path.isfile(allow_file):
        with open(allow_file, "rb") as fh:
            allow = tomllib.load(fh).get("allow", {})
    errors = []
    for manifest in manifests(root):
        with open(manifest, "rb") as fh:
            doc = tomllib.load(fh)
        owner = product_of(root, manifest)
        for name, rel in path_deps(doc):
            target = os.path.normpath(os.path.join(os.path.dirname(manifest), rel))
            dest = product_of(root, target)
            where = os.path.relpath(manifest, root)
            if dest is None:
                errors.append(f"{where}: dependency '{name}' points outside the repository ({rel})")
            elif dest != owner and dest not in allow.get(owner, []):
                errors.append(f"{where}: product '{owner}' links '{name}' from product '{dest}' ({rel})")
    return errors


def selftest():
    with tempfile.TemporaryDirectory() as tmp:
        def write(rel, text):
            path = os.path.join(tmp, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as fh:
                fh.write(text)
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
        write("Cargo.toml", '[workspace.dependencies]\nx={path="crates/x"}\n')
        write("crates/x/Cargo.toml", '[package]\nname="x"\n')
        assert len(check(tmp)) == 1, "root workspace manifest must count as core"
    print("SELFTEST PASS  same-product and allowed links pass; unlisted and target-specific links fail.")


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

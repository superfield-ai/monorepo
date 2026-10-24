#!/usr/bin/env python3
"""Enforce the licensing policy in LICENSE.md.

Policy: `platform/` and `blueprint/` are proprietary and must never be
published. Every other Cargo package and package.json declares `MIT OR Apache-2.0`.

Usage: check-licenses.py [--root DIR] [--selftest]
"""
import json
import os
import sys
import tempfile
import tomllib

OPEN = "MIT OR Apache-2.0"
# Proprietary products: no declared license, never publishable, a notice file each.
PROPRIETARY = ("platform", "blueprint")
# .forge-tmp is forgectl's scratch space inside a checkout (bunx caches and test
# temp files), never a product.
SKIP_DIRS = {"target", "node_modules", ".git", "~", ".agents", ".forge-tmp"}
# Manifests under these directories are test inputs, not products.
FIXTURE_DIRS = {"tests", "fixtures", "scenarios", "e2e"}


def walk(root, name):
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS | FIXTURE_DIRS]
        if name in files:
            yield os.path.join(base, name)


def product_of(root, path):
    rel = os.path.relpath(path, root)
    top = rel.split(os.sep)[0]
    return top if os.sep in rel and top != "crates" else "core"


def load(path):
    with open(path, "rb") as fh:
        return tomllib.load(fh)


def workspace_license(root, manifest):
    """License from the nearest enclosing [workspace.package], or None."""
    cur = os.path.dirname(manifest)
    while True:
        candidate = os.path.join(cur, "Cargo.toml")
        if os.path.isfile(candidate) and candidate != manifest:
            ws = load(candidate).get("workspace")
            if ws is not None:
                return ws.get("package", {}).get("license")
        if os.path.realpath(cur) == os.path.realpath(root):
            return None
        cur = os.path.dirname(cur)


def check(root):
    errors = []
    for manifest in walk(root, "Cargo.toml"):
        doc = load(manifest)
        pkg = doc.get("package")
        where = os.path.relpath(manifest, root)
        owner = product_of(root, manifest)
        if pkg is not None:
            lic = pkg.get("license")
            if isinstance(lic, dict) and lic.get("workspace"):
                lic = workspace_license(root, manifest)
            if owner in PROPRIETARY:
                if lic is not None:
                    errors.append(f"{where}: {owner} is proprietary and must not declare a license ('{lic}')")
                if pkg.get("publish") is not False:
                    errors.append(f"{where}: {owner} packages must set publish = false")
            elif lic != OPEN:
                errors.append(f"{where}: license is '{lic}', expected '{OPEN}'")
        ws_lic = doc.get("workspace", {}).get("package", {}).get("license")
        if ws_lic is not None and owner not in PROPRIETARY and ws_lic != OPEN:
            errors.append(f"{where}: [workspace.package] license is '{ws_lic}', expected '{OPEN}'")
    for manifest in walk(root, "package.json"):
        where = os.path.relpath(manifest, root)
        owner = product_of(root, manifest)
        with open(manifest) as fh:
            lic = json.load(fh).get("license")
        if owner == "blueprint":
            if lic is not None:
                errors.append(f"{where}: blueprint is proprietary and must not declare a license ('{lic}')")
            continue
        if owner == "platform":
            continue
        if lic != OPEN:
            errors.append(f"{where}: license is '{lic}', expected '{OPEN}'")
    for needed in ("LICENSE-MIT", "LICENSE-APACHE", "LICENSE.md") + tuple(f"{p}/LICENSE" for p in PROPRIETARY):
        if not os.path.isfile(os.path.join(root, needed)):
            errors.append(f"missing required file {needed}")
    return errors


def selftest():
    with tempfile.TemporaryDirectory() as tmp:
        def write(rel, text):
            path = os.path.join(tmp, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as fh:
                fh.write(text)
        for f in ("LICENSE-MIT", "LICENSE-APACHE", "LICENSE.md", "platform/LICENSE", "blueprint/LICENSE"):
            write(f, "x")
        write("Cargo.toml", f'[workspace]\nmembers=["crates/a"]\n[workspace.package]\nlicense="{OPEN}"\n')
        write("crates/a/Cargo.toml", '[package]\nname="a"\nlicense.workspace=true\n')
        write("melt/Cargo.toml", f'[package]\nname="m"\nlicense="{OPEN}"\n')
        write("platform/Cargo.toml", '[package]\nname="p"\npublish=false\n')
        assert check(tmp) == [], check(tmp)
        write("melt/Cargo.toml", '[package]\nname="m"\nlicense="Apache-2.0"\n')
        assert len(check(tmp)) == 1, "single-license open package must fail"
        write("melt/Cargo.toml", f'[package]\nname="m"\nlicense="{OPEN}"\n')
        write("platform/Cargo.toml", f'[package]\nname="p"\nlicense="{OPEN}"\npublish=false\n')
        assert len(check(tmp)) == 1, "licensed platform must fail"
        write("platform/Cargo.toml", '[package]\nname="p"\n')
        assert len(check(tmp)) == 1, "publishable platform must fail"
        write("platform/Cargo.toml", '[package]\nname="p"\npublish=false\n')
        write("blueprint/web/package.json", f'{{"license":"{OPEN}"}}')
        assert len(check(tmp)) == 1, "licensed blueprint package.json must fail"
        write("blueprint/web/package.json", '{"name":"b"}')
        write("blueprint/Cargo.toml", f'[package]\nname="b"\nlicense="{OPEN}"\npublish=false\n')
        assert len(check(tmp)) == 1, "licensed blueprint package must fail"
        os.remove(os.path.join(tmp, "blueprint/Cargo.toml"))
        os.remove(os.path.join(tmp, "blueprint/LICENSE"))
        assert len(check(tmp)) == 1, "missing blueprint/LICENSE must fail"
        write("blueprint/LICENSE", "x")
        write("crates/a/tests/fixtures/x/Cargo.toml", '[package]\nname="fx"\n')
        assert check(tmp) == [], "fixture manifests must be exempt"
        write(".forge-tmp/bunx-1-prettier/package.json", '{"name":"scratch"}')
        assert check(tmp) == [], "forgectl scratch under .forge-tmp must be exempt"
        write("studio/package.json", '{"name":"s"}')
        assert len(check(tmp)) == 1, "unlicensed package.json must fail"
        write("studio/package.json", f'{{"license":"{OPEN}"}}')
        os.remove(os.path.join(tmp, "LICENSE-MIT"))
        assert len(check(tmp)) == 1, "missing license file must fail"
    print("SELFTEST PASS  open packages need the dual license; platform and blueprint must stay unlicensed and unpublishable.")


if __name__ == "__main__":
    args = sys.argv[1:]
    if "--selftest" in args:
        selftest()
        sys.exit(0)
    root = args[args.index("--root") + 1] if "--root" in args else os.getcwd()
    errs = check(root)
    if errs:
        print(f"FAIL  {len(errs)} license violation(s):")
        for e in errs:
            print("  - " + e)
        sys.exit(1)
    print("PASS  every package follows the licensing policy.")

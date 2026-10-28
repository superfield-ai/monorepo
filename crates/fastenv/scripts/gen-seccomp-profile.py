#!/usr/bin/env python3
"""Generate the launcher's default seccomp allow list from the vendored moby profile.

The list moved from melt-runtime into fastenv with the launcher (feature fastenv-launcher-from-melt).
melt-runtime's legacy launcher installs it through fastenv::launcher::seccomp.

Usage, from the repository root:
    python3 crates/fastenv/scripts/gen-seccomp-profile.py            # rewrite src/launcher/seccomp_profile.rs
    python3 crates/fastenv/scripts/gen-seccomp-profile.py --check    # fail if the file differs from the output
    python3 crates/fastenv/scripts/gen-seccomp-profile.py --selftest # prove --check catches a hand edit
    python3 crates/fastenv/scripts/gen-seccomp-profile.py --refresh-numbers --tables DIR   # by hand only

Inputs, both vendored and SHA-256 pinned below, so --check reads no cargo registry and no network:
  - crates/fastenv/seccomp/moby-default.json, a copy of
    https://github.com/moby/profiles/blob/6fe7deb1b9fb7c0397a4593480d7d22b9ee8caef/seccomp/default.json
    (Apache-2.0).
  - crates/fastenv/seccomp/syscall-numbers.json, the syscall numbers for x86_64 and aarch64.
    --refresh-numbers rewrites it from seccompiler's generated tables (src/syscall_table/ in the
    seccompiler crate source, given as --tables DIR) plus the four Linux 6.13 *xattrat calls, and prints
    the new SHA-256 to pin here. It is run by hand, never by CI.

The output goes through rustfmt, so it matches what `cargo fmt` leaves. The rules for what is taken
from the profile are in melt/docs/design/runtime.md, section Seccomp, and in
crates/fastenv/docs/service-seam.md, "Launcher moved from Melt, as implemented".
"""
import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.realpath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
CRATE = os.path.join(ROOT, "crates", "fastenv")
PROFILE = os.path.join(CRATE, "seccomp", "moby-default.json")
OUT = os.path.join(CRATE, "src", "launcher", "seccomp_profile.rs")
PROFILE_URL = "https://github.com/moby/profiles/blob/6fe7deb1b9fb7c0397a4593480d7d22b9ee8caef/seccomp/default.json"
PROFILE_SHA256 = "6416b47770785a41ac59073cdc77d9fe98517df2799dc83ef207e622de3053f6"
NUMBERS = os.path.join(CRATE, "seccomp", "syscall-numbers.json")
NUMBERS_SHA256 = "c164fc0f52beb15de63a7e3bd559d56a09854c0a05b485ddb0efa531b5f6d663"
NUMBERS_SOURCE = (
    "seccompiler 0.5.0, src/syscall_table/x86_64.rs and aarch64.rs, plus setxattrat, getxattrat, "
    "listxattrat, and removexattrat (Linux 6.13, 463 to 466)"
)

# The four *xattrat calls of Linux 6.13 have the same numbers on x86_64 and in the generic table that
# aarch64 uses. seccompiler 0.5's tables predate them.
LATE = {"setxattrat": 463, "getxattrat": 464, "listxattrat": 465, "removexattrat": 466}

# Rust target_arch, and the names moby's profile uses for it.
ARCHES = [("x86_64", ["amd64"]), ("aarch64", ["arm64"])]

# These carry conditions, so seccomp.rs writes their rules by hand.
CONDITIONAL = {"socket", "personality", "clone", "clone3"}


def fail(msg):
    print(f"gen-seccomp-profile: {msg}", file=sys.stderr)
    sys.exit(1)


def pinned(path, sha):
    with open(path, "rb") as fh:
        raw = fh.read()
    digest = hashlib.sha256(raw).hexdigest()
    if digest != sha:
        fail(f"{path} has sha256 {digest}, not the pinned {sha}")
    return json.loads(raw)


def read_tables(tables_dir):
    out = {}
    for arch, _ in ARCHES:
        path = os.path.join(tables_dir, f"{arch}.rs")
        with open(path) as fh:
            t = {n: int(v) for n, v in re.findall(r'\("(\w+)", (\d+)\)', fh.read())}
        if not t:
            fail(f"no syscall numbers found in {path}")
        for n, v in LATE.items():
            t.setdefault(n, v)
        out[arch] = dict(sorted(t.items()))
    return out


def refresh_numbers(tables_dir):
    doc = {"source": NUMBERS_SOURCE, **read_tables(tables_dir)}
    text = json.dumps(doc, indent=1, sort_keys=True) + "\n"
    with open(NUMBERS, "w") as fh:
        fh.write(text)
    digest = hashlib.sha256(text.encode()).hexdigest()
    print(f"wrote {os.path.relpath(NUMBERS, ROOT)}, sha256 {digest}")
    print("pin it: set NUMBERS_SHA256 in this script, and the hash in melt/docs/design/runtime.md")


def generate(profile, numbers):
    groups = profile["syscalls"]
    main = groups[0]
    if main["action"] != "SCMP_ACT_ALLOW" or main.get("args") or main.get("includes") or main.get("excludes"):
        fail("the profile's first group is no longer the unconditional allow group")
    kernel48 = [n for g in groups if g.get("includes") == {"minKernel": "4.8"} for n in g["names"]]
    chroot = [n for g in groups if g.get("includes", {}).get("caps") == ["CAP_SYS_CHROOT"] for n in g["names"]]
    if CONDITIONAL & set(main["names"] + kernel48 + chroot):
        fail("a conditional call appears in an unconditional group")

    lists = []
    for arch, tags in ARCHES:
        for_arch = [
            n
            for g in groups
            if set(g.get("includes", {}).get("arches", [])) & set(tags)
            and not g.get("includes", {}).get("caps")
            and not g.get("args")
            for n in g["names"]
        ]
        wanted = sorted(set(main["names"] + kernel48 + chroot + for_arch))
        nums = numbers[arch]
        rows = "\n".join(f'    ("{n}", {nums[n]}),' for n in wanted if n in nums)
        lists.append(
            f"/// The allowed system calls on {arch}, by name and number.\n"
            f'#[cfg(target_arch = "{arch}")]\n'
            f"pub(crate) const ALLOW: &[(&str, i64)] = &[\n{rows}\n];\n"
        )

    below = [g["args"][0]["value"] for g in groups if g["names"] == ["socket"] and g["args"][0]["op"] == "SCMP_CMP_LT"]
    families = [g["args"][0]["value"] for g in groups if g["names"] == ["socket"] and g["args"][0]["op"] == "SCMP_CMP_EQ"]
    personas = [g["args"][0]["value"] for g in groups if g["names"] == ["personality"]]
    if len(below) != 1 or not families or not personas:
        fail("the profile's socket or personality rules changed shape")

    header = f"""//! The default seccomp allow list. GENERATED by `python3 crates/fastenv/scripts/gen-seccomp-profile.py` from the vendored
//! copy of moby's default profile, `seccomp/moby-default.json`:
//! <{PROFILE_URL}>
//! (commit 6fe7deb, sha256 {PROFILE_SHA256}).
//! Do not edit it by hand: `scripts/ci-gates.sh` runs the generator with `--check`.
//!
//! What is taken: the unconditional allow group, the group allowed on kernels from 4.8, the group for this
//! architecture, and `chroot`, the only capability-gated group whose capability (`CAP_SYS_CHROOT`) melt's legacy launcher keeps.
//! Numbers come from the vendored `seccomp/syscall-numbers.json`: seccompiler's generated tables, plus the four
//! `*xattrat` calls of Linux 6.13 (463 to 466), which those tables predate. Names with no number on the
//! architecture (32-bit compat calls such as `fcntl64`) are left out, because no such system call exists there.
//! `socket`, `personality`, `clone`, and `clone3` carry conditions and live in `seccomp.rs`. See
//! `melt/docs/design/runtime.md`.
"""
    body = "\n".join(lists)
    tail = f"""
/// `socket` is allowed for these address families: below this value, and each value in the list.
pub(crate) const SOCKET_FAMILY_BELOW: u64 = {below[0]};
pub(crate) const SOCKET_FAMILIES: &[u64] = &[{", ".join(str(v) for v in families)}];

/// `personality` is allowed only with these personas.
pub(crate) const PERSONALITIES: &[u64] = &[{", ".join(str(v) for v in personas)}];
"""
    return rustfmt(header + "\n" + body + tail)


def rustfmt(text):
    try:
        return subprocess.run(
            ["rustfmt", "--edition", "2021", "--emit", "stdout"],
            input=text, check=True, capture_output=True, text=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError) as e:
        fail(f"rustfmt failed: {e}")


def check(out_path, expected, quiet=False):
    with open(out_path) as fh:
        actual = fh.read()
    if actual != expected:
        if quiet:
            return False
        print(
            f"FAIL  {os.path.relpath(out_path, ROOT)} differs from the generator's output. "
            "Do not edit it by hand: run python3 crates/fastenv/scripts/gen-seccomp-profile.py",
            file=sys.stderr,
        )
        return False
    if not quiet:
        print(f"PASS  {os.path.relpath(out_path, ROOT)} matches the pinned moby profile")
    return True


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--refresh-numbers", action="store_true")
    ap.add_argument("--tables", help="seccompiler's src/syscall_table directory, for --refresh-numbers")
    args = ap.parse_args()
    if args.refresh_numbers:
        if not args.tables:
            fail("--refresh-numbers needs --tables DIR (seccompiler's src/syscall_table)")
        refresh_numbers(args.tables)
        return
    expected = generate(pinned(PROFILE, PROFILE_SHA256), pinned(NUMBERS, NUMBERS_SHA256))
    if args.selftest:
        with tempfile.TemporaryDirectory() as tmp:
            p = os.path.join(tmp, "seccomp_profile.rs")
            with open(p, "w") as fh:
                fh.write(expected)
            assert check(p, expected, quiet=True), "an unedited file must pass"
            with open(p, "w") as fh:
                fh.write(expected.replace('("read", ', '("read_by_hand", ', 1))
            assert not check(p, expected, quiet=True), "a hand edit must fail"
        print("PASS  --check catches a hand edit")
        return
    if args.check:
        sys.exit(0 if check(OUT, expected) else 1)
    with open(OUT, "w") as fh:
        fh.write(expected)
    print(f"wrote {os.path.relpath(OUT, ROOT)}")


if __name__ == "__main__":
    main()

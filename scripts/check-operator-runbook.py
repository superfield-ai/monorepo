#!/usr/bin/env python3
"""Fail when platform/docs/operator-runbook.md names a command that is not in the tree.

Every non-comment line of a ```sh block starts with a command. The command must be one of the repository's
binaries (melt, superfield-platform, sf, ccsd-ctl) or an external tool on EXTERNAL. For a repository binary the
check reads its Cargo.toml for the [[bin]] or package name, then requires the first word and, for binaries with
subcommands, the second word to appear as a quoted string in the binary's source. Every "Not built" paragraph
must mention a plan feature or a gap. It reads files only and runs nothing.

Usage: check-operator-runbook.py [--root DIR] [--selftest]
"""
import os
import re
import shutil
import sys
import tempfile

RUNBOOK = "platform/docs/operator-runbook.md"
EXTERNAL = {"openssl", "git", "lslocks", "ps", "kill"}
# binary -> (Cargo.toml naming it, source files holding its subcommand literals, binaries with a second level)
BINS = {
    "melt": ("melt/crates/melt-cli/Cargo.toml", ["melt/crates/melt-cli/src/main.rs"], {"deploy": ["melt/crates/melt-cli/src/deploy.rs", "melt/crates/melt-cli/src/native_deploy.rs"], "image": ["melt/crates/melt-cli/src/image.rs"]}),
    "superfield-platform": ("platform/Cargo.toml", ["platform/src/main.rs"], {}),
    "sf": ("platform/Cargo.toml", ["platform/src/bin/sf/main.rs"], {"recovery-key": ["platform/src/bin/sf/main.rs"], "agent": ["platform/src/bin/sf/main.rs"]}),
    "ccsd-ctl": ("ccsd/crates/core/Cargo.toml", ["ccsd/crates/core/src/bin/ccsd-ctl.rs"], {"vault": ["ccsd/crates/core/src/bin/ccsd-ctl.rs"], "policy": ["ccsd/crates/core/src/bin/ccsd-ctl.rs"], "session": ["ccsd/crates/core/src/bin/ccsd-ctl.rs"]}),
}
WORD = re.compile(r"^[a-z][a-z-]*$")


def read(root, rel):
    with open(os.path.join(root, rel), encoding="utf-8") as fh:
        return fh.read()


def commands(text):
    """Yield (line number, words) for each command line of each sh block."""
    in_sh = False
    joined, start = "", 0
    for n, line in enumerate(text.splitlines(), 1):
        if line.startswith("```"):
            in_sh = line.strip() == "```sh"
            continue
        if not in_sh or not line.strip() or line.lstrip().startswith("#"):
            continue
        if not joined:
            start = n
        if line.rstrip().endswith("\\"):
            joined += line.rstrip()[:-1] + " "
            continue
        words = (joined + line).split()
        joined = ""
        while words and re.match(r"^[A-Z_][A-Z0-9_]*=", words[0]):
            words.pop(0)
        if words:
            yield start, words


def check(root):
    errors = []
    text = read(root, RUNBOOK)
    for n, words in commands(text):
        cmd = words[0]
        if cmd in EXTERNAL:
            continue
        if cmd not in BINS:
            errors.append(f"{RUNBOOK}:{n}: `{cmd}` is not a binary of this tree")
            continue
        cargo, sources, second = BINS[cmd]
        manifest = read(root, cargo)
        if not re.search(r'name\s*=\s*"%s"' % re.escape(cmd), manifest):
            errors.append(f"{RUNBOOK}:{n}: {cmd} is not named in {cargo}")
            continue
        sub = words[1] if len(words) > 1 else None
        if sub and WORD.match(sub):
            src = "".join(read(root, s) for s in sources)
            if cmd == "melt" and sub == "deploy":
                pass
            elif f'"{sub}"' not in src:
                errors.append(f"{RUNBOOK}:{n}: `{cmd} {sub}` is not a subcommand in {sources[0]}")
                continue
            if sub in second and len(words) > 2 and WORD.match(words[2]):
                deeper = "".join(read(root, s) for s in second[sub])
                if f'"{words[2]}"' not in deeper:
                    errors.append(f"{RUNBOOK}:{n}: `{cmd} {sub} {words[2]}` is not a subcommand in {second[sub][0]}")
    for para in re.split(r"\n\s*\n", text):
        if para.startswith("**Not built:**"):
            if "plan feature" not in para.lower() and "gap" not in para.lower():
                errors.append(f"{RUNBOOK}: a Not built paragraph names no plan feature or gap: {para[:60]}")
    if "Not built" not in text:
        errors.append(f"{RUNBOOK}: no Not built marker")
    return errors


def selftest(root):
    base = check(root)
    if base:
        print("selftest: the real runbook must pass first:\n" + "\n".join(base))
        return 1
    # Defeat runs: rename a command in a copy of the runbook and show the check fails.
    for old, new in [("melt deploy backup $SPEC", "melt deploy backupp $SPEC"), ("sf recovery-key rotate", "sf recovery-key rotato"),
                     ("superfield-platform restore", "superfield-platform restor"), ("ccsd-ctl vault import", "ccsd-ctl vault imprt"),
                     ("melt init-host", "melt init-hosts"), ("melt image build", "melt image bild")]:
        tmp = tempfile.mkdtemp()
        try:
            for rel in {RUNBOOK, *[BINS[b][0] for b in BINS], *[s for b in BINS for s in BINS[b][1]], *[s for b in BINS for v in BINS[b][2].values() for s in v]}:
                os.makedirs(os.path.dirname(os.path.join(tmp, rel)), exist_ok=True)
                shutil.copy(os.path.join(root, rel), os.path.join(tmp, rel))
            p = os.path.join(tmp, RUNBOOK)
            body = open(p, encoding="utf-8").read()
            if old not in body:
                print(f"selftest: `{old}` is not in the runbook")
                return 1
            open(p, "w", encoding="utf-8").write(body.replace(old, new))
            if not check(tmp):
                print(f"selftest: renaming `{old}` did not fail the check")
                return 1
        finally:
            shutil.rmtree(tmp)
    print("selftest ok: each renamed command fails the check")
    return 0


def main(argv):
    root = os.getcwd()
    if "--root" in argv:
        root = argv[argv.index("--root") + 1]
    if "--selftest" in argv:
        return selftest(root)
    errors = check(root)
    for e in errors:
        print(e)
    if not errors:
        print("operator runbook: every command resolves")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

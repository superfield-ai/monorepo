#!/usr/bin/env python3
"""Check that an implementation rule does not contradict the directory paths an architecture rule fixes.

An architecture rule's description may fix absolute directory paths (such as /apps/web). A rule
linked to it with `rel: implements` that fixes absolute paths of its own must keep them consistent:
every path the architecture rule fixes must equal, contain, or sit inside one of the implementation
rule's paths. A path the implementation rule does not cover contradicts the architecture rule.
Roles named without a path (ARCH-A-001 since PR 77) fix nothing, so they cannot conflict.
"""
import glob
import os
import re
import sys

import yaml

# A path starts at a slash after whitespace, an opening bracket, or the start, so "and/or" and URLs
# do not match. Segments are lowercase words with digits, dashes, dots, and underscores.
PATH_RE = re.compile(r"(?:(?<=\s)|(?<=[(\[,;])|^)(/[a-z0-9][\w.-]*(?:/[\w.-]+)*)")
NON_NORMATIVE = "Example (non-normative)"


def paths_in(text):
    """Return the absolute directory paths named in the normative part of a description."""
    if not isinstance(text, str):
        return set()
    text = text.split(NON_NORMATIVE, 1)[0]
    return {m.group(1).rstrip(".") for m in PATH_RE.finditer(text)}


def _covered(path, others):
    return any(o == path or o.startswith(path + "/") or path.startswith(o + "/") for o in others)


def find_conflicts(root):
    """Return (architecture number, implementation number, uncovered paths, file) per conflict.

    root holds the rules/ directory. Deprecated rules are skipped on both sides.
    """
    files = sorted(
        glob.glob(os.path.join(root, "rules", "blueprints", "*.yaml"))
        + glob.glob(os.path.join(root, "rules", "implementations", "**", "*.yaml"), recursive=True)
    )
    rules = []
    for path in files:
        with open(path) as fh:
            data = yaml.safe_load(fh) or {}
        for rule in data.get("rules", []) or []:
            rules.append((os.path.relpath(path, root), rule))
    by_hash = {r["hash"]: r for _, r in rules if r.get("hash")}
    found = []
    for rel, impl in rules:
        if impl.get("deprecated"):
            continue
        impl_paths = paths_in(impl.get("description"))
        if not impl_paths:
            continue
        for link in impl.get("links", []) or []:
            if not isinstance(link, dict) or link.get("rel") != "implements":
                continue
            arch = by_hash.get(link.get("target"))
            if not arch or arch.get("deprecated") or arch.get("type") != "architecture":
                continue
            clash = sorted(p for p in paths_in(arch.get("description")) if not _covered(p, impl_paths))
            if clash:
                found.append((arch.get("number", "?"), impl.get("number", "?"), clash, rel))
    return found


if __name__ == "__main__":
    base = os.path.dirname(os.path.abspath(__file__))
    conflicts = find_conflicts(base)
    for arch, impl, clash, rel in conflicts:
        print(f"{arch} against {impl}: {', '.join(clash)} ({rel})")
    sys.exit(1 if conflicts else 0)

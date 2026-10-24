#!/usr/bin/env python3
"""Check rule text against the retired terms list in retired_terms.yaml."""
import glob
import os
import re
import sys

import yaml

NON_NORMATIVE = "Example (non-normative)"
FIELDS = ("name", "description", "problem", "solution", "tradeoffs")


def normative_text(text):
    """Return the part of a field before the first non-normative example marker."""
    return text.split(NON_NORMATIVE, 1)[0]


def find_violations(root, terms_file=None):
    """Return (relative file, rule number, field, term) for each retired term in normative text."""
    terms_file = terms_file or os.path.join(os.path.dirname(os.path.abspath(__file__)), "retired_terms.yaml")
    with open(terms_file) as fh:
        scopes = yaml.safe_load(fh)["scopes"]
    violations = []
    for scope in scopes:
        pattern = re.compile(r"\b(%s)\b" % "|".join(re.escape(t) for t in scope["terms"]), re.I)
        paths = sorted({p for g in scope["files"] for p in glob.glob(os.path.join(root, g))})
        for path in paths:
            with open(path) as fh:
                data = yaml.safe_load(fh) or {}
            rel = os.path.relpath(path, root)
            for rule in data.get("rules", []) or []:
                if rule.get("deprecated"):
                    continue
                for field in FIELDS:
                    text = rule.get(field)
                    if not isinstance(text, str):
                        continue
                    for match in pattern.finditer(normative_text(text)):
                        violations.append((rel, rule.get("number", "?"), field, match.group(0)))
    return sorted(set(violations))


if __name__ == "__main__":
    root = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.abspath(__file__))
    found = find_violations(root)
    for rel, number, field, term in found:
        print(f"{rel}: {number} {field} names retired term {term}")
    sys.exit(1 if found else 0)

#!/usr/bin/env python3
"""Lexical baseline for the deterministic evaluator: pick rules by keyword.

It flags every rule whose text names a retired term anywhere. It ignores scope, deprecation, and
the non-normative example marker, so it is the naive keyword search the evaluator must beat.
"""
import glob
import os
import re
import sys

import yaml

HERE = os.path.dirname(os.path.abspath(__file__))
FIELDS = ("name", "description", "problem", "solution", "tradeoffs")


def keywords(terms_file=None):
    with open(terms_file or os.path.join(HERE, "retired_terms.yaml")) as fh:
        scopes = yaml.safe_load(fh)["scopes"]
    return sorted({t for s in scopes for t in s["terms"]})


def baseline(snapshot, terms_file=None):
    """Return sorted (file, rule number, term) for each rule that contains a keyword."""
    pattern = re.compile(r"\b(%s)\b" % "|".join(re.escape(t) for t in keywords(terms_file)), re.I)
    found = set()
    for path in glob.glob(os.path.join(snapshot, "rules", "**", "*.yaml"), recursive=True):
        with open(path) as fh:
            data = yaml.safe_load(fh) or {}
        for rule in data.get("rules", []) or []:
            for field in FIELDS:
                text = rule.get(field)
                if isinstance(text, str):
                    for m in pattern.finditer(text):
                        found.add((os.path.relpath(path, snapshot), str(rule.get("number", "?")), m.group(0)))
    return sorted(found)


if __name__ == "__main__":
    for rel, number, term in baseline(sys.argv[1]):
        print(f"{rel}: {number} names {term}")

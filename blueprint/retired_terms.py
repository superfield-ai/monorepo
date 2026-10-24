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


def _field_nodes(path):
    """Return the YAML nodes of each rule's fields, in rule order, so a finding can name a line."""
    with open(path) as fh:
        text = fh.read()
    root = yaml.compose(text)
    nodes = []
    if not isinstance(root, yaml.MappingNode):
        return text.splitlines(), nodes
    for key, value in root.value:
        if key.value == "rules" and isinstance(value, yaml.SequenceNode):
            for item in value.value:
                fields = {}
                if isinstance(item, yaml.MappingNode):
                    fields = {k.value: v for k, v in item.value if isinstance(k, yaml.ScalarNode)}
                nodes.append(fields)
    return text.splitlines(), nodes


def _line_of(lines, node, term):
    """1-based line of the first line in the node's span that holds the term, else the node's start."""
    first, last = node.start_mark.line, min(node.end_mark.line, len(lines) - 1)
    for needle in (term, term.split()[0]):
        pattern = re.compile(r"\b%s\b" % re.escape(needle), re.I)
        for i in range(first, last + 1):
            if pattern.search(lines[i]):
                return i + 1
    return first + 1


def find_violation_details(root, terms_file=None):
    """Return one dict per retired term in normative text: file, line, scope, rule, field, term.

    The first line in the field that holds the term is the line reported. Normative text comes
    before any non-normative marker, so that first line is the normative one.
    """
    terms_file = terms_file or os.path.join(os.path.dirname(os.path.abspath(__file__)), "retired_terms.yaml")
    with open(terms_file) as fh:
        scopes = yaml.safe_load(fh)["scopes"]
    found = {}
    for scope in scopes:
        pattern = re.compile(r"\b(%s)\b" % "|".join(re.escape(t) for t in scope["terms"]), re.I)
        paths = sorted({p for g in scope["files"] for p in glob.glob(os.path.join(root, g))})
        for path in paths:
            with open(path) as fh:
                data = yaml.safe_load(fh) or {}
            rel = os.path.relpath(path, root)
            lines, nodes = _field_nodes(path)
            for index, rule in enumerate(data.get("rules", []) or []):
                if rule.get("deprecated"):
                    continue
                for field in FIELDS:
                    text = rule.get(field)
                    if not isinstance(text, str):
                        continue
                    for match in pattern.finditer(normative_text(text)):
                        key = (rel, rule.get("number", "?"), field, match.group(0))
                        if key in found:
                            continue
                        node = nodes[index].get(field) if index < len(nodes) else None
                        line = _line_of(lines, node, match.group(0)) if node is not None else 1
                        found[key] = {
                            "file": rel,
                            "line": line,
                            "scope": scope["name"],
                            "rule": key[1],
                            "field": field,
                            "term": key[3],
                        }
    return [found[k] for k in sorted(found)]


def find_violations(root, terms_file=None):
    """Return (relative file, rule number, field, term) for each retired term in normative text."""
    return sorted({(d["file"], d["rule"], d["field"], d["term"]) for d in find_violation_details(root, terms_file)})


if __name__ == "__main__":
    root = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.abspath(__file__))
    found = find_violations(root)
    for rel, number, field, term in found:
        print(f"{rel}: {number} {field} names retired term {term}")
    sys.exit(1 if found else 0)

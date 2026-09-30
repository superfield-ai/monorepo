#!/usr/bin/env python3
"""Export canonical rule records and a reproducible source manifest."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path

import yaml


REPO_ROOT = Path(__file__).resolve().parent
RULES_ROOT = REPO_ROOT / "rules"
NON_RULE_YAML = {"rules/implementations/rs/state-machine-rs.yaml"}
REQUIRED_FIELDS = {"number", "hash", "name", "type", "description", "deprecated"}


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def export(output_dir):
    paths = sorted((RULES_ROOT / "blueprints").glob("*.yaml"))
    paths += sorted((RULES_ROOT / "implementations").glob("**/*.yaml"))
    if not paths:
        raise ValueError(f"No rule YAML found under {RULES_ROOT}")

    records = []
    source_files = []
    skipped_files = []
    seen_ids = set()
    seen_hashes = set()
    type_counts = Counter()
    corpus_digest = hashlib.sha256()

    for path in paths:
        relative = path.relative_to(REPO_ROOT).as_posix()
        if relative in NON_RULE_YAML:
            skipped_files.append(relative)
            continue

        content = path.read_bytes()
        data = yaml.safe_load(content)
        if not isinstance(data, dict) or not isinstance(data.get("meta"), dict) or not isinstance(data.get("rules"), list):
            raise ValueError(f"{relative} is not a rule document")
        domain = data["meta"].get("domain")
        if not isinstance(domain, str) or not domain:
            raise ValueError(f"{relative} has no domain")

        file_hash = sha256(content)
        corpus_digest.update(relative.encode("utf-8") + b"\0" + content + b"\0")
        source_files.append({"path": relative, "sha256": file_hash, "rule_count": len(data["rules"])})

        for rule in data["rules"]:
            if not isinstance(rule, dict) or REQUIRED_FIELDS - rule.keys():
                raise ValueError(f"{relative} contains a malformed rule")
            rule_id = rule["number"]
            rule_hash = rule["hash"]
            if rule_id in seen_ids or rule_hash in seen_hashes:
                raise ValueError(f"Duplicate rule ID or hash in {relative}: {rule_id}")
            seen_ids.add(rule_id)
            seen_hashes.add(rule_hash)
            type_counts[rule["type"]] += 1
            records.append({
                "schema_version": 1,
                "rule_id": rule_id,
                "rule_hash": rule_hash,
                "domain": domain,
                "name": rule["name"],
                "type": rule["type"],
                "description": rule["description"],
                "links": rule.get("links", []),
                "deprecated": rule["deprecated"],
                "details": {key: value for key, value in rule.items() if key not in REQUIRED_FIELDS},
                "source": {"path": relative, "sha256": file_hash},
            })

    record_bytes = "".join(
        json.dumps(record, ensure_ascii=False, sort_keys=True) + "\n"
        for record in records
    ).encode("utf-8")
    manifest = {
        "schema_version": 1,
        "corpus_sha256": corpus_digest.hexdigest(),
        "records_sha256": sha256(record_bytes),
        "record_count": len(records),
        "rule_types": dict(sorted(type_counts.items())),
        "source_files": source_files,
        "skipped_files": skipped_files,
    }
    output_dir.mkdir(parents=True, exist_ok=True)
    (output_dir / "rules.jsonl").write_bytes(record_bytes)
    (output_dir / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_dir", type=Path, help="Directory for rules.jsonl and manifest.json")
    args = parser.parse_args()
    manifest = export(args.output_dir)
    print(f"Exported {manifest['record_count']} rules to {args.output_dir}")
    print(f"Corpus SHA-256: {manifest['corpus_sha256']}")


if __name__ == "__main__":
    main()

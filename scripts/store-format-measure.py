#!/usr/bin/env python3
"""Measure the store-format question the decision in
docs/technical/store-formats.md answers.

Five measurements, each printed with the numbers it produced:

  M1  diff granularity of a one-field edit, per candidate format
  M2  concurrent append under `merge=union`, per candidate format
  M3  concurrent whole-file writers against the real binary (lost updates)
  M4  parse cost per format, at live plan size and at 1000 features
  M5  end-to-end `show-plan` cost of the shipped YAML path, at both sizes

Everything runs in a temp directory and touches no real store. The plan it
measures is read-only sampled from --plan when that exists, and synthesised
otherwise, so the script reproduces on a fresh clone.

  usage: scripts/store-format-measure.py [--plan DIR] [--bin PATH] [--keep]
"""

import argparse
import json
import os
import pathlib
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

import yaml

Loader = getattr(yaml, "CSafeLoader", yaml.SafeLoader)


def run(cmd, cwd=None, env=None, check=True):
    e = dict(os.environ)
    e.pop("FORGECTL_AGENT", None)
    if env:
        e.update(env)
    return subprocess.run(cmd, cwd=cwd, env=e, capture_output=True, text=True, check=check)


def git(args, cwd, check=True):
    return run(["git", *args], cwd=cwd, check=check)


def new_repo(path):
    path.mkdir(parents=True, exist_ok=True)
    git(["init", "-q", "-b", "main"], cwd=path)
    git(["config", "user.email", "measure@example.invalid"], cwd=path)
    git(["config", "user.name", "measure"], cwd=path)
    return path


# --- corpus -----------------------------------------------------------------

def sample_features(plan_dir, want):
    """Real feature records if a plan store is there, synthetic ones if not."""
    out = []
    if plan_dir:
        d = pathlib.Path(plan_dir) / "features"
        if d.is_dir():
            for f in sorted(d.glob("*.yaml")):
                try:
                    out.append(yaml.load(f.read_text(), Loader=Loader))
                except Exception:
                    pass
    if not out:
        out = [synthetic_feature(i) for i in range(want)]
    return out


def synthetic_feature(i):
    rng = random.Random(i)
    words = "gate branch merge plan store node claim sync worktree format record".split()
    prose = lambda n: " ".join(rng.choice(words) for _ in range(n))
    return {
        "format_version": 1,
        "id": f"synthetic-feature-{i:04d}",
        "problem": prose(90),
        "branch_name": f"feature/synthetic-{i:04d}",
        "kind": "feature",
        "risk": rng.randint(1, 10),
        "spec_quality": None,
        "adhoc": False,
        "bumped_now": False,
        "parallel_safe": False,
        "parallel_group": None,
        "dependencies": [],
        "acceptance_criteria": [prose(25) for _ in range(5)],
        "test_plan": [prose(12) for _ in range(5)],
        "agent_handoff": prose(60),
        "expected_touchpoints": ["crates/core/src/db.rs", "src/lib.rs"],
        "test_surfaces": [],
    }


def grow(features, n):
    """A corpus of exactly n records, recycling the sample when it is short."""
    if not features:
        return [synthetic_feature(i) for i in range(n)]
    out = []
    while len(out) < n:
        for f in features:
            g = dict(f)
            g["id"] = f"{f.get('id','f')}-{len(out)}"
            out.append(g)
            if len(out) == n:
                break
    return out


# --- renderers --------------------------------------------------------------

def as_yaml(records):
    return "".join(yaml.safe_dump(r, sort_keys=False, width=10**6) + "---\n" for r in records)


def as_yaml_one(record):
    return yaml.safe_dump(record, sort_keys=False, width=10**6)


def as_pretty_json(records):
    return json.dumps(records, indent=2) + "\n"


def as_pretty_json_one(record):
    return json.dumps(record, indent=2) + "\n"


def as_jsonl(records):
    return "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in records)


def as_jsonl_one(record):
    return json.dumps(record, separators=(",", ":")) + "\n"


# --- M1: diff granularity ---------------------------------------------------

def m1_diff_granularity(tmp, features):
    print("\n=== M1  diff granularity of a one-field edit ===")
    record = max(features, key=lambda f: len(json.dumps(f)))
    print(f"record under test: {record.get('id')}  ({len(json.dumps(record))} bytes as compact JSON)")
    repo = new_repo(tmp / "m1")
    renders = {
        "YAML (one file per entity)": (as_yaml_one, "feature.yaml"),
        "pretty JSON (one file per entity)": (as_pretty_json_one, "feature.json"),
        "JSONL (one line per entity)": (as_jsonl_one, "feature.jsonl"),
    }
    for _, (render, name) in renders.items():
        (repo / name).write_text(render(record))
    git(["add", "-A"], cwd=repo)
    git(["commit", "-qm", "before"], cwd=repo)

    edited = dict(record)
    edited["risk"] = (record.get("risk") or 1) % 10 + 1
    for _, (render, name) in renders.items():
        (repo / name).write_text(render(edited))

    rows = []
    for label, (_, name) in renders.items():
        numstat = git(["diff", "--numstat", "--", name], cwd=repo).stdout.split()
        added, removed = int(numstat[0]), int(numstat[1])
        churn = sum(
            len(l) - 1
            for l in git(["diff", "-U0", "--", name], cwd=repo).stdout.splitlines()
            if (l.startswith("+") or l.startswith("-")) and not l.startswith(("+++", "---"))
        )
        rows.append((label, added, removed, churn))
    width = max(len(r[0]) for r in rows)
    print(f"  {'format'.ljust(width)}  +lines  -lines  changed bytes shown in the diff")
    for label, a, r, churn in rows:
        print(f"  {label.ljust(width)}  {a:6d}  {r:6d}  {churn}")
    print("  (one field changed; 'changed bytes' is what a reviewer has to read to see it)")
    return rows


# --- M2: union merge --------------------------------------------------------

def m2_union_merge(tmp, features):
    print("\n=== M2  two nodes appending CI result records concurrently ===")
    results = []
    for label, ext, attr, render in (
        ("JSONL with merge=union", "jsonl", "*.jsonl merge=union\n", as_jsonl),
        ("JSONL without merge=union", "jsonl", "", as_jsonl),
        ("pretty JSON, whole file", "json", "", as_pretty_json),
        ("YAML, whole file", "yaml", "", as_yaml),
    ):
        repo = new_repo(tmp / f"m2-{label.replace(' ', '-').replace('=', '')}")
        base = [{"sha": "aaa1", "workflow": "test", "image": "rust:1", "green": True}]
        name = f"ci-results.{ext}"
        (repo / name).write_text(render(base))
        if attr:
            (repo / ".gitattributes").write_text(attr)
        git(["add", "-A"], cwd=repo)
        git(["commit", "-qm", "base"], cwd=repo)
        git(["checkout", "-q", "-b", "node-b"], cwd=repo)
        (repo / name).write_text(render(base + [{"sha": "bbb2", "workflow": "test", "image": "rust:1", "green": True}]))
        git(["commit", "-aqm", "node-b run"], cwd=repo)
        git(["checkout", "-q", "main"], cwd=repo)
        (repo / name).write_text(render(base + [{"sha": "ccc3", "workflow": "test", "image": "rust:2", "green": False}]))
        git(["commit", "-aqm", "node-a run"], cwd=repo)
        merged = git(["merge", "--no-edit", "node-b"], cwd=repo, check=False)
        text = (repo / name).read_text()
        conflicted = merged.returncode != 0
        kept = sum(1 for s in ("aaa1", "bbb2", "ccc3") if s in text and "<<<<<<<" not in text)
        print(f"  {label:28s}  merge={'CONFLICT' if conflicted else 'clean':8s}  records surviving: {0 if conflicted else kept}/3")
        results.append((label, conflicted, kept))
    return results


# --- M3: concurrent whole-file writers, real binary --------------------------

def m3_lost_updates(tmp, binary, n=10):
    print(f"\n--- {n} concurrent `forgectl set-branch` writers against one store")
    if not binary:
        print("  skipped: no forgectl binary resolved")
        return None
    root = tmp / f"m3-{n}"
    root.mkdir()
    store = root / "store"
    ids = [f"f{i}" for i in range(n)]
    for fid in ids:
        run([binary, "--db", str(store), "add-feature", fid, "concurrency probe", f"feature/{fid}"], cwd=root)
    procs = [
        subprocess.Popen(
            [binary, "--db", str(store), "set-branch", fid, f"{i+1:040d}"],
            cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            env={k: v for k, v in os.environ.items() if k != "FORGECTL_AGENT"},
        )
        for i, fid in enumerate(ids)
    ]
    codes = [p.wait() for p in procs]
    derived = json.loads((root / "store.git" / "forgectl" / "derived.json").read_text())
    entries = derived.get("features", derived)
    landed = sum(1 for fid in ids if isinstance(entries, dict) and entries.get(fid, {}).get("branch_sha"))
    print(f"  processes: {n}   non-zero exits: {sum(1 for c in codes if c != 0)}")
    print(f"  branch shas that survived in derived.json: {landed}/{n}")
    print("  (whole-file JSON rewritten by every writer; entry-wise merge + compare-and-swap is what makes this {})".format("lossless" if landed == n else "lossy"))
    return landed, n


# --- M4/M5: parse and load cost ---------------------------------------------

def time_it(fn, repeats=5):
    samples = []
    for _ in range(repeats):
        t0 = time.perf_counter()
        fn()
        samples.append((time.perf_counter() - t0) * 1000)
    return statistics.median(samples)


def m4_parse_cost(tmp, features, sizes):
    print("\n=== M4  parse cost per format (each format's standard C parser) ===")
    print("  relative cost of the formats themselves; the shipped Rust path is M5.")
    for n in sizes:
        corpus = grow(features, n)
        blobs = {
            "YAML": as_yaml(corpus),
            "pretty JSON": as_pretty_json(corpus),
            "JSONL": as_jsonl(corpus),
        }
        print(f"  {n} features:")
        for label, blob in blobs.items():
            if label == "YAML":
                fn = lambda b=blob: list(yaml.load_all(b, Loader=Loader))
            elif label == "JSONL":
                fn = lambda b=blob: [json.loads(l) for l in b.splitlines() if l]
            else:
                fn = lambda b=blob: json.loads(b)
            ms = time_it(fn)
            print(f"    {label:12s} {len(blob)/1024:8.1f} KiB  {ms:8.2f} ms")


def m5_show_plan(tmp, binary, features, sizes):
    print("\n=== M5  `forgectl show-plan` on the shipped YAML store ===")
    if not binary:
        print("  skipped: no forgectl binary resolved")
        return
    for n in sizes:
        root = tmp / f"m5-{n}"
        root.mkdir()
        store = root / "store"
        run([binary, "--db", str(store), "add-feature", "seed", "seed", "feature/seed"], cwd=root)
        corpus = grow(features, n)
        fdir = store / "features"
        for i, rec in enumerate(corpus):
            rec = dict(rec)
            rec["id"] = f"gen-{i:05d}"
            rec["branch_name"] = f"feature/gen-{i:05d}"
            (fdir / f"gen-{i:05d}.yaml").write_text(as_yaml_one(rec))
        ms = time_it(lambda: run([binary, "--db", str(store), "show-plan"], cwd=root), repeats=3)
        n_on_disk = len(list(fdir.glob("*.yaml")))
        print(f"  {n_on_disk:5d} feature files   show-plan wall time: {ms:8.1f} ms")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--plan", default=None, help="a plan store to sample real records from")
    ap.add_argument("--bin", default=None, help="path to forgectl")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    repo_root = pathlib.Path(
        run(["git", "rev-parse", "--show-toplevel"], cwd=pathlib.Path(__file__).parent).stdout.strip()
    )
    # In a linked worktree both the plan store and the release binary belong to
    # the main checkout, not to this tree: resolve through the common git dir
    # so the script reproduces from a worktree as well as from the checkout.
    common = pathlib.Path(
        run(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"], cwd=repo_root).stdout.strip()
    )
    main_root = common.parent
    roots = [repo_root, main_root]

    plan = args.plan
    if plan is None:
        for r in roots:
            guess = pathlib.Path(str(r) + ".plan")
            if (guess / "plan.yaml").exists():
                plan = str(guess)
                break
    binary = args.bin
    if binary is None:
        for r in roots:
            cand = r / "target" / "release" / "forgectl"
            if cand.exists():
                binary = str(cand)
                break
        else:
            binary = shutil.which("forgectl")

    print(f"plan sampled from: {plan or '(synthetic)'}")
    print(f"binary:            {binary or '(none)'}")

    features = sample_features(plan, 60)
    print(f"records sampled:   {len(features)}")

    tmp = pathlib.Path(tempfile.mkdtemp(prefix="store-format-"))
    try:
        m1_diff_granularity(tmp, features)
        m2_union_merge(tmp, features)
        print("\n=== M3  concurrent whole-file writers, real binary ===")
        for n in (10, 24):
            m3_lost_updates(tmp, binary, n)
        m4_parse_cost(tmp, features, [len(features), 1000])
        m5_show_plan(tmp, binary, features, [len(features), 1000])
    finally:
        if args.keep:
            print(f"\nkept: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

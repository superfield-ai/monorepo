# Appendix. Reproducing the historical CI measurements

[Contents](README.md) · [Previous](11-prior-art.md) · [Next](appendix-ctl-task-verdicts.md)

These are the source listings retained from the measurement pass at `e94c3061`, with invocation notes adjusted for this chapter layout. They are supporting evidence, not production gate code. They have not been re-executed as part of this document synthesis.

All scripts are read-only. They read the CI logs under `~/.local/state/forgectl/monorepo/logs/ci/` and the git history. They write nothing except the optional CSV. Run them with `python3 -I` and a `TMPDIR` on a disk with space (the study recorded the root disk at 94 percent). The text below is the source.

## How to re-run

```sh
export TMPDIR=/drive2/home/lucas/tmp
# Copy the Python listings below into a task-specific directory under ~/tmp.
# Run from the repository root; supply the chosen directory in script_dir.
script_dir="$HOME/tmp/agentic-ci-measurements"
python3 -I "$script_dir/measure_ci.py" --git "$PWD" --csv "$script_dir/runs.csv"          # the trace in chapter 2
python3 -I "$script_dir/measure_ci.py" --days 2026/10/19 2026/10/20 2026/10/21           # another range
python3 -I "$script_dir/stale_cause.py" "$PWD"                              # chapter 2, trace and rework
python3 -I "$script_dir/disjoint.py" "$PWD"                                 # chapter 2, rework
python3 -I "$script_dir/scope_what_if.py" "$PWD" "2026-10-24 00:00:00 +0000" x   # chapter 2, scope analysis
python3 -I "$script_dir/classify.py"                                                     # chapter 2, red causes
```

`scope_what_if.py` needs a date string that git parses as a time. A bare date was read as a time of day and returned nothing. The numbers in this report come from the logs of 24 October 2026. Reproduction requires the same retained logs, repository history, and cutoff; late-arriving or modified records can change the totals. A run over a later day gives that day's.

## `measure_ci.py`: runs, gates, lane occupancy, cache, agent tail

```python
#!/usr/bin/env python3
"""Measure forgectl CI runs from the per-run jsonl logs.

usage: measure_ci.py [--days 2026/10/24 ...] [--logs DIR] [--git REPO] [--csv OUT] [--measures DIR]
Reads <logs>/<day>/<run>.jsonl. Records used: run_start, run_end, gate_end,
rustc_cache, stdout (the 'affected packages' lines). Prints plain tables.

Queue wait is run_start.ts minus run_start.enqueued_at. A run with no
enqueued_at (every run logged before ci-loop-measures-queue-wait-cpu-and-token-cost)
has an unknown wait. It is counted as unknown, never as zero. Cpu time is
run_end.cpu_time_usec, the container's cpu.stat usage_usec. null means
unreadable and is counted as unknown, never as zero. --measures is the
directory workctl writes per-feature agent rounds to: the plan store path with
".measures" appended. It holds <feature>.jsonl with round, work_start and
first_commit records. Without it the agent columns print unknown.
"""
import argparse, collections, glob, json, os, re, statistics, subprocess, sys

ap = argparse.ArgumentParser()
ap.add_argument("--logs", default=os.path.expanduser("~/.local/state/forgectl/monorepo/logs/ci"))
ap.add_argument("--days", nargs="+", default=["2026/10/24"])
ap.add_argument("--git", help="repo path: add agent wall time from git (first branch commit to merge commit)")
ap.add_argument("--csv", help="write one row per run to this file")
ap.add_argument("--measures", help="workctl measures directory (<plan store>.measures): agent time and cost per feature")
a = ap.parse_args()

runs = []
for day in a.days:
    for f in sorted(glob.glob(f"{a.logs}/{day}/*.jsonl")):
        r = dict(sha=None, file=os.path.basename(f), gates={}, mode=None, why=None, n_sel=None, n_all=None,
                 start=None, end=None, green=None, profile=None, hits=0, misses=0, peak=None, last=0,
                 enq=None, cpu=None, cap=None, cost_cpu=None)
        for line in open(f):
            try: d = json.loads(line)
            except ValueError: continue
            k = d.get("kind"); r["last"] = d.get("ts", r["last"])
            if k == "run_start":
                r.update(sha=d.get("sha"), start=d["ts"], feature=d["feature"], run=d["run"], profile=d.get("profile"),
                         enq=d.get("enqueued_at"), cap=d.get("cpu_cap_millicores"))
            elif k == "run_end":
                r.update(end=d["ts"], green=d["green"], dur=d["duration_secs"], profile=d.get("profile"),
                         peak=d.get("peak_memory_bytes"), limit=d.get("memory_limit_bytes"), cpu=d.get("cpu_time_usec"))
            elif k == "ci_cost":
                r["cost_cpu"] = (d.get("cost") or {}).get("cpu_time_usec")
            elif k == "gate_end":
                r["gates"][d["gate"]] = r["gates"].get(d["gate"], 0) + d["duration_secs"]
            elif k == "rustc_cache":
                r["hits"] += d.get("hits", 0); r["misses"] += d.get("misses", 0)
            elif k == "stdout":
                t = d["line"]
                m = re.match(r"testing (\d+) of (\d+) packages", t)
                if m: r["n_sel"], r["n_all"] = int(m[1]), int(m[2])
                if t.startswith("full run: "): r["why"] = t[10:90]
        if r["start"] is None: continue
        if r["end"] is None:  # no run_end: the run was lost or cancelled
            r["dur"] = max(0, r["last"] - r["start"]); r["green"] = None
        r["finish"] = r["start"] + r["dur"]
        r["full"] = r["n_sel"] is not None and r["n_sel"] == r["n_all"]
        runs.append(r)

H = lambda s: s / 3600
feats = collections.defaultdict(list)
for r in runs: feats[r["feature"]].append(r)
red = [r for r in runs if r["green"] is not True]
print(f"runs {len(runs)}  features {len(feats)}  runs/feature {len(runs)/len(feats):.2f}")
print(f"green {sum(r['green'] is True for r in runs)}  red {sum(r['green'] is False for r in runs)}  no run_end {sum(r['green'] is None for r in runs)}")
print(f"CI hours {H(sum(r['dur'] for r in runs)):.1f}  on red or unfinished {H(sum(r['dur'] for r in red)):.1f}")
last = {f: max(rs, key=lambda r: r["start"]) for f, rs in feats.items()}
need = [r for r in last.values() if r["green"]]
print(f"final green run of each feature: {len(need)} runs, {H(sum(r['dur'] for r in need)):.1f} h; "
      f"all other runs (rework): {H(sum(r['dur'] for r in runs) - sum(r['dur'] for r in need)):.1f} h")
sup = [r for f, rs in feats.items() for r in sorted(rs, key=lambda r: r["start"])[:-1] if r["green"]]
print(f"green runs followed by another run of the same feature: {len(sup)}, {H(sum(r['dur'] for r in sup)):.1f} h (upper bound on stale-green cost)")
print("profiles:", dict(collections.Counter(r["profile"] for r in runs)))
cg = [r for r in runs if r["n_all"]]
print(f"runs with a package-selection line: {len(cg)}; full: {sum(r['full'] for r in cg)}; scoped: {sum(not r['full'] for r in cg)}")
print("why full:", collections.Counter((r['why'] or '')[:60] for r in cg if r['full']).most_common(4))
ok = [r["dur"] for r in runs if r["green"] and r["profile"] in (None, "", "full") and r["full"]]
if ok: print(f"green full-run duration s: median {statistics.median(ok):.0f} min {min(ok)} max {max(ok)} n {len(ok)}")

known = sorted(r["start"] - r["enq"] for r in runs if r["enq"] is not None and r["enq"] <= r["start"])
print(f"\n== queue wait (run_start minus enqueued_at): known {len(known)} of {len(runs)} runs, unknown {len(runs) - len(known)}")
if known:
    print(f"  seconds: median {statistics.median(known):.0f} p90 {known[int(.9*(len(known)-1))]} max {known[-1]} total_h {H(sum(known)):.2f}")
cpus = [(r["cpu"] if r["cpu"] is not None else r["cost_cpu"], r) for r in runs]
cpus = [(c, r) for c, r in cpus if c is not None and r.get("dur")]
print(f"== cpu time (cpu.stat usage_usec): known {len(cpus)} of {len(runs)} runs, unknown {len(runs) - len(cpus)}")
if cpus:
    cores = sorted(c / 1e6 / r["dur"] for c, r in cpus)
    print(f"  cores busy on average: median {statistics.median(cores):.2f} p90 {cores[int(.9*(len(cores)-1))]:.2f} max {cores[-1]:.2f}")
    share = sorted(c / 1e6 / r["dur"] / (r["cap"] / 1000) for c, r in cpus if r["cap"])
    if share: print(f"  share of the run's cpu cap: median {statistics.median(share):.2f} p90 {share[int(.9*(len(share)-1))]:.2f} (a share near 1.00 means cpu-bound)")

print("\n== per feature (ci_h = CI hours, span_h = first start to last finish)")
print(f"{'feature':62} runs red ci_h span_h")
rows = []
for f, rs in feats.items():
    ci = H(sum(r["dur"] for r in rs)); span = H(max(r["finish"] for r in rs) - min(r["start"] for r in rs))
    rows.append((ci, f, len(rs), sum(r["green"] is not True for r in rs), span))
for ci, f, n, nr, sp in sorted(rows, reverse=True)[:15]: print(f"{f[:62]:62} {n:4} {nr:3} {ci:4.1f} {sp:6.1f}")

print("\n== lane occupancy (share of wall time with k runs in flight, between first start and last finish)")
ev = sorted([(r["start"], 1) for r in runs] + [(r["finish"], -1) for r in runs])
occ, cur, prev = collections.Counter(), 0, ev[0][0]
for t, dlt in ev:
    occ[cur] += t - prev; prev = t; cur += dlt
tot = sum(occ.values())
for k in sorted(occ): print(f"  {k} in flight: {H(occ[k]):5.1f} h  {100*occ[k]/tot:4.1f}%")

print("\n== gate time (seconds) over runs that reached the gate: n, median, p90, total hours")
g = collections.defaultdict(list)
for r in runs:
    for n, s in r["gates"].items(): g[n].append(s)
print(f"  {'gate':32} n   med  p90  total_h")
for n, v in sorted(g.items(), key=lambda kv: -sum(kv[1]))[:14]:
    v = sorted(v); print(f"  {n[:30]:32}{len(v):3} {statistics.median(v):5.0f} {v[int(.9*(len(v)-1))]:4.0f}  {H(sum(v)):6.2f}")

cr = [r for r in runs if r["hits"] + r["misses"]]
if cr:
    h, m = sum(r["hits"] for r in cr), sum(r["misses"] for r in cr)
    print(f"\n== rustc cache: hits {h} misses {m} hit rate {100*h/(h+m):.1f}% over {len(cr)} runs")
pk = [r["peak"] / r["limit"] for r in runs if r.get("peak") and r.get("limit")]
if pk: print(f"== peak memory / limit: median {statistics.median(pk):.2f} max {max(pk):.2f} over {len(pk)} runs")

if a.git:
    print("\n== agent wall time (git): first commit on the branch to the merge commit, hours")
    out = subprocess.run(["git", "-C", a.git, "log", "main", "--merges", "--since=2026-10-23", "--format=%H %P|%ct|%s"],
                         capture_output=True, text=True).stdout.splitlines()
    for l in out:
        head, ct, subj = l.split("|", 2)
        if not subj.startswith("merge: "): continue
        f = subj[7:].strip(); hs = head.split()
        if f not in feats or len(hs) < 3: continue
        first = subprocess.run(["git", "-C", a.git, "log", f"{hs[1]}..{hs[2]}", "--format=%ct"], capture_output=True, text=True).stdout.split()
        if first:
            wall = H(int(ct) - int(min(first, key=int)))
            ci = H(sum(r["dur"] for r in feats[f]))
            print(f"  {f[:60]:60} wall {wall:5.1f} ci {ci:4.1f} runs {len(feats[f])} ci/wall {100*ci/wall if wall else 0:3.0f}%")
if a.git:
    lag = []
    for r in runs:
        ct = subprocess.run(["git", "-C", a.git, "show", "-s", "--format=%ct", r["sha"] or "HEAD"], capture_output=True, text=True).stdout.strip()
        if ct and r["sha"]: lag.append(r["start"] - int(ct))
    lag = sorted(x for x in lag if 0 <= x < 6 * 3600)
    if lag: print(f"\n== commit time to run_start (queue + sync + agent hand-off), s: n {len(lag)} median {statistics.median(lag):.0f} p90 {lag[int(.9*(len(lag)-1))]} (merge commits make some of these small or odd)")
if a.measures:
    print("\n== agent rounds per feature (workctl measures): rounds, agent_h, usd, tokens, claim to first commit")
    tot_usd = 0.0
    for f in sorted(feats):
        path = os.path.join(a.measures, re.sub(r"[^A-Za-z0-9._-]", "_", f) + ".jsonl")
        if not os.path.exists(path): continue
        n = unrep = ms = 0; usd = tok = None; ws = fc = None
        for line in open(path):
            try: d = json.loads(line)
            except ValueError: continue
            if d["kind"] == "round":
                n += 1; ms += d.get("duration_ms") or 0
                if d.get("cost_usd") is None and d.get("tokens") is None: unrep += 1
                if d.get("cost_usd") is not None: usd = (usd or 0) + d["cost_usd"]
                if d.get("tokens") is not None: tok = (tok or 0) + d["tokens"]
            elif d["kind"] == "work_start": ws = min(ws or d["ts"], d["ts"])
            elif d["kind"] == "first_commit": fc = min(fc or d["ts"], d["ts"])
        tot_usd += usd or 0
        gap = f"{fc - ws}s" if ws is not None and fc is not None and fc >= ws else "unknown"
        print(f"  {f[:50]:50} rounds {n:3} agent_h {H(ms/1000):5.2f} usd {('%.2f' % usd) if usd is not None else 'unknown':>7} "
              f"tokens {tok if tok is not None else 'unknown'} first_commit {gap}" + (f" ({unrep} round(s) reported no cost)" if unrep else ""))
    print(f"  total usd over features with a reported cost: {tot_usd:.2f}")
else:
    print("\n== agent rounds per feature: unknown (no --measures directory given)")
if a.csv:
    with open(a.csv, "w") as fh:
        fh.write("run,feature,start,dur,green,profile,selected,all,enqueued_at,queue_wait_s,cpu_time_usec\n")
        for r in runs:
            qw = r["start"] - r["enq"] if r["enq"] is not None and r["enq"] <= r["start"] else ""
            cpu = r["cpu"] if r["cpu"] is not None else r["cost_cpu"]
            fh.write(f"{r['run']},{r['feature']},{r['start']},{r['dur']},{r['green']},{r['profile']},{r['n_sel']},{r['n_all']},"
                     f"{'' if r['enq'] is None else r['enq']},{qw},{'' if cpu is None else cpu}\n")
```

## `stale_cause.py`: what followed each green run

```python
#!/usr/bin/env python3
"""For each green run followed by a run on a different sha: was the next sha a merge commit (catch-up with trunk)
or an ordinary commit? usage: stale_cause.py REPO [day]"""
import glob, json, os, subprocess, sys, collections
repo = sys.argv[1]; day = sys.argv[2] if len(sys.argv) > 2 else "2026/10/24"
base = os.path.expanduser(f"~/.local/state/forgectl/monorepo/logs/ci/{day}/")
by = collections.defaultdict(list)
for f in sorted(glob.glob(base + "*.jsonl")):
    s = e = None
    for l in open(f):
        d = json.loads(l)
        if d["kind"] == "run_start": s = d
        if d["kind"] == "run_end": e = d
    if s: by[s["feature"]].append((s["sha"], e["green"] if e else None, e["duration_secs"] if e else 0))
parents = lambda sha: subprocess.run(["git", "-C", repo, "show", "-s", "--format=%P", sha], capture_output=True, text=True).stdout.split()
c = collections.Counter(); hrs = collections.Counter()
for feat, rs in by.items():
    for i, (sha, g, d) in enumerate(rs[:-1]):
        nxt = rs[i + 1][0]
        if not g or nxt == sha: continue
        kind = "next sha is a merge (trunk catch-up)" if len(parents(nxt)) > 1 else "next sha is an ordinary commit"
        c[kind] += 1; hrs[kind] += d / 3600
same = sum(1 for rs in by.values() for i, (sha, g, d) in enumerate(rs) if sha in [x[0] for x in rs[:i]])
samehrs = sum(d / 3600 for rs in by.values() for i, (sha, g, d) in enumerate(rs) if sha in [x[0] for x in rs[:i]])
print(f"{same} runs were on a sha an earlier run had already tested: {samehrs:.1f} h")
for k in c: print(f"{c[k]:3} green runs, {hrs[k]:.1f} h: {k}")
```

## `disjoint.py`: did the trunk delta reach the feature

```python
#!/usr/bin/env python3
"""How many trunk catch-up merges that voided a green run changed nothing the feature's own change can reach?
Approximation at product (top-level directory) granularity, and 'shared' paths (ci/, scripts/, Cargo.*, .forgectl.yaml) count as reaching everything.
usage: disjoint.py REPO [day]"""
import glob, json, os, subprocess, sys, collections, re
repo = sys.argv[1]; day = sys.argv[2] if len(sys.argv) > 2 else "2026/10/24"
base = os.path.expanduser(f"~/.local/state/forgectl/monorepo/logs/ci/{day}/")
g = lambda *a: subprocess.run(["git", "-C", repo, *a], capture_output=True, text=True).stdout.split("\n")
SHARED = re.compile(r"^(ci/|scripts/|\.forgectl\.yaml$|Cargo\.(lock|toml)$|tests/|docs/)")
def tops(files):
    t = set()
    for f in files:
        if not f: continue
        t.add("SHARED" if SHARED.match(f) and not f.startswith("docs/") else f.split("/")[0])
    return t
by = collections.defaultdict(list)
for f in sorted(glob.glob(base + "*.jsonl")):
    s = e = None
    for l in open(f):
        d = json.loads(l)
        if d["kind"] == "run_start": s = d
        if d["kind"] == "run_end": e = d
    if s: by[s["feature"]].append((s["sha"], e["green"] if e else None, e["duration_secs"] if e else 0))
res = collections.Counter(); hrs = collections.Counter()
for feat, rs in by.items():
    for i, (sha, green, dur) in enumerate(rs[:-1]):
        nxt = rs[i + 1][0]
        if not green or nxt == sha: continue
        par = g("show", "-s", "--format=%P", nxt)[0].split()
        if len(par) < 2: continue
        delta = [x for x in g("diff", "--name-only", sha, nxt)]
        mb = g("merge-base", par[1], sha)[0]
        mine = [x for x in g("diff", "--name-only", mb, sha)] if mb else []
        dt, mt = tops(delta), tops(mine)
        if not delta or delta == [""]: k = "empty delta"
        elif dt <= {"docs"} or all(x.endswith(".md") for x in delta if x): k = "delta is documents only"
        elif "SHARED" in dt and "SHARED" in mt: k = "shared paths in both the feature and the trunk delta"
        elif "SHARED" in dt: k = "trunk delta touches shared paths (ci/, scripts/, Cargo.*, tests/)"
        elif "SHARED" in mt: k = "feature touches shared paths"
        elif dt & mt: k = "same product touched"
        else: k = "disjoint products"
        res[k] += 1; hrs[k] += dur / 3600
for k, v in res.most_common(): print(f"{v:3} runs {hrs[k]:5.1f} h  {k}")
```

## `scope_what_if.py`: what the selector would do with each merged diff

```python
#!/usr/bin/env python3
"""For each feature merged on main since a date, classify what the CI selector would do with its diff.
usage: scope_what_if.py REPO SINCE   (e.g. . 2026-10-24)"""
import subprocess, sys, collections, re
repo, since = sys.argv[1], sys.argv[2]
g = lambda *a: subprocess.run(["git", "-C", repo, *a], capture_output=True, text=True).stdout
FORCE = re.compile(r"^(ci/|scripts/|\.forgectl\.yaml$|Cargo\.(lock|toml)$)")
rows, tally = [], collections.Counter()
for l in g("log", "main", "--first-parent", "--merges", f"--since={since}", "--format=%H %P|%s").splitlines():
    h, subj = l.split("|", 1)
    p = h.split()
    if len(p) < 3 or not subj.startswith("merge: "): continue
    files = g("diff", "--name-only", f"{p[0]}^1", p[2]).splitlines()   # trunk before merge..branch tip (what merge brought in)
    files = g("diff", "--name-only", g("merge-base", p[1], p[2]).strip(), p[2]).splitlines()
    tops = {f.split("/")[0] for f in files}
    if any(FORCE.match(f) for f in files): kind = "forced full (ci/, scripts/, yaml, lock)"
    elif all(f.endswith(".md") or f.startswith("docs/") for f in files): kind = "docs profile"
    elif tops <= {"ctl"}: kind = "ctl lane"
    elif tops <= {"blueprint"}: kind = "blueprint lane"
    else: kind = "scoped by package graph (one or more products)"
    tally[kind] += 1; rows.append((subj[7:], kind, len(files)))
for k, v in tally.most_common(): print(f"{v:3}  {k}")
print(f"{sum(tally.values())} features")
if len(sys.argv) > 3:
    for r in rows: print(r)
```

## `classify.py`: red runs by failing step and test

```python
import json,glob,os,re,collections,sys
base=os.path.expanduser("~/.local/state/forgectl/monorepo/logs/ci/2026/10/24/")
runs=[]
for f in sorted(glob.glob(base+"*.jsonl")):
    L=[json.loads(l) for l in open(f)]
    st=[d for d in L if d['kind']=='run_start']; en=[d for d in L if d['kind']=='run_end']
    if not st: continue
    feat=st[0]['feature']; green=en[0]['green'] if en else None; dur=en[0]['duration_secs'] if en else L[-1]['ts']-st[0]['ts']
    fail=[d['gate'] for d in L if d['kind']=='gate_end' and not d['ok']]
    tf=[]
    for d in L:
        if d['kind'] in('stdout','stderr'):
            m=re.search(r'^test (\S+) \.\.\. FAILED',d['line']) or re.search(r'^\s+(\S+::\S+)$',d['line']) if 'FAILED' in d['line'] else None
            if m: tf.append(m.group(1))
    msgs=[]
    runs.append((os.path.basename(f)[:-6],feat,green,dur,fail,tf[:3],msgs))
by=collections.defaultdict(list)
for r in runs: by[r[1]].append(r)
stale=0;stale_h=0
for f,rs in by.items():
    for r in rs[:-1]:
        if r[2]: stale+=1; stale_h+=r[3]
print("green runs superseded by a later run of the same feature:",stale,"hours",round(stale_h/3600,1))
for r in runs:
    if r[2] is not True: print(r[0][:16],r[1][:42],r[2],r[3],r[4],r[5][:2])
```

---

[Contents](README.md) · [Previous](11-prior-art.md) · [Next](appendix-ctl-task-verdicts.md)

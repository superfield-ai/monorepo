#!/usr/bin/env python3
"""The proofs of the gates: one per step of scripts/ci-gates.sh, one per test binary of scripts/gate-packages.sh.

docs/technical/ci-strategy.md, "Tree proofs", "Failed-only reruns" and "The smallest test set", says what they are for.
Every doubt ends in running the check: a log this script cannot place writes no proof, and a proof that does not match
in every field is not read.

    gate-proofs.py tree-id                          the tree id of the worktree, uncommitted and untracked files
                                                    included (a temporary index, git add -A, git write-tree)
    gate-proofs.py host-id                          the toolchain id of this host, `host-<16 hex digits>`
    gate-proofs.py write LOG STORE TREE IMAGE TIME  the step proofs of one run
    gate-proofs.py fingerprints ...                 the input fingerprint of each named package
    gate-proofs.py plan ...                         which test binaries of a lane start, and which are reused
    gate-proofs.py write-binaries ...               the proofs of the test binaries one package run started

Step proofs. scripts/ci-image-hand-run.sh (in the CI image) and scripts/ci-gates.sh (on the host) call `write` after
the run. LOG is the run's output. STORE is ~/tmp/monorepo-gate-proofs/<tree>-<toolchain>/, where the toolchain is the
image id or the host id. scripts/ci-gates.sh prints, for each proof-eligible step, a start marker, then before its end
marker one line

    ::forge-gate:: proof<TAB><kind><TAB><checks><TAB><mode><TAB><key><TAB><name>

and, for a test step, one `::forge-gate:: proof-skip<TAB><line>` per run-time skip it recorded. A step whose end marker
says ok gets one proof file. A step that failed gets none. A test step gets none when a test failed or when it executed
no test once its run-time skips leave. The file name is the step name with every character but a letter or digit
turned into '-', then '-' and the first 16 hex digits of sha256("<name><TAB><key>"): scripts/ci-gates.sh (proof_file)
looks it up by the same name. The container never writes the store: it is mounted read-only there.

A step proof is `field=value` lines: step, kind, mode (when the step depends on it), key, tree, image, source_log,
source_time, checks, and for a test step collected, executed and one skip= line per run-time skip.

Binary proofs. `plan` names every test binary of a lane's packages from `cargo metadata`, the way the per_check records
of ci/write-test-report.py name them, and writes one plan file per run. scripts/ci-image-hand-run.sh calls
`write-binaries` with that plan and the run's log. A binary that printed `test result: ok` with an executed test gets a
proof in the tree's store, and one in ~/tmp/monorepo-gate-proofs/closure-<toolchain>/ under its input fingerprint when
that is known. A started binary that earned none loses the proof it had. A run that was killed, or whose log and exit
code disagree, proves nothing. A binary that ran and held no test to execute gets a `.none` record. That is no proof
and is never counted as reused. It only says that starting the binary again on the same inputs tests nothing.

A fingerprint sees files. A test that reads the network, an environment variable or a container has an input it does not
see. The package lists the test's target under `[package.metadata.ci] uncached`, and that binary uses no record of
another tree. A package with a workspace build script in its closure has no fingerprint, because what the script runs
or reads is not seen.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
import tomllib

SUMMARY = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored;")


def proof_name(step, key):
    slug = re.sub(r"[^a-zA-Z0-9]", "-", step)
    digest = hashlib.sha256(f"{step}\t{key}".encode()).hexdigest()[:16]
    return f"{slug}-{digest}.proof"


def proofs(lines, tree, image, log, when):
    """Yield (file name, text) for each step of the log that earned a proof."""
    cur, meta, skips, n = None, None, [], [0, 0, 0]
    for line in lines:
        line = line.rstrip("\n")
        if line.startswith("::forge-gate:: start "):
            parts = line.split(" ", 3)
            cur, meta, skips, n = (parts[3] if len(parts) == 4 else None), None, [], [0, 0, 0]
        elif line.startswith("::forge-gate:: proof-skip\t"):
            skips.append(line.split("\t", 1)[1])
        elif line.startswith("::forge-gate:: proof\t"):
            parts = line.split("\t")
            if len(parts) == 6:
                meta = dict(zip(("kind", "checks", "mode", "key", "step"), parts[1:]))
        elif line.startswith("::forge-gate:: end "):
            parts = line.split(" ", 5)
            ok = len(parts) == 6 and parts[4] == "ok" and parts[5] == cur
            if ok and meta and meta["step"] == cur and meta["kind"] in ("check", "test"):
                fields = [("step", cur), ("kind", meta["kind"])]
                if meta["mode"]:
                    fields.append(("mode", meta["mode"]))
                fields += [("key", meta["key"]), ("tree", tree), ("image", image), ("source_log", log),
                           ("source_time", when), ("checks", meta["checks"] if meta["checks"].isdigit() else "0")]
                good = True
                if meta["kind"] == "test":
                    passed, failed, ignored = n
                    executed = passed + failed
                    good = failed == 0 and executed - len(skips) > 0
                    fields += [("collected", str(executed + ignored)), ("executed", str(executed))]
                    fields += [("skip", s) for s in skips]
                if good:
                    yield proof_name(cur, meta["key"]), "".join(f"{k}={v}\n" for k, v in fields)
            cur, meta, skips = None, None, []
        elif cur:
            m = SUMMARY.match(line.strip())
            if m:
                n = [n[0] + int(m.group(1)), n[1] + int(m.group(2)), n[2] + int(m.group(3))]


def put(path, text):
    """Write a file whole or not at all."""
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".proof.")
    with os.fdopen(fd, "w", encoding="utf-8") as out:
        out.write(text)
    os.replace(tmp, path)


def write(log, store, tree, image, when):
    with open(log, encoding="utf-8", errors="replace") as f:
        lines = f.readlines()
    written = 0
    for name, text in proofs(lines, tree, image, log, when):
        put(os.path.join(store, name), text)
        written += 1
    print(f"gate-proofs: wrote {written} step proof(s) to {store}", file=sys.stderr)
    return 0


def git(*args, env=None, ok=(0,)):
    """The output of a git command, or an error."""
    out = subprocess.run(["git", *args], capture_output=True, text=True, errors="replace", env=env)
    if out.returncode not in ok:
        raise ValueError(f"git {args[0]} failed: {out.stderr.strip()[:200]}")
    return out.stdout


def tree_id():
    """The tree id of the worktree. Ignored files are not part of it. Empty when git cannot say."""
    base = os.path.join(os.path.expanduser("~"), "tmp")
    os.makedirs(base, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base, prefix="gate-tree-id.") as tmp:
        index = os.path.join(tmp, "index")
        try:
            src = git("rev-parse", "--path-format=absolute", "--git-path", "index").strip()
            if os.path.isfile(src):
                with open(src, "rb") as f, open(index, "wb") as out:
                    out.write(f.read())
                # The index's own time tells git which entries to look at again, so the copy keeps it.
                st = os.stat(src)
                os.utime(index, ns=(st.st_atime_ns, st.st_mtime_ns))
            env = {**os.environ, "GIT_INDEX_FILE": index}
            git("add", "-A", ":/", env=env)
            tree = git("write-tree", env=env).strip()
        except (OSError, ValueError):
            return ""
    return tree if re.fullmatch(r"[0-9a-f]{40,64}", tree) else ""


# What a host step runs besides the Rust toolchain. A changed version is another toolchain.
HOST_TOOLS = (("bash", "--version"), ("git", "--version"), ("python3", "--version"), ("bun", "--version"),
              ("node", "--version"), ("prettier", "--version"), ("cargo-audit", "--version"),
              ("cargo-nextest", "--version"), ("forgectl", "--version"))


def host_id():
    """`host-` and 16 hex digits over `rustc -vV`, `cargo -V`, the versions of the tools the steps run and the Rust
    flags. Empty when rustc or cargo does not answer. It never looks like an image id, so the two share no proof."""
    parts = []
    for cmd in (("rustc", "-vV"), ("cargo", "-V")) + HOST_TOOLS:
        try:
            out = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
            text = out.stdout if out.returncode == 0 else ""
        except (OSError, subprocess.SubprocessError):
            text = ""
        if not text and cmd[0] in ("rustc", "cargo"):
            return ""
        parts.append(f"{' '.join(cmd)}\n{text or 'absent'}")
    for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET"):
        parts.append(f"{name}={os.environ.get(name, '')}")
    return "host-" + hashlib.sha256("\n".join(parts).encode()).hexdigest()[:16]


def digest(lines):
    """One hash over a list of strings. No string holds a newline that could join two of them."""
    h = hashlib.sha256()
    for line in lines:
        data = line.encode("utf-8", "surrogateescape")
        h.update(str(len(data)).encode() + b":" + data)
    return h.hexdigest()


# The Rust lines that can read a file, and the parts of one. The rule is forgectl's (READ_PATTERN and scan_read_line in
# ctl/crates/core/src/evidence_reuse.rs), with three more doubts, because no shadow sample guards a hand run: a path part
# that is `..` alone, a use of cargo's workspace root, and a walk up from CARGO_MANIFEST_DIR spread over several lines.
READ_PATTERN = r"include(_str|_bytes)?!|\.\./|\"\.\.\"|show-toplevel|workspace_root|CARGO_MANIFEST_DIR|(parent|ancestors)\("
INCLUDE = re.compile(r"include(?:_str|_bytes)?!")
LITERAL = re.compile(r'\s*\(\s*"([^"\\{]*)"\s*\)')


def scan_line(text):
    """(the literal targets a Rust line embeds, why the line reads something that cannot be placed or None)."""
    targets, rest, at, why = [], "", 0, None
    for m in INCLUDE.finditer(text):
        if m.start() < at:
            continue
        rest += text[at:m.start()]
        lit = LITERAL.match(text, m.end())
        if lit:
            targets.append(lit.group(1))
            at = lit.end()
        else:
            why = why or "an include macro whose argument is not one plain string literal"
            at = m.end()
    rest += text[at:]
    if '"../' in rest or "/../" in rest or '".."' in rest:
        why = why or "a parent path in a string"
    elif "CARGO_MANIFEST_DIR" in rest and ("parent(" in rest or "ancestors(" in rest):
        why = why or "a walk up from CARGO_MANIFEST_DIR"
    elif "show-toplevel" in rest or "workspace_root" in rest:
        why = why or "a read relative to the repository's top level"
    return targets, why


def resolve(base, target):
    """`base/target` from the repository root, or None when it is absolute or climbs above the root."""
    if target.startswith("/"):
        return None
    parts = [p for p in base.split("/") if p]
    for part in target.split("/"):
        if part in ("", "."):
            continue
        if part == "..":
            if not parts:
                return None
            parts.pop()
        else:
            parts.append(part)
    return "/".join(parts)


def trunk_selector(trunk, tmp, meta_path):
    """Trunk's ci/affected-packages.py: its text, the module, the closures it draws, and trunk's document globs."""
    selector = git("show", f"{trunk}:ci/affected-packages.py")
    config = git("show", f"{trunk}:.forgectl.yaml")
    path = os.path.join(tmp, "affected_packages.py")
    with open(path, "w", encoding="utf-8") as f:
        f.write(selector)
    nodes = os.path.join(tmp, "nodes")
    with open(nodes, "w", encoding="utf-8") as f:
        for p in git("ls-files").splitlines():
            if os.path.basename(p) == "package.json" and "node_modules" not in p.split("/"):
                f.write(p + "\n")
    out = subprocess.run([sys.executable, "-I", path, "--metadata", meta_path, "--nodes", nodes, "--closure"],
                         capture_output=True, text=True)
    if out.returncode != 0:
        raise ValueError(f"trunk's selector drew no closure: {(out.stderr.strip().splitlines() or ['no message'])[-1]}")
    closures = json.loads(out.stdout)
    spec = importlib.util.spec_from_file_location("trunk_affected_packages", path)
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(module)
    return selector + config, module, closures, module.docs_globs(config)


def uncached_of(ci, name):
    """The test targets a package lists under `[package.metadata.ci] uncached`. An error when that is no list of names."""
    listed = ci.get("uncached", [])
    if not isinstance(listed, list) or not all(isinstance(x, str) for x in listed):
        raise ValueError(f"{name} declares uncached = {listed!r}, which is no list of test targets")
    return listed


def uncached_targets(meta, trunk):
    """{package: the targets it lists as uncached}, in the change or on trunk. A branch adds a name and removes none."""
    out = {}
    for p in meta["packages"]:
        out.setdefault(p["name"], set()).update(uncached_of((p.get("metadata") or {}).get("ci") or {}, p["name"]))
    for hit in git("grep", "-lI", "-e", "uncached", trunk, "--", "*Cargo.toml", ok=(0, 1)).splitlines():
        package = tomllib.loads(git("show", hit)).get("package") or {}
        name = package.get("name", "")
        out.setdefault(name, set()).update(uncached_of((package.get("metadata") or {}).get("ci") or {}, name))
    return out


def fingerprint_packages(meta, meta_path, trunk, wanted, environment):
    """{package: {"fingerprint": hex, "uncached": [targets]} or {"unknown": why}} for the tree at HEAD, for every
    wanted package.

    The hash covers the files of every package in the closure trunk's selector draws, the files their Rust sources embed,
    the `reads` and `scans` paths they declare, the global inputs, and `environment`. `builds` names packages, so it is
    in the closure already.
    """
    with tempfile.TemporaryDirectory(dir=os.path.join(os.path.expanduser("~"), "tmp"), prefix="gate-proofs.") as tmp:
        selector, module, closures, globs = trunk_selector(trunk, tmp, meta_path)
        packages, lanes = closures["packages"], tuple(closures["lanes"])
        oids = {}
        for record in git("ls-tree", "-r", "-z", "--full-tree", "HEAD").split("\0"):
            if record:
                info, path = record.split("\t", 1)
                oids[path] = " ".join(info.split())
        dirs = {n: e["dir"] for n, e in packages.items()}
        owned, overall, owner_of = {}, [], {}
        for path, oid in sorted(oids.items()):
            owner = module.owner(dirs, path)
            owner_of[path] = owner
            if owner and os.path.basename(path) != "Cargo.lock":
                owned.setdefault(owner, []).append(f"{path}\0{oid}")
            elif os.path.basename(path) == "Cargo.lock" or not (
                    path.startswith(lanes) or (globs is not None and module.is_document(path, globs))):
                overall.append(f"{path}\0{oid}")
        embeds, unplaced, manifest, upward = {}, {}, {}, set()
        for line in git("grep", "-nIE", "-e", READ_PATTERN, "HEAD", "--", "*.rs", ok=(0, 1)).splitlines():
            path, number, text = line.split(":", 1)[1].split(":", 2)
            owner = owner_of.get(path)
            targets, why = scan_line(text)
            if "CARGO_MANIFEST_DIR" in text:
                manifest.setdefault(path, number)
            if "parent(" in text or "ancestors(" in text:
                upward.add(path)
            if why:
                unplaced.setdefault(owner, f"{path}:{number} holds {why}")
            for target in targets:
                found = resolve(os.path.dirname(path), target)
                if found in oids:
                    embeds.setdefault(owner, set()).add(f"{found}\0{oids[found]}")
                else:
                    unplaced.setdefault(owner, f"{path}:{number} embeds {target}, which is no file of the tree")
        for path in sorted(upward & set(manifest)):
            unplaced.setdefault(owner_of.get(path), f"{path}:{manifest[path]} may walk up from CARGO_MANIFEST_DIR")
        uncached = uncached_targets(meta, trunk)
        declared = {}
        for p in meta["packages"]:
            if any("custom-build" in t.get("kind", []) for t in p.get("targets", [])):
                unplaced.setdefault(p["name"], f"{p['name']} has a build script, and what it runs or reads is not seen")
            ci = (p.get("metadata") or {}).get("ci") or {}
            for path in list(ci.get("reads", [])) + list(ci.get("scans", [])):
                prefix = path.rstrip("/")
                hits = [f"{f}\0{o}" for f, o in oids.items() if f == prefix or f.startswith(prefix + "/")]
                if hits:
                    declared.setdefault(p["name"], []).extend(hits)
                else:
                    unplaced.setdefault(p["name"], f"{p['name']} declares {path}, which is no file of the tree")
        shared = digest([selector, *environment]) + digest(overall)
        out = {}
        for name in wanted:
            if name not in packages:
                out[name] = {"unknown": f"{name} has no place in trunk's package graph"}
                continue
            members = sorted(packages[name]["closure"])
            why = next((unplaced[m] for m in members if m in unplaced), None)
            if why:
                out[name] = {"unknown": why}
                continue
            parts = [shared]
            for m in members:
                parts += [m, digest(owned.get(m, [])), digest(sorted(embeds.get(m, ()))),
                          digest(sorted(set(declared.get(m, ()))))]
            out[name] = {"fingerprint": digest(parts), "uncached": sorted(uncached.get(name, ()))}
        return out


def cmd_fingerprints(a):
    environment = [a.toolchain, a.runner, *a.skip.split("\n")]
    try:
        with open(a.meta, encoding="utf-8") as f:
            meta = json.load(f)
        out = fingerprint_packages(meta, a.meta, a.trunk, a.packages, environment)
    except Exception as e:  # any trouble at all leaves every fingerprint unknown, and an unknown binary starts
        why = f"{e or type(e).__name__}".splitlines()[0]
        out = {p: {"unknown": why} for p in a.packages}
    json.dump(out, sys.stdout, indent=1)
    return 0


LIBS = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}


def binaries_of(package, root):
    """The test binaries `cargo test` can start for a package of `cargo metadata`."""
    name = package["name"]
    pdir = os.path.dirname(package["manifest_path"])
    out = []
    for t in package.get("targets", []):
        kinds, target = set(t.get("kind", [])), t.get("name", name)
        crate = target.replace("-", "_")
        src = t.get("src_path", "")
        rel = os.path.relpath(src, pdir) if src else "?"
        if t.get("test", bool(kinds & (LIBS | {"bin", "test"}))):
            kind = "lib" if kinds & LIBS else next((k for k in ("bin", "test") if k in kinds), "other")
            nextest = {"lib": name, "test": f"{name}::{target}"}.get(kind) or \
                f"{name}::{'/'.join([*sorted(kinds), target])}"
            out.append({"check": f"{name}/{crate} ({rel})", "package": name, "kind": kind, "target": target,
                        "key": [crate, rel], "source": os.path.relpath(src, root) if src else "",
                        "nextest": nextest, "features": bool(t.get("required-features"))})
        if t.get("doctest") and kinds & {"lib", "rlib", "proc-macro"}:
            out.append({"check": f"{name}/doc-tests {crate}", "package": name, "kind": "doc", "target": target,
                        "key": ["doc-tests", crate], "source": "", "nextest": "", "features": False})
    return out


def record_name(check, env, suffix):
    slug = re.sub(r"[^a-zA-Z0-9]+", "-", check)[:80]
    return f"binary-{slug}-{hashlib.sha256(f'{check}{chr(9)}{env}'.encode()).hexdigest()[:16]}.{suffix}"


def record_paths(root, plan, binary, suffix):
    """Where a binary's record lives: in the tree's store, and under its fingerprint when that is known."""
    out = {"tree": os.path.join(root, f"{plan['tree']}-{plan['toolchain']}",
                                record_name(binary["check"], plan["env"], suffix))}
    if binary["fingerprint"]:
        out["closure"] = os.path.join(root, f"closure-{plan['toolchain']}", f"{binary['fingerprint']}.{suffix}")
    return out


def read_record(path):
    try:
        with open(path, encoding="utf-8") as f:
            return dict(line.rstrip("\n").split("=", 1) for line in f if "=" in line)
    except (OSError, UnicodeDecodeError):
        return None


def find_record(root, plan, binary, stores):
    """(state, record): `proven`, `none` or `open`. Every field that names the inputs must match."""
    for store in stores:
        for suffix, state in (("proof", "proven"), ("none", "none")):
            path = record_paths(root, plan, binary, suffix).get(store)
            r = read_record(path) if path else None
            if not r or r.get("kind") != ("binary" if state == "proven" else "no-test"):
                continue
            want = {"check": binary["check"], "toolchain": plan["toolchain"], "runner": plan["runner"],
                    "env": plan["env"]}
            want.update({"tree": plan["tree"]} if store == "tree" else {"fingerprint": binary["fingerprint"]})
            if any(r.get(k) != v for k, v in want.items()):
                continue
            if state == "proven" and not (r.get("executed", "").isdigit() and int(r["executed"]) > 0):
                continue
            return state, {**r, "store": store}
    return "open", None


def target_filters(packages, by_package):
    """The cargo target filters that start every open binary of `packages` and no proven one, or None.

    A filter is used only when the filtered run builds everything the whole run would: no package has an example, and a
    package with a program has a filtered integration test, for which cargo builds the package's programs.
    """
    chosen = [b for p in packages for b in by_package[p]["binaries"]]
    opened = [b for b in chosen if b["state"] == "open"]
    if any(by_package[p]["examples"] or not by_package[p]["binaries"] for p in packages):
        return None
    if all(b["kind"] == "doc" for b in opened):
        args = {("doc", "")}
    elif any(b["kind"] in ("doc", "other") for b in opened):
        return None
    else:
        args = {(b["kind"], "" if b["kind"] == "lib" else b["target"]) for b in opened}
    for b in chosen:
        b["filtered"] = (b["kind"], "" if b["kind"] in ("lib", "doc") else b["target"]) in args
        if b["filtered"] and (b["state"] == "proven" or b["features"]):
            return None
    for p in packages:
        mine = by_package[p]["binaries"]
        if any(b["kind"] == "bin" for b in mine) and not any(b["kind"] == "test" and b["filtered"] for b in mine):
            return None
    return [x for kind, name in sorted(args) for x in ([f"--{kind}"] + ([name] if name else []))]


def cmd_plan(a):
    """Write the runs of one lane to OUT: <run>.json (what the run starts), <run>.args, and for nextest `filter`.

    Prints one `reused: ...` line per binary the lane does not start, one line per binary that starts because its package
    lists it as uncached, and `reused=<n>` last.
    """
    with open(a.meta, encoding="utf-8") as f:
        meta = json.load(f)
    with open(a.fingerprints, encoding="utf-8") as f:
        fingerprints = json.load(f)
    plan = {"tree": a.tree, "toolchain": a.toolchain, "sha": a.sha, "runner": a.runner,
            "env": digest([a.runner, *a.skip.split("\n")])[:16]}
    stores = [s for s in a.reuse.split(",") if s]
    names = list(dict.fromkeys(a.packages))
    root = meta.get("workspace_root", "/")
    by_package = {n: {"binaries": [], "examples": False} for n in names}
    for p in meta["packages"]:
        if p["name"] in by_package:
            by_package[p["name"]] = {
                "binaries": binaries_of(p, root),
                "examples": any("example" in t.get("kind", []) for t in p.get("targets", []))}
    everything = []
    for n in names:
        known = fingerprints.get(n) or {}
        base = known.get("fingerprint")
        for b in by_package[n]["binaries"]:
            b["fingerprint"] = digest([base, b["check"]]) if base else ""
            b["uncached"] = b["target"] in known.get("uncached", [])
            b["state"], b["record"] = find_record(a.root, plan, b, [s for s in stores if s == "tree" or not b["uncached"]])
            if b["uncached"] and b["state"] == "open" and "closure" in stores:
                print(f"starts on every new tree: {b['check']}: {n} lists {b['target']} under [package.metadata.ci] uncached")
            everything.append(b)
    # Nothing is left out on the word of `.none` records alone: a lane with no pass runs whole.
    if not any(b["state"] == "proven" for b in everything):
        for b in everything:
            b["state"] = "open"

    def needs(name, kinds=None):
        mine = by_package[name]["binaries"]
        return not mine or any(b["state"] == "open" and (kinds is None or b["kind"] in kinds) for b in mine)

    def emit(run, packages, args, started):
        with open(os.path.join(a.out, f"{run}.args"), "w", encoding="utf-8") as f:
            f.write("".join(f"{x}\n" for x in args))
        with open(os.path.join(a.out, f"{run}.json"), "w", encoding="utf-8") as f:
            json.dump({**plan, "run": run, "packages": packages, "binaries": started}, f, indent=1)
        for b in started:
            b["started"] = True

    dash_p = lambda packages: [x for p in packages for x in ("-p", p)]
    if a.runner == "cargo":
        run = [n for n in names if needs(n)]
        if run:
            chosen = [b for n in run for b in by_package[n]["binaries"]]
            filters = None
            if any(b["state"] == "proven" for b in chosen):
                filters = target_filters(run, by_package)
            if filters is not None:
                chosen = [b for b in chosen if b["filtered"]]
            emit("cargo", run, dash_p(run) + (filters or []), [{**b, "whole": filters is None} for b in chosen])
            started = {b["check"] for b in chosen}
            for b in everything:
                b["started"] = b["check"] in started
    else:
        unit = {"lib", "bin", "test", "other"}
        run = [n for n in names if needs(n, unit)]
        if run:
            chosen = [b for n in run for b in by_package[n]["binaries"] if b["kind"] in unit]
            started, parts = [], []
            for n in run:
                mine = [b for b in chosen if b["package"] == n]
                opened = [b for b in mine if b["state"] == "open"]
                # nextest refuses a filterset that names a binary the build does not have, and a target whose required
                # features are off is not built. Such a package starts whole.
                if len(opened) == len(mine) or any(b["features"] for b in opened):
                    started += mine
                    parts.append(f"package(={n})")
                else:
                    started += opened
                    parts += [f"binary_id(={b['nextest']})" for b in opened]
            emit("nextest", run, dash_p(run), started)
            if len(started) < len(chosen):
                with open(os.path.join(a.out, "filter"), "w", encoding="utf-8") as f:
                    f.write(" | ".join(parts))
        docs = [n for n in names if any(b["kind"] == "doc" and b["state"] == "open" for b in by_package[n]["binaries"])]
        if docs:
            emit("doc", docs, dash_p(docs), [b for n in docs for b in by_package[n]["binaries"] if b["kind"] == "doc"])
    reused = 0
    for b in everything:
        if b.get("started"):
            continue
        if b["state"] == "proven":
            r = b["record"]
            why = "this tree" if r["store"] == "tree" else f"the same inputs at {r.get('sha', '')[:9]}"
            print(f"reused: {b['check']} from {r['source_log']} ({r['source_time']}, {why})")
            reused += 1
        elif b["state"] == "none":
            print(f"holds no test to run: {b['check']} (from {b['record']['source_log']})")
    print(f"reused={reused}")
    return 0


HEADER = re.compile(r"^ +Running (?:unittests )?(\S+) \((\S+)\)$")
DOC_HEADER = re.compile(r"^ +Doc-tests (\S+)$")
RUNS = re.compile(r"^running (\d+) tests?$")
RESULT = re.compile(r"^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; \d+ filtered out")
HASHED = re.compile(r"^(.+)-[0-9a-f]{16}$")
FAILED_LIST = re.compile(r"^error: (\d+) targets? failed:$")


def segments(lines):
    """One entry per test binary cargo started: its key, its file, whether its result is a clean ok, and its executed
    tests. Two `running` lines or two results in one entry mean the binary started another one, or died: not clean."""
    out, cur = [], None
    for line in lines:
        m, d = HEADER.match(line), DOC_HEADER.match(line)
        if m or d:
            if m:
                exe = os.path.basename(m.group(2))
                h = HASHED.match(exe)
                cur = {"key": (h.group(1) if h else exe, m.group(1)), "exe": exe}
            else:
                cur = {"key": ("doc-tests", d.group(1)), "exe": ""}
            cur.update(runs=[], results=[])
            out.append(cur)
        elif cur:
            m = RUNS.match(line)
            if m:
                cur["runs"].append(int(m.group(1)))
            elif line.startswith("test result:"):
                m = RESULT.match(line)
                cur["results"].append((m.group(1), *map(int, m.groups()[1:])) if m else ("unreadable", 0, 0, 0, 0))
    for s in out:
        ok = len(s["runs"]) == 1 and len(s["results"]) == 1
        ok = ok and s["results"][0][0] == "ok" and s["results"][0][2] == 0 and sum(s["results"][0][1:]) == s["runs"][0]
        s["ok"], s["executed"] = ok, s["results"][0][1] if ok else 0
    return out


def failed_targets(lines, binaries):
    """The checks cargo's closing list names as failed. None when there is no such list or it names no known binary."""
    at = [i for i, line in enumerate(lines) if FAILED_LIST.match(line)]
    if not at:
        return None
    count = int(FAILED_LIST.match(lines[at[-1]]).group(1))
    named = [m.group(1) for m in (re.match(r"^    `(.*)`$", x) for x in lines[at[-1] + 1:at[-1] + 1 + count]) if m]
    if len(named) != count:
        return None
    out = set()
    for text in named:
        words = shlex.split(text)
        kind = words[2][2:] if len(words) > 2 and words[0] == "-p" else ""
        hits = [b["check"] for b in binaries if b["package"] == words[1] and b["kind"] == kind
                and (kind in ("lib", "doc") or words[3:] == [b["target"]])] if kind else []
        if len(hits) != 1:
            return None
        out.add(hits[0])
    return out


def source_of(exe, target_dir):
    """The source paths rustc's dep-info names for a test executable, or an empty set."""
    try:
        with open(os.path.join(target_dir, "debug", "deps", exe + ".d"), encoding="utf-8") as f:
            for line in f:
                head, sep, rest = line.partition(": ")
                if sep and os.path.basename(head) == exe:
                    return set(rest.split())
    except (OSError, UnicodeDecodeError):
        pass
    return set()


def judge_cargo(lines, rc, binaries, target_dir):
    """({check: executed tests} for each clean pass, the checks that held no test), or None when nothing is certain."""
    segs = segments(lines)
    failed = failed_targets(lines, binaries)
    if rc == 0:
        if failed or any(not s["ok"] for s in segs):
            return None
        failed = set()
    elif rc != 101 or not failed:
        return None
    by_key = {}
    for b in binaries:
        by_key.setdefault(tuple(b["key"]), []).append(b)
    seen, passed, empty, certain = {}, {}, set(), True
    for s in segs:
        hits = by_key.get(s["key"], [])
        if len(hits) > 1:
            # Two packages of the run have a target of this name at this path: rustc's dep-info says whose it is.
            sources = source_of(s["exe"], target_dir)
            hits = [b for b in hits if b["source"] and any(
                x == b["source"] or x.endswith("/" + b["source"]) for x in sources)]
        if len(hits) != 1:
            certain = False
            continue
        seen.setdefault(hits[0]["check"], []).append(s)
    for check, found in seen.items():
        if len(found) == 1 and found[0]["ok"] and check not in failed:
            if found[0]["executed"] > 0:
                passed[check] = found[0]["executed"]
            else:
                empty.add(check)
    # cargo leaves out a target whose required features are off, and says nothing.
    if certain and segs:
        empty |= {b["check"] for b in binaries if b["features"] and b.get("whole") and b["check"] not in seen
                  and b["check"] not in failed}
    return passed, empty


STARTING = re.compile(r"^ +Starting (\d+) tests? across \d+ binar(?:y|ies)")
SUMMARY_NX = re.compile(r"^ +Summary \[[^\]]*\] (\d+) tests? run: ")
STATUS = re.compile(r"^ *(TRY \d+ )?([A-Z][A-Z-]*)(?: \d+/\d+)? *\[[^\]]*\] \([^)]*\) +(\S+) (.+)$")


def judge_nextest(lines, rc, binaries):
    """As judge_cargo, for a `cargo nextest run`. Every started test must have one status, and every status a known
    binary. A binary with a failed, flaky, leaky or stopped test gets no pass."""
    if rc not in (0, 100):
        return None
    starts = [m for m in map(STARTING.match, lines) if m]
    ends = [m for m in map(SUMMARY_NX.match, lines) if m]
    if len(starts) != 1 or len(ends) != 1 or starts[0].group(1) != ends[0].group(1):
        return None
    ids = {b["nextest"]: b["check"] for b in binaries if b["kind"] != "doc"}
    tests, bad = {}, set()
    for m in filter(None, map(STATUS.match, lines)):
        attempt, word, binary, test = m.groups()
        if word == "SLOW" and not attempt:
            continue
        if binary not in ids:
            return None
        tests.setdefault(ids[binary], set()).add(test)
        if attempt or word != "PASS":
            bad.add(ids[binary])
    if sum(map(len, tests.values())) != int(starts[0].group(1)) or (rc == 0 and int(starts[0].group(1)) == 0):
        return None
    if rc == 100 and not bad:
        return None
    return ({c: len(t) for c, t in tests.items() if c not in bad},
            {c for c in ids.values() if c not in tests})


def cmd_write_binaries(a):
    """Write the proofs of one package run, and take back the proof of each started binary that earned none."""
    with open(a.plan, encoding="utf-8") as f:
        plan = json.load(f)
    if (plan["tree"], plan["toolchain"]) != (a.tree, a.toolchain):
        print("gate-proofs: the run's tree or image is not the plan's, so it writes no proof", file=sys.stderr)
        return 0
    with open(a.log, encoding="utf-8", errors="replace") as f:
        lines = f.read().split("\n")
    binaries = plan["binaries"]
    verdict = judge_nextest(lines, a.rc, binaries) if plan["run"] == "nextest" else \
        judge_cargo(lines, a.rc, binaries, a.target_dir)
    passed, empty = verdict or ({}, set())
    for b in binaries:
        suffix = "proof" if b["check"] in passed else "none" if b["check"] in empty else None
        for other in ("proof", "none"):
            if other != suffix:
                for path in record_paths(a.root, plan, b, other).values():
                    if os.path.exists(path):
                        os.remove(path)
        if not suffix:
            continue
        fields = [("check", b["check"]), ("kind", "binary" if suffix == "proof" else "no-test"),
                  ("tree", plan["tree"]), ("toolchain", plan["toolchain"]), ("runner", plan["runner"]),
                  ("env", plan["env"]), ("fingerprint", b["fingerprint"]), ("sha", plan["sha"]),
                  ("source_log", a.log), ("source_time", a.time), ("executed", str(passed.get(b["check"], 0)))]
        for store, path in record_paths(a.root, plan, b, suffix).items():
            if store == "closure" and b.get("uncached"):
                continue
            os.makedirs(os.path.dirname(path), exist_ok=True)
            put(path, "".join(f"{k}={v}\n" for k, v in fields))
    note = "" if verdict else " (the log and the exit code do not add up to a finished run)"
    print(f"gate-proofs: wrote {len(passed)} test binary proof(s) of {len(binaries)} started{note}", file=sys.stderr)
    return 0


def main():
    if sys.argv[1:] == ["tree-id"]:
        print(tree_id())
        return 0
    if sys.argv[1:] == ["host-id"]:
        print(host_id())
        return 0
    if len(sys.argv) == 7 and sys.argv[1] == "write":
        return write(*sys.argv[2:7])
    ap = argparse.ArgumentParser(prog="gate-proofs.py", description="see the head of this file")
    sub = ap.add_subparsers(dest="cmd", required=True)

    def command(name, run, *options):
        p = sub.add_parser(name)
        for o in options:
            p.add_argument(f"--{o}", required=True)
        p.set_defaults(run=run)
        return p

    p = command("fingerprints", cmd_fingerprints, "meta", "trunk", "toolchain", "runner", "skip")
    p.add_argument("packages", nargs="+")
    # --reuse: `tree`, `closure`, both with a comma, or empty for none.
    p = command("plan", cmd_plan, "meta", "fingerprints", "root", "tree", "toolchain", "sha", "runner", "skip", "reuse",
                "out")
    p.add_argument("packages", nargs="+")
    p = command("write-binaries", cmd_write_binaries, "plan", "log", "root", "tree", "toolchain", "time", "target-dir")
    p.add_argument("--rc", type=int, required=True)
    a = ap.parse_args()
    return a.run(a)


if __name__ == "__main__":
    sys.exit(main())

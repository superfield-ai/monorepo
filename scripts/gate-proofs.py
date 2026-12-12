#!/usr/bin/env python3
"""Write the step proofs of one hand run (gate-steps-reuse-proofs-for-identical-trees).

scripts/ci-image-hand-run.sh calls this on the host after the container exits:

    gate-proofs.py write LOG STORE TREE IMAGE TIME

LOG is the run's output. STORE is ~/tmp/monorepo-gate-proofs/<tree>-<image>/. scripts/ci-gates.sh prints, for each
proof-eligible step, a start marker, then before its end marker one line

    ::forge-gate:: proof<TAB><kind><TAB><checks><TAB><mode><TAB><key><TAB><name>

and, for a test step, one `::forge-gate:: proof-skip<TAB><line>` per run-time skip it recorded. A step whose end marker
says ok gets one proof file. A step that failed gets none. A test step gets none when a test failed or when it executed
no test once its run-time skips leave. The file name is the step name with every character but a letter or digit
turned into '-', then '-' and the first 16 hex digits of sha256("<name><TAB><key>"): scripts/ci-gates.sh (proof_file)
looks it up by the same name. The container never writes the store: it is mounted read-only there.

A proof is `field=value` lines: step, kind, mode (when the step depends on it), key, tree, image, source_log,
source_time, checks, and for a test step collected, executed and one skip= line per run-time skip.
"""

import hashlib
import os
import re
import sys
import tempfile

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


def write(log, store, tree, image, when):
    with open(log, encoding="utf-8", errors="replace") as f:
        lines = f.readlines()
    written = 0
    for name, text in proofs(lines, tree, image, log, when):
        fd, tmp = tempfile.mkstemp(dir=store, prefix=".proof.")
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            out.write(text)
        os.replace(tmp, os.path.join(store, name))
        written += 1
    print(f"ci-image-hand-run: wrote {written} step proof(s) to {store}", file=sys.stderr)
    return 0


def main():
    if len(sys.argv) == 7 and sys.argv[1] == "write":
        return write(*sys.argv[2:7])
    print("usage: gate-proofs.py write LOG STORE TREE IMAGE TIME", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())

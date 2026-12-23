#!/usr/bin/env bash
# scripts/replay-symbol-selection.sh — ask `sharp symbol-selection` about past merges of main and write the answers as
# a table (symbol-aware-test-runner-design; docs/technical/test-runner-design.md, "Replay result").
#
#   SHARP_BIN=<sharp> bash scripts/replay-symbol-selection.sh --state DIR [--out FILE]
#
#   --state DIR    where the finished rows are kept. Run again with the same DIR and it does only the missing rows
#   --out FILE     write the table to FILE (default: DIR/symbol-replay.md)
#   --end REV      the newest commit to read (default: main). The selector and the document list come from it too
#   --count N      how many merges (default 100)
#   --only SHA,... replay these merges only. No table is written
#   --against FILE compare the rows with the table in FILE. Exit 1 when an outcome or a reason differs
#   --worktree DIR the detached worktree it checks out in. It is made when missing and must be this script's own
#                  (default: ~/tmp/superfield-worktrees/<repo>/symbol-replay)
#   --timeout N    seconds one sharp call may take (default 900)
#
# The merges are the newest first-parent merges up to --end whose diff against the first parent holds a .rs file. For
# each one, newest first:
#
#   1. Check the merge out in the replay worktree. The base is its first parent.
#   2. Ask level two, the way ci/select-packages.sh does: `all`, or `<n> of <m>` packages. The selector, the package list
#      and .forgectl.yaml come from --end, not from the merge, so every row answers for the rules of one day.
#   3. Run `sharp symbol-selection`, also when level two answers `all`.
#
# A row ends one of three ways:
#
#   narrowed   sharp named the tests that reach the change
#   fallback   sharp answered that the package set stands, or it named a package level two did not choose, which
#              ci/affected-packages.py (attach_symbol) counts as a fallback too
#   error      there is no answer: sharp failed, printed no answer or ran past --timeout, or `cargo metadata` failed
#
# An error never stops the replay. The replay runs no test, so it says nothing about a missed test. A signal ends it with
# no row for the merge in hand. It never fetches from the repository's remote. `cargo metadata` may download a crate the
# host lacks. Each sharp call starts one rust-analyzer, about 2 GB. The calls run one at a time.
set -euo pipefail

die() { echo "replay-symbol-selection: $*" >&2; exit 2; }

repo=$(git rev-parse --show-toplevel) || die "not in a git repository"
common=$(git rev-parse --path-format=absolute --git-common-dir)
state="" out="" end=main count=100 only="" against="" limit=900
wt=$HOME/tmp/superfield-worktrees/$(basename "$(dirname "$common")")/symbol-replay
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || die "$1 needs a value"
  case "$1" in
    --state) state=$2 ;;
    --out) out=$2 ;;
    --end) end=$2 ;;
    --count) count=$2 ;;
    --only) only=$2 ;;
    --against) against=$2 ;;
    --worktree) wt=$2 ;;
    --timeout) limit=$2 ;;
    *) die "unknown option $1" ;;
  esac
  shift 2
done
[ -n "$state" ] || die "--state names the directory that keeps the rows"
sharp=${SHARP_BIN:-}
[ -n "$sharp" ] && [ -x "$sharp" ] || die "SHARP_BIN names no program (cargo build -p sharp --bin sharp)"
[[ "$count" =~ ^[1-9][0-9]*$ && "$limit" =~ ^[1-9][0-9]*$ ]] || die "--count and --timeout take a positive number"
[ -z "$against" ] || [ -f "$against" ] || die "no table at $against"
sharp=$(realpath "$sharp")
end=$(git rev-parse --verify "$end^{commit}") || die "no such commit"
mkdir -p "$state/rows"
state=$(realpath "$state")

# Rows of one state answer for one end, one sharp, one rust-analyzer and one time limit.
analyzer=$(rust-analyzer --version 2>/dev/null || echo "rust-analyzer unknown")
identity=$(printf 'end=%s\nsharp=%s\nanalyzer=%s\ntimeout=%s\n' "$end" "$(sha256sum "$sharp" | cut -c1-16)" "$analyzer" "$limit")
if [ -f "$state/run" ]; then
  [ "$(cat "$state/run")" = "$identity" ] || die "$state holds rows of another run: $(tr '\n' ' ' <"$state/run")"
else
  printf '%s\n' "$identity" >"$state/run"
fi

# The rules of --end.
rules=$state/rules
mkdir -p "$rules"
for f in ci/affected-packages.py ci/select-packages.sh .forgectl.yaml; do
  git show "$end:$f" >"$rules/${f##*/}" || die "$end holds no $f"
done

# The merges, newest first. --no-renames lists a moved file's old path too.
mapfile -t merges < <(python3 - "$end" "$count" "$only" <<'PY'
import subprocess, sys
end, count, only = sys.argv[1], int(sys.argv[2]), [s for s in sys.argv[3].split(",") if s]
git = subprocess.Popen(["git", "log", "--first-parent", "--merges", "--diff-merges=first-parent", "--no-renames",
                        "--name-only", "-z", "--format=%x01%H", end], stdout=subprocess.PIPE, text=True, errors="replace")
found, sha = [], None
for token in git.stdout.read().replace("\x01", "\0\x01").split("\0"):
    token = token.strip("\n")
    if token.startswith("\x01"):
        sha = token[1:]
    elif token.endswith(".rs") and sha and (not found or found[-1] != sha):
        found.append(sha)
if only:
    chosen = [s for s in found if any(s.startswith(o) for o in only)]
    if len(chosen) != len(only):
        sys.exit(f"replay-symbol-selection: --only names {len(only)} merges and {len(chosen)} of them can be replayed")
else:
    chosen = found[:count]
    if len(chosen) < count:
        sys.exit(f"replay-symbol-selection: only {len(chosen)} merges up to {end} change a .rs file")
print("\n".join(chosen))
PY
)
[ "${#merges[@]}" -gt 0 ] || exit 2

# The replay's own worktree. The mark in its git dir is what lets the script force a checkout there and nowhere else.
if [ ! -e "$wt/.git" ]; then
  mkdir -p "$(dirname "$wt")"
  git worktree add -q --detach "$wt" "$end"
  touch "$(git -C "$wt" rev-parse --path-format=absolute --git-dir)/symbol-replay"
fi
wt=$(realpath "$wt")
[ "$wt" != "$repo" ] || die "--worktree is the checkout this script was started in"
[ -f "$(git -C "$wt" rev-parse --path-format=absolute --git-dir)/symbol-replay" ] ||
  die "$wt is not a worktree this script made"
exec 9>"$state/lock"
flock -n 9 || die "another replay is running on $state"

child=""
stop() {
  trap - INT TERM HUP
  # `timeout` leads its own process group, so rust-analyzer goes with sharp.
  if [ -n "$child" ]; then kill -TERM -- "-$child" 2>/dev/null || kill -TERM "$child" 2>/dev/null || true; fi
  echo "replay-symbol-selection: stopped. The finished rows are in $state/rows" >&2
  exit 130
}
trap stop INT TERM HUP

# Run a command under a time limit, so a signal reaches the trap at once.
bounded() { # <seconds> <stdout> <stderr> <command...>
  local seconds=$1 to=$2 err=$3 rc=0
  shift 3
  timeout -k 10 "$seconds" "$@" >"$to" 2>"$err" 9>&- &
  child=$!
  wait "$child" || rc=$?
  child=""
  return "$rc"
}

replay() { # <sha>
  local sha=$1 base work=$state/work error="" level=unknown rc=0 started ended
  base=$(git rev-parse "$sha^1")
  rm -rf "$work"
  mkdir -p "$work"
  : >"$work/symbol.err"
  git -C "$wt" checkout -q --force --detach "$sha"
  git -C "$wt" clean -qfd
  started=$(date +%s%N)
  cd "$wt"
  bounded "$limit" "$work/meta.json" "$work/meta.err" cargo metadata --locked --format-version 1 || rc=$?
  if [ "$rc" != 0 ]; then
    error="cargo metadata failed (exit $rc): $(awk '/^error/ { print; exit }' "$work/meta.err")"
  else
    git diff --name-only --no-renames "$base" "$sha" >"$work/changed"
    git ls-files '*package.json' | grep -v node_modules >"$work/nodes" || true
    git grep -lE 'include_(str|bytes)!\("[^"]*(docs/[^"]*|\.md)"\)' -- '*.rs' >"$work/readers" || true
    # Only the list function is used. Sourcing the file starts nothing.
    # shellcheck source=/dev/null
    (. "$rules/select-packages.sh" && list_ci_packages) >"$work/packages"
    level=$(python3 "$rules/affected-packages.py" --metadata "$work/meta.json" --changed "$work/changed" \
      --readers "$work/readers" --scope "$(paste -sd, "$work/packages"),cdp-runner" --nodes "$work/nodes" \
      --forgectl-yaml "$rules/.forgectl.yaml" 2>"$work/level.err") || level=ALL
    if grep -qE '^(ci/|scripts/|\.forgectl\.yaml$|Cargo\.(lock|toml)$)' "$work/changed"; then level=ALL; fi
    printf '%s\n' "$level" >"$work/level"
    # Level two may answer `all`. Sharp is asked all the same, so that answer hides nothing.
    started=$(date +%s%N)
    bounded "$limit" "$work/symbol.json" "$work/symbol.err" \
      "$sharp" symbol-selection --base "$base" --head "$sha" --metadata "$work/meta.json" || rc=$?
    if [ "$rc" = 124 ] || [ "$rc" = 137 ]; then
      error="sharp ran past ${limit} s"
    elif [ "$rc" != 0 ]; then
      error="sharp failed (exit $rc): $(tail -c 300 "$work/symbol.err" | tr '\n' ' ')"
    fi
  fi
  ended=$(date +%s%N)
  cd "$repo"
  python3 - "$work" "$sha" "$error" "$(((ended - started) / 100000000))" "$wt" <<'PY'
import json, os, re, sys
work, sha, error, tenths, wt = sys.argv[1:]


def lines(name):
    try:
        with open(os.path.join(work, name), encoding="utf-8") as f:
            return [l.strip() for l in f if l.strip()]
    except OSError:
        return []


row = {"sha": sha, "level_two": "unknown", "outcome": "error", "reason": error, "tests": None, "doctests": False,
       "seconds": int(tenths) / 10}
packages, answer, chosen = lines("packages"), lines("level"), []
if os.path.exists(os.path.join(work, "level")):
    chosen = packages if answer == ["ALL"] else [p for p in answer if p in packages]
    row["level_two"] = "all" if answer == ["ALL"] else f"{len(chosen)} of {len(packages)}"
if not error:
    try:
        with open(os.path.join(work, "symbol.json"), encoding="utf-8") as f:
            sel = json.load(f)
        if not isinstance(sel.get("fallback"), bool):
            raise ValueError
    except (OSError, ValueError, AttributeError):
        row["reason"] = "sharp printed no symbol selection"
    else:
        outside = sorted(set(sel.get("selected_packages") or []) - set(chosen) - ({"cdp-runner"} & set(answer)))
        if sel["fallback"]:
            row.update(outcome="fallback", reason=sel.get("fallback_reason") or "sharp fell back without a reason")
        elif outside:
            row.update(outcome="fallback",
                       reason=f"symbol selection reached {', '.join(outside)}, outside the package selection")
        else:
            row.update(outcome="narrowed", reason="", tests=len(sel.get("selected_tests") or []),
                       doctests=bool(sel.get("doctests")))
# One line that a table cell can hold, with no path of this host in it.
reason = row["reason"].replace(wt + "/", "").replace(wt, ".").replace(os.path.expanduser("~"), "~")
row["reason"] = re.sub(r"\s+", " ", reason.replace("`", "").replace("|", "/")).strip()[:240].strip()
path = os.path.join(os.path.dirname(work), "rows", sha + ".json")
with open(path + ".part", "w", encoding="utf-8") as f:
    json.dump(row, f, indent=1)
os.replace(path + ".part", path)
print(f"{sha[:9]} level two {row['level_two']}: {row['outcome']} {row['seconds']:.1f} s {row['reason'][:110]}", file=sys.stderr)
PY
}

for sha in "${merges[@]}"; do
  [ -f "$state/rows/$sha.json" ] || replay "$sha"
done

if [ -z "$only" ]; then out=${out:-$state/symbol-replay.md}; else out=""; fi
python3 - "$state" "$out" "$against" "${merges[@]}" <<'PY'
import collections, datetime, json, os, re, subprocess, sys
state, out, against, merges = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4:]

# The cause of a reason: the text of sharp's own messages (crates/sharp/src/symbol_graph.rs) and of this script.
CAUSES = (
    (r"file added, removed or renamed", "file added, removed or renamed"),
    (r"non-Rust file changed", "non-Rust file changed"),
    (r"TypeScript change", "TypeScript change"),
    (r"embedded document changed", "embedded document changed"),
    (r"build\.rs changed", "build.rs changed"),
    (r"proc-macro crate changed", "proc-macro crate changed"),
    (r"change outside any item", "change outside any item"),
    (r"public API change", "public API change"),
    (r"type definition change", "type definition change"),
    (r"generic (or trait )?signature change|trait signature change", "generic or trait signature change"),
    (r"macro change", "macro change"),
    (r"cfg change", "cfg change"),
    (r"include_str!/include_bytes!/include! change", "include change"),
    (r"no use of ", "no use found"),
    (r"a reference outside any item", "reference outside any item"),
    (r"the reach passed", "reach too large"),
    (r"rust-analyzer error", "rust-analyzer error"),
    (r"symbol selection reached .* outside the package selection", "outside the package selection"),
    (r"cargo metadata failed", "cargo metadata failed"),
    (r"sharp ran past", "sharp timed out"),
    (r"sharp failed|sharp printed no", "sharp failed"),
    (r".* is in no workspace package", "in no workspace package"),
    (r"\w+ .* (added|removed|changed)( kind)?( in |$)", "other item added, removed or changed"),
)
rows = []
for sha in merges:
    with open(os.path.join(state, "rows", sha + ".json"), encoding="utf-8") as f:
        r = json.load(f)
    subject = subprocess.run(["git", "log", "-1", "--format=%s", sha], capture_output=True, text=True, check=True).stdout
    r["catch_up"] = bool(re.match(r"[Mm]erge (main\b|branch 'main')", subject))
    r["cause"] = "" if r["outcome"] == "narrowed" else next((c for p, c in CAUSES if re.match(p, r["reason"])), "other")
    rows.append(r)


def table(header, body, right=()):
    width = [max(3, *(len(str(line[i])) for line in [header, *body])) for i in range(len(header))]
    pad = lambda line: "| " + " | ".join(
        str(c).rjust(width[i]) if i in right else str(c).ljust(width[i]) for i, c in enumerate(line)) + " |"
    rule = "| " + " | ".join("-" * (w - 1) + ":" if i in right else "-" * w for i, w in enumerate(width)) + " |"
    return [pad(header), rule, *(pad(line) for line in body)]


def rate(part, whole):
    return f"{100 * part / whole:.1f}%" if whole else "none"


if out:
    with open(os.path.join(state, "run"), encoding="utf-8") as f:
        run = dict(line.rstrip("\n").split("=", 1) for line in f)
    times = [os.path.getmtime(os.path.join(state, "rows", s + ".json")) for s in merges]
    day = lambda t: datetime.datetime.fromtimestamp(t, datetime.timezone.utc).strftime("%Y-%m-%d")
    n = collections.Counter(r["outcome"] for r in rows)
    own = [r for r in rows if not r["catch_up"]]
    causes = collections.Counter((r["outcome"], r["cause"]) for r in rows if r["outcome"] != "narrowed")
    text = [
        "# Symbol selection replay", "",
        "This page is written by `scripts/replay-symbol-selection.sh`. Do not edit it by hand. It holds the answer of "
        "`sharp symbol-selection` for past merges of `main`. [The test runner design](test-runner-design.md) says what "
        "the numbers mean and what they do not.", "",
        "## Run", "",
        f"- End sha: `{run['end']}`",
        f"- Replayed: {day(min(times))} to {day(max(times))}, UTC",
        f"- Sharp program, sha256: `{run['sharp']}`",
        f"- Analyzer: `{run['analyzer']}`",
        f"- Time limit for one merge: {run['timeout']} s", "",
        "Each merge is compared with its first parent. The level-two rules are those of the end sha. The seconds are the "
        "wall time of one `sharp` call. No test ran, so this page holds no miss rate.", "",
        "## Summary", "",
        "A catch-up merge brought `main` into a branch that `main` then moved to. Its row holds what `main` had gained, "
        "not one feature.", "",
        *table(["Measure", "Value"], [
            ["Merges", len(rows)], ["Narrowed", n["narrowed"]], ["Fallback", n["fallback"]], ["Error", n["error"]],
            ["Fallback rate", rate(n["fallback"], len(rows))],
            ["Catch-up merges", len(rows) - len(own)],
            ["Fallback rate without catch-up merges", rate(sum(r["outcome"] == "fallback" for r in own), len(own))],
        ], right=(1,)), "",
        "## Reasons", "",
        "Sharp stops at the first change it cannot place, so each merge counts once, under the first reason found.", "",
        *table(["Outcome", "Cause", "Merges"],
               [[o, c, k] for (o, c), k in sorted(causes.items(), key=lambda x: (-x[1], x[0]))] or [["none", "none", 0]],
               right=(2,)), "",
        "## Merges", "",
        "Newest first. `package set` means that no test was named and level two's packages stand. `+ doctests` means that "
        "the doctests of those packages run too.", "",
        *table(["Merge", "Catch-up", "Level two", "Outcome", "Tests", "Seconds", "Cause", "Reason"], [
            [f"`{r['sha']}`", "yes" if r["catch_up"] else "no", r["level_two"], r["outcome"],
             "package set" if r["tests"] is None else f"{r['tests']}{' + doctests' if r['doctests'] else ''}",
             f"{r['seconds']:.1f}", r["cause"] or "none", f"`{r['reason']}`" if r["reason"] else "none"] for r in rows
        ], right=(5,)), ""]
    with open(out, "w", encoding="utf-8") as f:
        f.write("\n".join(text))
    print(f"replay-symbol-selection: {len(rows)} rows, {n['narrowed']} narrowed, {n['fallback']} fallback, "
          f"{n['error']} error. Table: {out}")

if against:
    with open(against, encoding="utf-8") as f:
        cells = [[c.strip().strip("`") for c in line.strip().strip("|").split("|")] for line in f if line.startswith("| `")]
    before, bad = {c[0]: (c[3], c[7]) for c in cells if len(c) == 8}, 0
    for r in rows:
        now, was = (r["outcome"], r["reason"] or "none"), before.get(r["sha"])
        same = now == was
        bad += not same
        print(f"{'same' if same else 'DIFFERENT'} {r['sha']} {now[0]}: {now[1]}" + ("" if same else f" (table: {was})"))
    print(f"replay-symbol-selection: {len(rows) - bad} of {len(rows)} rows agree with {against}")
    sys.exit(1 if bad else 0)
PY

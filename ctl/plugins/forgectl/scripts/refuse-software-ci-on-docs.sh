#!/usr/bin/env bash
# PreToolUse hook on the Bash tool: refuse software CI on a change made only of documents
# (`ci-docs-lane-without-cargo-and-docs-only-refusals`).
#
# It refuses (exit 2, the reason on stderr) a command that starts one of these in a checkout whose own
# `scripts/ci-scope.sh` answers `lane=docs`:
#   - `cargo test` or `cargo nextest`
#   - `scripts/gate-packages.sh`
#   - the ci, ctl, platform, full or wham mode of `scripts/ci-gates.sh`
# It reads through what usually stands before a command: `cd DIR &&`, variables, nice, flock, timeout, env, bash -c and
# `scripts/ci-image-hand-run.sh`. The checkout is the one the command runs in after its `cd`.
#
# Everything else exits 0: another command, a checkout with no `scripts/ci-scope.sh`, a change that is code, and
# anything the hook cannot read. CI_DOCS_GUARD=off, in the environment or on the command, turns it off.
#
#   bash refuse-software-ci-on-docs.sh --selftest    # inside the monorepo: its real lane picker on fixture checkouts
set -u

hook() {
  command -v python3 >/dev/null 2>&1 || return 0
  local payload
  payload=$(cat)
  [ "${CI_DOCS_GUARD:-on}" != off ] || return 0
  # Cheap first: most commands name none of these.
  case "$payload" in *cargo* | *gate-packages* | *ci-gates*) ;; *) return 0 ;; esac
  PAYLOAD=$payload python3 - <<'PY'
import sys

sys.path[:] = [p for p in sys.path if p]  # never a module of the checkout
import json, os, re, shlex, subprocess

PREFIXES = {  # a program that runs the command after it: its options that take a value, and its own plain arguments
    "nice": ("-n", 0), "ionice": ("-c -n", 0), "nohup": ("", 0), "time": ("", 0), "exec": ("", 0), "setsid": ("", 0),
    "command": ("", 0), "env": ("-u -C", 0), "sudo": ("-u -g", 0), "stdbuf": ("-i -o -e", 0),
    "timeout": ("-s -k", 1), "flock": ("-w -E", 1), "bash": ("", 0), "sh": ("", 0), "ci-image-hand-run.sh": ("", 0),
}
KEYWORDS = {"if", "then", "else", "elif", "do", "while", "until", "!", "{"}
MODES = {"ci", "ctl", "platform", "full", "wham"}
ASSIGN = re.compile(r"[A-Za-z_]\w*=")


def segments(text):
    """The simple commands of a shell line, each a list of words. A here-document's body is data, not a command."""
    text = re.sub(r"(<<-?\s*(['\"]?)(\w+)\2[^\n]*\n).*?^\s*\3\s*$", r"\1", text, flags=re.S | re.M)
    text = re.sub(r"^\s*#[^\n]*", "", text.replace("\\\n", " "), flags=re.M)
    lexer = shlex.shlex(text, posix=True, punctuation_chars="();<>|&\n")
    lexer.whitespace, lexer.whitespace_split, lexer.commenters = " \t\r", True, ""
    words = []
    for word in lexer:
        if word and not word.strip(";&|()\n"):
            yield words
            words = []
        else:
            words.append(word)
    yield words


def software_ci(words, where):
    """(what the command starts, the directory it starts in), or (None, the directory after it)."""
    while words:
        name = os.path.basename(words[0])
        if ASSIGN.match(words[0]):
            if words[0] == "CI_DOCS_GUARD=off":
                sys.exit(0)
            words = words[1:]
        elif words[0] in KEYWORDS:
            words = words[1:]
        elif name in PREFIXES:
            valued, plain = PREFIXES[name]
            words = words[1:]
            while words and words[0].startswith("-"):
                if name in ("bash", "sh", "flock") and re.fullmatch(r"-[a-z]*c", words[0]):
                    return scan(words[1], where) if len(words) > 1 else (None, where)
                words = words[2 if words[0] in valued.split() else 1:]
            words = words[plain:]
            if name == "flock" and words[:1] == ["-c"]:
                return scan(words[1], where) if len(words) > 1 else (None, where)
        else:
            break
    if not words:
        return None, where
    name, rest = os.path.basename(words[0]), words[1:]
    if name == "export" and "CI_DOCS_GUARD=off" in rest:
        sys.exit(0)
    if name == "cd":
        to = os.path.expandvars(os.path.expanduser(rest[0] if rest else "~"))
        return None, os.path.join(where, to) if where else None
    if name == "cargo":
        verb = next((w for w in rest if not w.startswith(("-", "+"))), "")
        if verb in ("test", "t", "nextest"):
            return f"cargo {verb}", where
    if name == "gate-packages.sh":
        return "scripts/gate-packages.sh", where
    if name == "ci-gates.sh" and rest and rest[0] in MODES:
        return f"scripts/ci-gates.sh {rest[0]}", where
    return None, where


def scan(text, where):
    for words in segments(text):
        started, where = software_ci(words, where)
        if started and docs_only(where):
            print(f"Refused: `{started}` on a docs-only change. Every changed path is a document, so no software CI "
                  "runs for it. Run `bash scripts/ci-gates.sh lane` instead. If the change should reach code, "
                  "`bash scripts/ci-scope.sh` says how it was judged. CI_DOCS_GUARD=off turns this refusal off.",
                  file=sys.stderr)
            sys.exit(2)
    return None, where


def docs_only(where):
    if not where or not os.path.isdir(where):
        return False
    top = subprocess.run(["git", "-C", where, "rev-parse", "--show-toplevel"], capture_output=True, text=True)
    root = top.stdout.strip()
    if top.returncode != 0 or not os.path.isfile(os.path.join(root, "scripts/ci-scope.sh")):
        return False
    lane = subprocess.run(["bash", "scripts/ci-scope.sh"], cwd=root, capture_output=True, text=True, timeout=25)
    return lane.returncode == 0 and lane.stdout.split("\n", 1)[0] == "lane=docs"


try:
    call = json.loads(os.environ["PAYLOAD"])
    if call.get("tool_name", "Bash") == "Bash":
        scan(call["tool_input"]["command"], call.get("cwd") or os.getcwd())
except (ValueError, KeyError, TypeError, AttributeError, OSError, subprocess.SubprocessError):
    pass
PY
  [ $? -ne 2 ] || return 2
}

selftest() {
  local self picker cases=0
  self=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")
  picker=$(dirname "$self")/../../../../scripts/ci-scope.sh
  [ -f "$picker" ] || { echo "refuse-software-ci-on-docs selftest: no scripts/ci-scope.sh beside ctl/" >&2; exit 1; }
  mkdir -p "$HOME/tmp"
  T=$(mktemp -d "$HOME/tmp/refuse-software-ci.XXXXXX")
  trap 'rm -rf "$T"' EXIT
  unset CI_DOCS_GUARD CI_LANES CI_TRUNK
  # Three checkouts: a docs-only change, a changed Rust file, and a docs-only change with no lane picker.
  local kind w
  for kind in docs rust plain; do
    w=$T/$kind
    git init -q -b main "$w"
    git -C "$w" config user.name t
    git -C "$w" config user.email t@example.invalid
    printf "ci:\n  profiles:\n    - name: docs\n      when_only: ['**/*.md']\n" >"$w/.forgectl.yaml"
    mkdir "$w/scripts" "$w/src"
    [ "$kind" = plain ] || cp "$picker" "$w/scripts/ci-scope.sh"
    echo 'fn main() {}' >"$w/src/main.rs"
    echo one >"$w/a.md"
    git -C "$w" add -A
    git -C "$w" commit -q -m base
    git -C "$w" checkout -q -b change
    echo two >"$w/a.md"
    [ "$kind" != rust ] || echo '// two' >>"$w/src/main.rs"
  done
  # answers SCRIPT WANT DIR COMMAND: the hook's exit status is WANT, and a refusal gives a reason.
  answers() {
    local rc=0
    python3 -c 'import json, sys; print(json.dumps({"tool_name": "Bash", "cwd": sys.argv[1], "tool_input": {"command": sys.argv[2]}}))' \
      "$3" "$4" | bash "$1" 2>"$T/err" || rc=$?
    [ "$rc" = "$2" ] || return 1
    [ "$2" != 2 ] || grep -q 'docs-only change' "$T/err"
  }
  expect() {
    answers "$self" "$@" || {
      echo "refuse-software-ci-on-docs selftest: FAIL: wanted exit $1 in $2 for: $3: $(cat "$T/err")" >&2
      exit 1
    }
    cases=$((cases + 1))
  }
  local c
  for c in 'cargo test -p melt-cli' 'cargo +stable test' 'bash scripts/gate-packages.sh melt-cli' \
    'bash scripts/ci-gates.sh ci' './scripts/ci-gates.sh full' 'RUST_LOG=x nice -n 10 cargo test' \
    'nice -n 10 flock -o /x/heavy.lock cargo test' 'timeout 60 bash scripts/ci-gates.sh ctl' \
    'bash scripts/ci-image-hand-run.sh cargo test -p a' "bash -c 'cargo test'" 'ls; if cargo test; then ls; fi' \
    $'ls\ncargo test' 'cargo nextest run -p a'; do
    expect 2 "$T/docs" "$c"
    expect 0 "$T/rust" "$c"
    expect 0 "$T/plain" "$c"
  done
  expect 2 "$T/rust" "cd $T/docs && cargo test"
  expect 2 "$T" "cd docs && cargo test"
  expect 0 "$T/docs" "cd $T/rust && cargo test"
  for c in 'bash scripts/ci-gates.sh docs' 'bash scripts/ci-gates.sh lane --evidence x' 'bash scripts/ci-gates.sh fast' \
    'cargo build' 'echo "cargo test"' 'git commit -m "run cargo test"' 'grep -rn "cargo test" docs' \
    'CI_DOCS_GUARD=off cargo test' $'cat >a.md <<\'EOF\'\ncargo test\nEOF' "echo 'unclosed cargo test"; do
    expect 0 "$T/docs" "$c"
  done
  CI_DOCS_GUARD=off expect 0 "$T/docs" 'cargo test -p melt-cli'
  echo 'not json, cargo' | bash "$self" || { echo "refuse-software-ci-on-docs selftest: FAIL: unreadable input" >&2; exit 1; }
  # Defeat run: the lane lookup always answers code.
  sed 's/^def docs_only(where):$/&\n    return False/' "$self" >"$T/defeat.sh"
  if cmp -s "$self" "$T/defeat.sh" || answers "$T/defeat.sh" 2 "$T/docs" 'cargo test -p melt-cli'; then
    echo "refuse-software-ci-on-docs selftest: FAIL: the refusal passed with a lane lookup that answers code" >&2
    exit 1
  fi
  echo "refuse-software-ci-on-docs selftest: ok ($((cases + 1)) cases, 1 defeat run)"
}

if [ "${1:-}" = --selftest ]; then
  selftest
else
  hook
fi

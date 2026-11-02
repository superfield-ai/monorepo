#!/usr/bin/env bash
# scripts/check-node-disk-ledger.sh — tests for scripts/node-disk-ledger.sh (feature node-disk-ledger-and-budget).
# Covers: budget parse, stable totals across two runs, a target dir at an unusual path is counted (defeat),
# a lowered budget reports a named breach.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
L="$here/node-disk-ledger.sh"
t=$(mktemp -d "${TMPDIR:-$HOME/tmp}/ledger-test.XXXXXX"); trap 'rm -rf "$t"' EXIT
fail() { echo "check-node-disk-ledger: FAIL: $*" >&2; exit 1; }

# 1. Budget parse: shipped file parses, bad files are rejected.
LEDGER_PARSE_ONLY=1 "$L" >/dev/null || fail "shipped budget file does not parse"
bad() { printf '%b' "$2" > "$t/b.conf"; if LEDGER_PARSE_ONLY=1 "$L" --budgets "$t/b.conf" >/dev/null 2>&1; then fail "accepted bad budgets: $1"; fi; }
ok="build=1G\nworktrees=1G\nimages=1G\nvolumes=1G\nagent=1G\n"
printf '# c\n%b' "$ok" > "$t/ok.conf"; LEDGER_PARSE_ONLY=1 "$L" --budgets "$t/ok.conf" >/dev/null || fail "rejected good budgets"
bad "no unit" "build=1\nworktrees=1G\nimages=1G\nvolumes=1G\nagent=1G\n"
bad "unknown class" "${ok}extra=1G\n"
bad "missing class" "build=1G\n"
bad "duplicate" "${ok}build=2G\n"
bad "garbage" "build=lots\nworktrees=1G\nimages=1G\nvolumes=1G\nagent=1G\n"

# 2. Fixture tree with a cargo target dir at an unusual path.
mkdir -p "$t/root/a/b/weird-name-xyz/debug" "$t/wt" "$t/agent"
echo "Signature: 8a477f597d28d172789f06886806bc55 cargo" > "$t/root/a/b/weird-name-xyz/CACHEDIR.TAG"
head -c 62914560 /dev/zero > "$t/root/a/b/weird-name-xyz/debug/blob"
export LEDGER_BUILD_ROOTS="$t/root" LEDGER_WORKTREES_DIR="$t/wt" LEDGER_AGENT_DIRS="$t/agent" LEDGER_DOCKER_DF="$t/none"
printf 'Images\t1.5GB\nLocal Volumes\t512MB\n' > "$t/none"
printf 'build=1G\nworktrees=1G\nimages=1G\nvolumes=1G\nagent=1G\n' > "$t/big.conf"

out1=$("$L" --budgets "$t/big.conf" 2>/dev/null) || [ $? = 2 ] || fail "ledger failed on fixture"
out2=$("$L" --budgets "$t/big.conf" 2>/dev/null) || [ $? = 2 ] || fail "second run failed"
[ "$(echo "$out1" | cut -f1-4)" = "$(echo "$out2" | cut -f1-4)" ] || fail "two runs disagree"
echo "$out1" | awk -F'\t' '$1=="build"{exit !($2>0 && $5 ~ /^1 cargo/)}' || fail "defeat: unusual-path target dir not counted: $out1"
echo "$out1" | awk -F'\t' '$1=="images"{exit !($2==1.50 && $4=="BREACH")}' || fail "images not read from docker df"
echo "$out1" | awk -F'\t' '$1=="volumes"{exit !($2==0.50 && $4=="ok")}' || fail "volumes not read from docker df"
echo "$out1" | awk -F'\t' '$1 ~ /^(worktrees|agent)$/ && NF!=5{exit 1}' || fail "missing class row"

# 3. Defeat: lower the build budget below the total, breach named with gb.
printf 'build=0.001G\nworktrees=1G\nimages=9G\nvolumes=1G\nagent=1G\n' > "$t/low.conf"
set +e; err=$("$L" --budgets "$t/low.conf" 2>&1 >/dev/null); rc=$?; set -e
[ "$rc" = 2 ] || fail "breach exit code was $rc, want 2"
echo "$err" | grep -Eq '^BREACH build: [0-9.]+ GB over budget 0\.001 GB$' || fail "breach not named: $err"
# And a generous budget must not breach.
printf 'build=9G\nworktrees=9G\nimages=9G\nvolumes=9G\nagent=9G\n' > "$t/hi.conf"
"$L" --budgets "$t/hi.conf" >/dev/null 2>&1 || fail "false breach under generous budgets"
echo "check-node-disk-ledger: ok"

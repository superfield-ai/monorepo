#!/usr/bin/env bash
# Defeat runs for order (a): disable one rule tag at a time inside `deny`,
# run that rule's own test, and require it to FAIL. Restores by copy.
set -u
cd "$(git rev-parse --show-toplevel)"
F=crates/flowd/src/docker_api/create_policy.rs
T=crates/flowd/src/docker_api/create_policy_tests.rs
cp "$F" "$F.defeat-bak"
python3 - "$F" <<'EOF'
import sys
p = sys.argv[1]
s = open(p).read()
a = "    if bad {\n        Err(Refusal {"
assert a in s
s = s.replace(a, '    if bad && std::env::var("FORGE_DEFEAT_RULE").as_deref() != Ok(rule) {\n        Err(Refusal {', 1)
open(p, "w").write(s)
EOF
export CARGO_BUILD_JOBS=2
nice cargo test -p forge-flowd --lib docker_api --no-run -q 2>&1 | tail -3
pass=0; fail=0
for t in ${ONLY:-$(grep -oE "^fn refuses_[a-z0-9_]+" "$T" | sed "s/^fn //")}; do
  rule=$(echo "${t#refuses_}" | tr _ -)
  out=$(FORGE_DEFEAT_RULE="$rule" nice cargo test -p forge-flowd --lib "docker_api::create_policy_tests::$t" -q 2>&1)
  if echo "$out" | grep -q 'test result: FAILED'; then
    echo "BITES  $t ($rule)"; pass=$((pass+1))
  else
    echo "MISSES $t ($rule)"; fail=$((fail+1))
  fi
done
cp "$F.defeat-bak" "$F" && rm "$F.defeat-bak"
echo "defeat: $pass bite, $fail miss"

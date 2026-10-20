#!/usr/bin/env bash
# ci.loopback: every curl here talks to the platform server this script starts on 127.0.0.1.
set -euo pipefail

cd "$(dirname "$0")/.."
cargo build --quiet
target_dir=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
test_dir=$(mktemp -d)
server_pid=""
cleanup() {
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$test_dir"
}
trap cleanup EXIT

export PLATFORM_TOKEN=0123456789abcdef0123456789abcdef
# The server binds a port the kernel picks and names it in its ready line, so no port is chosen and
# released for another process to take first.
PLATFORM_BIND="127.0.0.1:0" PLATFORM_DATA_DIR="$test_dir/data" \
  "$target_dir/debug/superfield-platform" >"$test_dir/server.log" 2>&1 &
server_pid=$!
base=""
for _ in $(seq 1 300); do
  base=$(sed -n 's|^platform development server listening on \(http://127\.0\.0\.1:[0-9]*\)$|\1|p' "$test_dir/server.log")
  if [[ -n "$base" ]]; then break; fi
  if ! kill -0 "$server_pid" 2>/dev/null; then break; fi
  sleep 0.1
done
if [[ -z "$base" ]]; then
  echo "the server sent no ready line" >&2
  cat "$test_dir/server.log" >&2
  exit 1
fi
curl -fsS "$base/health" >/dev/null
unauthorized=$(curl -s -o /dev/null -w '%{http_code}' "$base/git/acme/blank.git/info/refs?service=git-upload-pack")
test "$unauthorized" = 401

# The bootstrap token only mints credentials. Everything else needs a minted agent token.
AGENT_TOKEN=$(curl -fsS -X POST "$base/v1/tokens" \
  -H "Authorization: Bearer $PLATFORM_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"sub":"roundtrip","scopes":["repo:create","git:read","git:write"]}' |
  python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])')
bootstrap_create=$(curl -s -o /dev/null -w '%{http_code}' -X POST "$base/v1/repos" \
  -H "Authorization: Bearer $PLATFORM_TOKEN" -H 'Content-Type: application/json' \
  -d '{"owner":"acme","name":"nope"}')
test "$bootstrap_create" = 401

create_repo() {
  curl -fsS -X POST "$base/v1/repos" \
    -H "Authorization: Bearer $AGENT_TOKEN" \
    -H 'Content-Type: application/json' \
    -d "{\"owner\":\"acme\",\"name\":\"$1\"}" >/dev/null
}
git_auth() {
  git -c "http.extraHeader=Authorization: Bearer $AGENT_TOKEN" "$@"
}

# Greenfield: the empty remote exists before the first checkout or commit.
create_repo blank
git_auth clone "$base/git/acme/blank.git" "$test_dir/blank" 2>"$test_dir/clone.log"
git -C "$test_dir/blank" config user.email test@example.com
git -C "$test_dir/blank" config user.name Test
echo first >"$test_dir/blank/README.md"
git -C "$test_dir/blank" add README.md
git -C "$test_dir/blank" commit -qm first
git_auth -C "$test_dir/blank" push origin HEAD:main
git_auth clone "$base/git/acme/blank.git" "$test_dir/blank-copy" >/dev/null 2>&1
test "$(cat "$test_dir/blank-copy/README.md")" = first

# Existing source: add a second remote without removing the original one.
git init -q -b main "$test_dir/existing"
git -C "$test_dir/existing" config user.email test@example.com
git -C "$test_dir/existing" config user.name Test
echo existing >"$test_dir/existing/README.md"
git -C "$test_dir/existing" add README.md
git -C "$test_dir/existing" commit -qm existing
create_repo existing
git -C "$test_dir/existing" remote add superfield "$base/git/acme/existing.git"
git_auth -C "$test_dir/existing" push superfield HEAD:main
git_auth clone "$base/git/acme/existing.git" "$test_dir/existing-copy" >/dev/null 2>&1
test "$(cat "$test_dir/existing-copy/README.md")" = existing

# Large fetch: git gzips a request over about 1 KB, and protocol v2 rides the Git-Protocol header. The edge
# must forward Content-Encoding and Git-Protocol, so a fetch that wants hundreds of refs succeeds and a
# v2 client negotiates v2.
create_repo many
git init -q -b main "$test_dir/many"
git -C "$test_dir/many" config user.email test@example.com
git -C "$test_dir/many" config user.name Test
echo many >"$test_dir/many/README.md"
git -C "$test_dir/many" add README.md
git -C "$test_dir/many" commit -qm many
for i in $(seq 1 600); do
  git -C "$test_dir/many" update-ref "refs/heads/branch-$i" HEAD
  git -C "$test_dir/many" commit -q --allow-empty -m "c$i"
  git -C "$test_dir/many" update-ref "refs/heads/branch-$i" HEAD
done
git -C "$test_dir/many" remote add superfield "$base/git/acme/many.git"
git_auth -C "$test_dir/many" push -q superfield --all
git init -q "$test_dir/many-fetch"
GIT_TRACE_CURL="$test_dir/fetch-curl.log" GIT_TRACE_CURL_NO_DATA=1 \
  git_auth -C "$test_dir/many-fetch" fetch -q "$base/git/acme/many.git" '+refs/heads/*:refs/remotes/o/*'
test "$(git -C "$test_dir/many-fetch" for-each-ref refs/remotes/o | wc -l)" -ge 601
grep -qi 'content-encoding: gzip' "$test_dir/fetch-curl.log"
GIT_TRACE_PACKET="$test_dir/v2.log" git_auth -c protocol.version=2 ls-remote "$base/git/acme/many.git" >/dev/null 2>&1
grep -q 'git< version 2' "$test_dir/v2.log"

echo 'Git round trip passed (greenfield, existing repo, large fetch, protocol v2)'

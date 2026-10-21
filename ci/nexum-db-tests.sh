#!/usr/bin/env bash
# Run nexum's database tests against a fresh database built by the master seed.
#
# No CI gate calls this today (owner decision 18 October 2026): the docker_api
# lane refuses the published host port it needs. It runs on a developer host that
# has Docker. nexum-architecture-and-test-harness replaces it with a testpg
# based harness and brings these tests back into `ci`.
#
# What it does:
#   1. Starts a throwaway pgvector Postgres on Docker. The image name comes from
#      crates/sf-db/tests/common/mod.rs, the constant sf-db's own tests use. The seed creates the `vector` extension, so plain postgres:16 will
#      not do.
#   2. Applies crates/sf-db/seed/schema.sql, the master seed, in one transaction.
#   3. Runs `cargo test -p nexum -- --include-ignored` with DATABASE_URL set and
#      NEXUM_REQUIRE_DB=1. Under that marker a missing database is a loud failure,
#      never a silent skip.
#
# No test is skipped. The embedding weights come from a pinned cache:
# scripts/fetch-embed-weights.sh installs them into NEXUM_MODEL_DIR and checks
# every file against models/embedding.sha256. The CI cache `embed-weights`
# (.forgectl.yaml) holds that directory, so only the first run fetches. Nexum
# itself never reaches the network. A missing or corrupt file fails the
# script on the digest. Never add a skip here unless a plan feature tracks it.
set -euo pipefail

cd "$(dirname "$0")/.."

# CI sets NEXUM_MODEL_DIR to the cache mount. A developer host falls back to a
# per-user directory.
export NEXUM_MODEL_DIR="${NEXUM_MODEL_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/superfield/embed-weights}"
bash scripts/fetch-embed-weights.sh "$NEXUM_MODEL_DIR"

image=$(sed -n 's/^pub const IMAGE: &str = "\(.*\)";$/\1/p' crates/sf-db/tests/common/mod.rs)
if [ -z "$image" ]; then
  echo "nexum-db-tests: found no IMAGE constant in crates/sf-db/tests/common/mod.rs" >&2
  exit 1
fi

id=$(docker run -d --rm --label nexum-db-test=1 -p 127.0.0.1::5432 \
  -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=superfield -e POSTGRES_DB=superfield \
  "$image")
trap 'docker rm -f "$id" >/dev/null 2>&1 || true' EXIT
port=$(docker port "$id" 5432/tcp | head -n1 | sed 's/.*://')

# The entrypoint runs a temporary server first. Only the final server answers over TCP.
ready=""
for _ in $(seq 1 240); do
  if [ "$(docker exec "$id" psql -h 127.0.0.1 -U superfield -d superfield -tAc 'select 1' 2>/dev/null)" = "1" ]; then
    ready=1
    break
  fi
  sleep 1
done
if [ -z "$ready" ]; then
  echo "nexum-db-tests: Postgres in $image never became ready" >&2
  exit 1
fi

docker exec -i -e PGOPTIONS='-c client_min_messages=warning' "$id" \
  psql -q -h 127.0.0.1 -U superfield -d superfield -v ON_ERROR_STOP=1 -1 \
  <crates/sf-db/seed/schema.sql
echo "nexum-db-tests: master seed applied to $image on 127.0.0.1:$port"

DATABASE_URL="postgres://superfield@127.0.0.1:${port}/superfield" NEXUM_REQUIRE_DB=1 \
  cargo test --no-fail-fast -p nexum -- --include-ignored

#!/usr/bin/env bash
# Run nexum's database tests against a fresh database built by the master seed.
#
# `scripts/ci-gates.sh ci` calls this after the main cargo test step. It also
# runs on a developer host that has Docker.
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
# Tests that need the embedding weights are skipped by exact name, and the list
# is printed. The plan tracks them: nexum-local-model-weights replaces the
# runtime weight download, and CI then needs the weights installed. Until both
# land, Embedder::new() cannot load weights here. Each name must still exist,
# so a renamed or deleted test fails this script instead of dropping out of the
# list unseen. Never add a test here unless a plan feature tracks it.
set -euo pipefail

cd "$(dirname "$0")/.."

needs_weights=(
  # crates/nexum/src (lib)
  ai_link::tests::process_ai_links_smoke
  embed::tests::embed_returns_governed_dimension
  embed::tests::embed_is_deterministic
  embed::tests::embed_batch_returns_correct_count
  embed::tests::real_weights_with_flipped_byte_are_refused
  ingest::tests::ingest_fixture_block_and_link_parity
  ingest::tests::reingest_reuses_block_ids
  query::tests::semantic_returns_results_on_seeded_data
  query::tests::hybrid_combines_semantic_and_graph_without_duplicates
  # crates/nexum/tests/integration.rs
  test_ingest_round_trip
  test_ai_linker_and_edge_semantic_search
  test_fulltext_search_finds_ingested_doc
  test_semantic_search_returns_positive_score
  ingest_creates_document_version
  ingest_idempotent_second_run_creates_new_version
  ingest_blocks_have_384_dim_embeddings
  ingest_links_prd_to_background_blocks
  # crates/nexum/tests/offline_weights_probe.rs
  embedder_resolves_governed_weights_offline
)

image=$(sed -n 's/^pub const IMAGE: &str = "\(.*\)";$/\1/p' crates/sf-db/tests/common/mod.rs)
if [ -z "$image" ]; then
  echo "nexum-db-tests: found no IMAGE constant in crates/sf-db/tests/common/mod.rs" >&2
  exit 1
fi

# Every skipped name must be a real test, or the skip list has drifted.
listed=$(cargo test -q -p nexum -- --list --include-ignored 2>/dev/null | sed -n 's/: test$//p')
for t in "${needs_weights[@]}"; do
  if ! grep -qxF "$t" <<<"$listed"; then
    echo "nexum-db-tests: skip list names '$t', which is not a nexum test. Fix the list." >&2
    exit 1
  fi
done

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

echo "nexum-db-tests: skipped until the weights load in CI (nexum-local-model-weights):"
printf '  %s\n' "${needs_weights[@]}"

skip_args=()
for t in "${needs_weights[@]}"; do skip_args+=(--skip "$t"); done

DATABASE_URL="postgres://superfield@127.0.0.1:${port}/superfield" NEXUM_REQUIRE_DB=1 \
  cargo test --no-fail-fast -p nexum -- --include-ignored --exact "${skip_args[@]}"

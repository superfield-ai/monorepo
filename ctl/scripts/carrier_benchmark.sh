#!/usr/bin/env bash
set -euo pipefail

echo "=== Flowd Transport Carrier Benchmark ==="
echo "Date: $(date -u '+%Y-%m-%d %H:%M:%S UTC')"
echo "Host: $(uname -s) $(uname -m), Kernel: $(uname -r)"
echo "CPU: $(lscpu | grep 'Model name:' | sed 's/Model name:[[:space:]]*//')"
echo "Cores: $(nproc) vCPUs"
echo "Memory: $(free -h | awk '/^Mem:/ {print $2}')"
echo ""

# SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) REMOVE: every HTTP_* step in this script builds the
# deleted crates/flowd-proto-http; delete those steps, or the whole benchmark since it only compares the two carriers.
echo "--- 1. Dependency Package Count ---"
GRPC_PKGS=$(cargo tree -p forge-flowd-proto-grpc --prefix none | sort -u | wc -l)
HTTP_PKGS=$(cargo tree --manifest-path crates/flowd-proto-http/Cargo.toml --prefix none | sort -u | wc -l)
CLIENT_PKGS=$(cargo tree -p forge-flowd-client --prefix none | sort -u | wc -l)
echo "forge-flowd-proto-grpc: $GRPC_PKGS unique packages"
echo "forge-flowd-proto-http: $HTTP_PKGS unique packages"
echo "forge-flowd-client (production, gRPC): $CLIENT_PKGS unique packages"
echo ""

echo "--- 2. Release Build & Artifact Size ---"
cargo build --release -p forge-flowd-proto-grpc
cargo build --release --manifest-path crates/flowd-proto-http/Cargo.toml
cargo build --release -p forge-flowd-client

GRPC_LIB_SIZE=$(ls -lh target/release/libforge_flowd_proto_grpc.rlib | awk '{print $5}')
HTTP_LIB_SIZE=$(ls -lh crates/flowd-proto-http/target/release/libforge_flowd_proto_http.rlib | awk '{print $5}')
CLIENT_LIB_SIZE=$(ls -lh target/release/libforge_flowd_client.rlib | awk '{print $5}')

echo "libforge_flowd_proto_grpc.rlib: $GRPC_LIB_SIZE"
echo "libforge_flowd_proto_http.rlib: $HTTP_LIB_SIZE"
echo "libforge_flowd_client.rlib: $CLIENT_LIB_SIZE"
echo ""

echo "--- 3. Clean Build Duration (release) ---"
START_GRPC=$(date +%s%N)
cargo clean -p forge-flowd-proto-grpc
cargo build --release -p forge-flowd-proto-grpc
END_GRPC=$(date +%s%N)
GRPC_DUR_MS=$(( (END_GRPC - START_GRPC) / 1000000 ))
echo "Clean build forge-flowd-proto-grpc: ${GRPC_DUR_MS}ms"

START_HTTP=$(date +%s%N)
cargo clean --manifest-path crates/flowd-proto-http/Cargo.toml
cargo build --release --manifest-path crates/flowd-proto-http/Cargo.toml
END_HTTP=$(date +%s%N)
HTTP_DUR_MS=$(( (END_HTTP - START_HTTP) / 1000000 ))
echo "Clean build forge-flowd-proto-http: ${HTTP_DUR_MS}ms"

echo ""
echo "=== Benchmark Complete ==="

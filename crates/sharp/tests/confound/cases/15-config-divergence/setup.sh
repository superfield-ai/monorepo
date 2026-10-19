#!/usr/bin/env bash
# C5: both sides set the same config key to different values. Not Rust: the
# file is a TOML config read by some other language. Two valid answers.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"

mkdir -p config
cat > config/app.toml <<'EOF'
[retry]
max_retries = 3
backoff_ms = 200
EOF
commit base

branch a
sed -i 's/^max_retries = 3$/max_retries = 5/' config/app.toml
commit "a: more retries for flaky upstream"

branch b
sed -i 's/^max_retries = 3$/max_retries = 1/' config/app.toml
commit "b: fewer retries to cut cost"

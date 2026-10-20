#!/usr/bin/env bash
# A6: a wraps the body in an `if let`, re-indenting every line. b changes
# one value inside the body. The right tree carries b's value inside a's
# wrapper.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_wrap

cat > src/lib.rs <<'EOF'
pub fn handle(input: Option<&str>) -> usize {
    let data = input.unwrap_or("");
    let n = data.len();
    n * 2
}
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
pub fn handle(input: Option<&str>) -> usize {
    if let Some(data) = input {
        let n = data.len();
        return n * 2;
    }
    0
}
EOF
commit "a: guard on input"

branch b
cat > src/lib.rs <<'EOF'
pub fn handle(input: Option<&str>) -> usize {
    let data = input.unwrap_or("");
    let n = data.len();
    n * 3
}
EOF
commit "b: weight is 3"

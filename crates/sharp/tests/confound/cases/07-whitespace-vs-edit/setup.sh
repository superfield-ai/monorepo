#!/usr/bin/env bash
# A5: a reformats the whole file (no token changes). b changes one value.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_whitespace

cat > src/lib.rs <<'EOF'
pub fn scale(x: u32) -> u32 { let k = 2; x * k }
pub fn shift(x: u32) -> u32 { x + 1 }
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
pub fn scale(x: u32) -> u32 {
    let k = 2;
    x * k
}

pub fn shift(x: u32) -> u32 {
    x + 1
}
EOF
commit "a: rustfmt"

branch b
cat > src/lib.rs <<'EOF'
pub fn scale(x: u32) -> u32 { let k = 3; x * k }
pub fn shift(x: u32) -> u32 { x + 1 }
EOF
commit "b: scale by 3"

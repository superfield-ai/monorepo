#!/usr/bin/env bash
# B11b: both sides add a function named `clamp` with different bodies at
# different places in the file. Git merges clean; rustc sees two
# definitions. Both bodies are valid clamps: dilemma.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_same_symbol

cat > src/lib.rs <<'EOF'
use std::fmt::Write as _;

pub fn render(items: &[u32]) -> String {
    let mut s = String::new();
    for i in items {
        let _ = write!(s, "{i} ");
    }
    s
}
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
use std::fmt::Write as _;

pub fn clamp(x: u32) -> u32 {
    x.min(100)
}

pub fn render(items: &[u32]) -> String {
    let mut s = String::new();
    for i in items {
        let _ = write!(s, "{i} ");
    }
    s
}
EOF
commit "a: add clamp at top"

branch b
cat >> src/lib.rs <<'EOF'

pub fn clamp(x: u32) -> u32 {
    if x > 255 {
        255
    } else {
        x
    }
}
EOF
commit "b: add clamp at bottom"

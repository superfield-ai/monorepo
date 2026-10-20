#!/usr/bin/env bash
# A1: both sides insert a different statement after the same line of one
# function. Git sees one overlapping hunk. Both insertions belong in the merge.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_adjacent_insert

cat > src/lib.rs <<'EOF'
pub fn describe(n: i32) -> String {
    let mut out = String::new();
    out.push_str("n=");
    out.push_str(&n.to_string());
    out
}
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
pub fn describe(n: i32) -> String {
    let mut out = String::new();
    out.push_str("[a] ");
    out.push_str("n=");
    out.push_str(&n.to_string());
    out
}
EOF
commit "a: tag output"

branch b
cat > src/lib.rs <<'EOF'
pub fn describe(n: i32) -> String {
    let mut out = String::new();
    out.push_str("[b] ");
    out.push_str("n=");
    out.push_str(&n.to_string());
    out
}
EOF
commit "b: tag output differently"

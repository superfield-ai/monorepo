#!/usr/bin/env bash
# A10: both sides delete the same two dead lines. a also edits the line
# right after them, so a's hunk swallows the deletion and git cannot see
# that the deletions agree. One correct tree: the deletion plus a's edit.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_identical_delete

cat > src/lib.rs <<'EOF'
pub fn total(items: &[u32]) -> u32 {
    let legacy = 0;
    let _ = legacy;
    let sum: u32 = items.iter().sum();
    sum
}
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
pub fn total(items: &[u32]) -> u32 {
    let sum: u32 = items.iter().filter(|&&x| x > 0).sum();
    sum
}
EOF
commit "a: drop dead lines, ignore zeros"

branch b
cat > src/lib.rs <<'EOF'
pub fn total(items: &[u32]) -> u32 {
    let sum: u32 = items.iter().sum();
    sum
}
EOF
commit "b: drop dead lines"

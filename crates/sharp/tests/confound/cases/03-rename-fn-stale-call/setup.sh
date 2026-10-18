#!/usr/bin/env bash
# B1: a renames `total` to `order_total` and updates every existing caller.
# b adds a new caller of the old name in a file a also touched, in a region
# git considers separate. Git merges clean; the tree does not compile.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_rename_fn

cat > src/lib.rs <<'EOF'
pub mod report;

pub fn total(items: &[u32]) -> u32 {
    items.iter().sum()
}

pub fn average(items: &[u32]) -> u32 {
    if items.is_empty() {
        0
    } else {
        total(items) / items.len() as u32
    }
}
EOF
cat > src/report.rs <<'EOF'
use crate::total;

pub fn summary(items: &[u32]) -> String {
    format!("total={}", total(items))
}
EOF
commit base

branch a
sed -i 's/\btotal\b/order_total/g' src/lib.rs src/report.rs
commit "a: rename total to order_total"

branch b
cat >> src/report.rs <<'EOF'

pub fn footer(items: &[u32]) -> String {
    format!("sum={}", total(items))
}
EOF
commit "b: add footer using total"

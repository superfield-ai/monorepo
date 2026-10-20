#!/usr/bin/env bash
# B1 mirrored: the rename is on branch b (the projected branch) and the
# stale caller is on a (the target). Tier-1 propagates renames from "A";
# this case checks the projection does not depend on which side renamed.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_reverse_rename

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
cat >> src/report.rs <<'EOF'

pub fn footer(items: &[u32]) -> String {
    format!("sum={}", total(items))
}
EOF
commit "a: add footer using total"

branch b
sed -i 's/\btotal\b/order_total/g' src/lib.rs src/report.rs
commit "b: rename total to order_total"

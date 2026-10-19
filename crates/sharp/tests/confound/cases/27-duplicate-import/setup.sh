#!/usr/bin/env bash
# B13: both sides add the same `use` line at different anchors. Git merges
# clean with the line twice; rustc rejects the duplicate name. One correct
# tree: the import once, both new functions.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_duplicate_import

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
use std::collections::HashMap;
use std::fmt::Write as _;

pub fn render(items: &[u32]) -> String {
    let mut s = String::new();
    for i in items {
        let _ = write!(s, "{i} ");
    }
    s
}

pub fn counts(items: &[u32]) -> HashMap<u32, usize> {
    let mut m = HashMap::new();
    for i in items {
        *m.entry(*i).or_insert(0) += 1;
    }
    m
}
EOF
commit "a: add counts"

branch b
cat > src/lib.rs <<'EOF'
use std::fmt::Write as _;
use std::collections::HashMap;

pub fn first_index(items: &[u32]) -> HashMap<u32, usize> {
    let mut m = HashMap::new();
    for (idx, i) in items.iter().enumerate() {
        m.entry(*i).or_insert(idx);
    }
    m
}

pub fn render(items: &[u32]) -> String {
    let mut s = String::new();
    for i in items {
        let _ = write!(s, "{i} ");
    }
    s
}
EOF
commit "b: add first_index"

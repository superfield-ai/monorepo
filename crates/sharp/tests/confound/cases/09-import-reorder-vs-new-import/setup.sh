#!/usr/bin/env bash
# A3: a sorts the `use` block. b appends a new `use` and a function that
# needs it. The sorted block and the new line share an anchor.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_imports

cat > src/lib.rs <<'EOF'
use std::collections::HashMap;
use std::fmt::Write as _;
use std::collections::BTreeSet;

pub fn index(words: &[&str]) -> HashMap<String, usize> {
    words.iter().enumerate().map(|(i, w)| (w.to_string(), i)).collect()
}

pub fn unique(words: &[&str]) -> BTreeSet<String> {
    words.iter().map(|w| w.to_string()).collect()
}

pub fn render(words: &[&str]) -> String {
    let mut s = String::new();
    for w in words {
        let _ = write!(s, "{w},");
    }
    s
}
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt::Write as _;

pub fn index(words: &[&str]) -> HashMap<String, usize> {
    words.iter().enumerate().map(|(i, w)| (w.to_string(), i)).collect()
}

pub fn unique(words: &[&str]) -> BTreeSet<String> {
    words.iter().map(|w| w.to_string()).collect()
}

pub fn render(words: &[&str]) -> String {
    let mut s = String::new();
    for w in words {
        let _ = write!(s, "{w},");
    }
    s
}
EOF
commit "a: sort imports"

branch b
cat > src/lib.rs <<'EOF'
use std::collections::HashMap;
use std::fmt::Write as _;
use std::collections::BTreeSet;
use std::collections::VecDeque;

pub fn index(words: &[&str]) -> HashMap<String, usize> {
    words.iter().enumerate().map(|(i, w)| (w.to_string(), i)).collect()
}

pub fn unique(words: &[&str]) -> BTreeSet<String> {
    words.iter().map(|w| w.to_string()).collect()
}

pub fn render(words: &[&str]) -> String {
    let mut s = String::new();
    for w in words {
        let _ = write!(s, "{w},");
    }
    s
}

pub fn queue(words: &[&str]) -> VecDeque<String> {
    words.iter().map(|w| w.to_string()).collect()
}
EOF
commit "b: add queue"

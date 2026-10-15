#!/usr/bin/env bash
# D4: a renames src/util.rs to src/helpers.rs and reformats every line, so
# git's similarity drops and the rename is not detected. b edits one value in
# src/util.rs. Git reports modify/delete. The right tree is helpers.rs with
# b's value.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_rename_file

cat > src/lib.rs <<'EOF'
pub mod util;
EOF
cat > src/util.rs <<'EOF'
pub fn double(x: u32) -> u32 { x * 2 }
pub fn triple(x: u32) -> u32 { x * 3 }
pub fn limit() -> u32 { 10 }
pub fn label() -> &'static str { "util" }
EOF
commit base

branch a
git mv src/util.rs src/helpers.rs
cat > src/helpers.rs <<'EOF'
pub fn double(x: u32) -> u32 {
    x * 2
}

pub fn triple(x: u32) -> u32 {
    x * 3
}

pub fn limit() -> u32 {
    10
}

pub fn label() -> &'static str {
    "util"
}
EOF
cat > src/lib.rs <<'EOF'
pub mod helpers;
EOF
commit "a: move util to helpers and reformat"

branch b
sed -i 's/limit() -> u32 { 10 }/limit() -> u32 { 20 }/' src/util.rs
commit "b: raise limit to 20"

#!/usr/bin/env bash
# Whitepaper §1 manufactured conflict: two unrelated one-line functions on
# adjacent lines, each side edits a different one. Disjoint symbols, one
# textual hunk.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_adjacent_fns

cat > src/lib.rs <<'EOF'
pub fn tax(price: u32) -> u32 { price / 10 }
pub fn tip(price: u32) -> u32 { price / 5 }
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
pub fn tax(price: u32) -> u32 { price * 8 / 100 }
pub fn tip(price: u32) -> u32 { price / 5 }
EOF
commit "a: tax is 8 percent"

branch b
cat > src/lib.rs <<'EOF'
pub fn tax(price: u32) -> u32 { price / 10 }
pub fn tip(price: u32) -> u32 { price * 18 / 100 }
EOF
commit "b: tip is 18 percent"

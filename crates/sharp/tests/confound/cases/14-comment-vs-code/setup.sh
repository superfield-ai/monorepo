#!/usr/bin/env bash
# A7: a rewrites a comment. b edits the code line right under it.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_comment

cat > src/lib.rs <<'EOF'
pub fn price(qty: u32) -> u32 {
    // unit price in cents
    let unit = 250;
    unit * qty
}
EOF
commit base

branch a
sed -i 's|// unit price in cents|// unit price in cents, before tax|' src/lib.rs
commit "a: clarify comment"

branch b
sed -i 's/let unit = 250;/let unit = 275;/' src/lib.rs
commit "b: raise unit price"

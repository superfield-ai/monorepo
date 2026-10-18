#!/usr/bin/env bash
# A1 in a match: both sides add a different arm before the wildcard.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_match_arms

cat > src/lib.rs <<'EOF'
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
}

pub fn apply(op: Op, a: i32, b: i32) -> i32 {
    match op {
        Op::Add => a + b,
        Op::Sub => a - b,
        _ => 0,
    }
}
EOF
commit base

branch a
sed -i 's/^        _ => 0,$/        Op::Mul => a * b,\n        _ => 0,/' src/lib.rs
commit "a: handle Mul"

branch b
sed -i 's/^        _ => 0,$/        Op::Div => if b == 0 { 0 } else { a \/ b },\n        _ => 0,/' src/lib.rs
commit "b: handle Div"

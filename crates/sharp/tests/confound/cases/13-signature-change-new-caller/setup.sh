#!/usr/bin/env bash
# B2: a adds a parameter to `area` and fixes every existing caller. b adds a
# new caller with the old arity. Git merges clean; cargo check fails. The
# missing argument has no mechanical value, so the honest outcome is a
# dilemma, never a clean broken tree.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_signature

cat > src/lib.rs <<'EOF'
pub mod geometry;
pub mod report;
EOF
cat > src/geometry.rs <<'EOF'
pub fn area(side: u32) -> u32 {
    side * side
}
EOF
cat > src/report.rs <<'EOF'
use crate::geometry::area;

pub fn square_report() -> String {
    format!("{}", area(4))
}
EOF
commit base

branch a
cat > src/geometry.rs <<'EOF'
pub fn area(width: u32, height: u32) -> u32 {
    width * height
}
EOF
sed -i 's/area(4)/area(4, 4)/' src/report.rs
commit "a: area takes width and height"

branch b
cat >> src/report.rs <<'EOF'

pub fn tile_report() -> String {
    format!("{}", area(3))
}
EOF
commit "b: add tile report"

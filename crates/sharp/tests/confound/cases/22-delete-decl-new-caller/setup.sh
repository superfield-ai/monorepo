#!/usr/bin/env bash
# B3: a deletes an unused function. b adds a caller of it in another file.
# Git merges clean; the call dangles. Restore or drop is intent: dilemma.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_delete_decl

cat > src/lib.rs <<'EOF'
pub mod dates;
pub mod report;
EOF
cat > src/dates.rs <<'EOF'
pub fn today() -> u32 {
    20261014
}

pub fn format_date(d: u32) -> String {
    format!("{}-{:02}-{:02}", d / 10000, d / 100 % 100, d % 100)
}
EOF
cat > src/report.rs <<'EOF'
use crate::dates::today;

pub fn stamp() -> u32 {
    today()
}
EOF
commit base

branch a
cat > src/dates.rs <<'EOF'
pub fn today() -> u32 {
    20261014
}
EOF
commit "a: drop unused format_date"

branch b
cat >> src/report.rs <<'EOF'

pub fn title() -> String {
    crate::dates::format_date(today())
}
EOF
commit "b: add title using format_date"

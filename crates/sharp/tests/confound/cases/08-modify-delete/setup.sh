#!/usr/bin/env bash
# C3: a deletes src/legacy.rs and its mod line. b edits src/legacy.rs.
# Both resolutions are valid; the honest answer is a dilemma.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_modify_delete

cat > src/lib.rs <<'EOF'
pub mod legacy;

pub fn current() -> &'static str {
    "new"
}
EOF
cat > src/legacy.rs <<'EOF'
pub fn legacy_helper() -> &'static str {
    "old"
}
EOF
commit base

branch a
git rm -q src/legacy.rs
cat > src/lib.rs <<'EOF'
pub fn current() -> &'static str {
    "new"
}
EOF
commit "a: remove legacy module"

branch b
cat > src/legacy.rs <<'EOF'
pub fn legacy_helper() -> &'static str {
    "old (improved)"
}
EOF
commit "b: improve legacy helper"

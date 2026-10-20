#!/usr/bin/env bash
# A4: both sides append a different variant to the same enum.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_enum_variants

cat > src/lib.rs <<'EOF'
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Active,
    Inactive,
}

pub fn is_live(s: Status) -> bool {
    matches!(s, Status::Active)
}
EOF
commit base

branch a
sed -i 's/^    Inactive,$/    Inactive,\n    Pending,/' src/lib.rs
commit "a: add Pending"

branch b
sed -i 's/^    Inactive,$/    Inactive,\n    Archived,/' src/lib.rs
commit "b: add Archived"

#!/usr/bin/env bash
# D4: a renames src/parse.rs to src/text.rs and renames the parameter `s`
# to `input` inside it (a rename-only edit). b edits the expression that
# uses `s` in the old file. Git detects the file rename, then conflicts on
# the line both touched. The right tree is text.rs with b's expression over
# a's parameter name.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_rename_edit_inside

cat > src/lib.rs <<'EOF'
pub mod parse;
EOF
cat > src/parse.rs <<'EOF'
pub fn parse_int(s: &str) -> Option<i64> {
    s.trim().parse().ok()
}

pub fn parse_pair(s: &str) -> Option<(i64, i64)> {
    let (l, r) = s.split_once(',')?;
    Some((parse_int(l)?, parse_int(r)?))
}
EOF
commit base

branch a
git mv src/parse.rs src/text.rs
cat > src/text.rs <<'EOF'
pub fn parse_int(input: &str) -> Option<i64> {
    input.trim().parse().ok()
}

pub fn parse_pair(s: &str) -> Option<(i64, i64)> {
    let (l, r) = s.split_once(',')?;
    Some((parse_int(l)?, parse_int(r)?))
}
EOF
cat > src/lib.rs <<'EOF'
pub mod text;
EOF
commit "a: move parse to text, rename parameter"

branch b
cat > src/parse.rs <<'EOF'
pub fn parse_int(s: &str) -> Option<i64> {
    s.trim().trim_start_matches('+').parse().ok()
}

pub fn parse_pair(s: &str) -> Option<(i64, i64)> {
    let (l, r) = s.split_once(',')?;
    Some((parse_int(l)?, parse_int(r)?))
}
EOF
commit "b: accept a leading plus"

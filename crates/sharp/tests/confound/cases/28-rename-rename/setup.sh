#!/usr/bin/env bash
# C6: both sides rename the same file to different names and update the
# mod line. Git reports rename/rename. Both names are valid: dilemma.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_rename_rename

cat > src/lib.rs <<'EOF'
pub mod util;
EOF
cat > src/util.rs <<'EOF'
pub fn double(x: u32) -> u32 {
    x * 2
}

pub fn triple(x: u32) -> u32 {
    x * 3
}
EOF
commit base

branch a
git mv src/util.rs src/helpers.rs
printf 'pub mod helpers;\n' > src/lib.rs
commit "a: util becomes helpers"

branch b
git mv src/util.rs src/math.rs
printf 'pub mod math;\n' > src/lib.rs
commit "b: util becomes math"

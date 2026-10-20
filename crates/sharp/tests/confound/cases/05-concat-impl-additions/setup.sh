#!/usr/bin/env bash
# A2: both sides append a different method at the end of the same impl block.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_impl_additions

cat > src/lib.rs <<'EOF'
pub struct Counter {
    n: u32,
}

impl Counter {
    pub fn new() -> Self {
        Counter { n: 0 }
    }
}
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
pub struct Counter {
    n: u32,
}

impl Counter {
    pub fn new() -> Self {
        Counter { n: 0 }
    }

    pub fn incr(&mut self) {
        self.n += 1;
    }
}
EOF
commit "a: add incr"

branch b
cat > src/lib.rs <<'EOF'
pub struct Counter {
    n: u32,
}

impl Counter {
    pub fn new() -> Self {
        Counter { n: 0 }
    }

    pub fn get(&self) -> u32 {
        self.n
    }
}
EOF
commit "b: add get"

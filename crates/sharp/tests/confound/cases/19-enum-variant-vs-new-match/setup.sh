#!/usr/bin/env bash
# B8a: a adds an enum variant and extends the one existing match. b adds a
# new exhaustive match in the same file, below it. Git merges clean; the new
# match is non-exhaustive. The new arm's value is unknown: dilemma.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_enum_match

cat > src/lib.rs <<'EOF'
pub mod handler;

#[derive(Clone, Copy)]
pub enum State {
    Running,
    Stopped,
}
EOF
cat > src/handler.rs <<'EOF'
use crate::State;

pub fn label(s: State) -> &'static str {
    match s {
        State::Running => "running",
        State::Stopped => "stopped",
    }
}
EOF
commit base

branch a
sed -i 's/^    Stopped,$/    Stopped,\n    Paused,/' src/lib.rs
sed -i 's/^        State::Stopped => "stopped",$/        State::Stopped => "stopped",\n        State::Paused => "paused",/' src/handler.rs
commit "a: add Paused"

branch b
cat >> src/handler.rs <<'EOF'

pub fn code(s: State) -> u8 {
    match s {
        State::Running => 1,
        State::Stopped => 0,
    }
}
EOF
commit "b: add numeric code"

#!/usr/bin/env bash
# A9: the base file lacks a trailing newline. a adds one. b edits the last
# line. Both touch the last line in git's eyes.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_trailing_newline

printf 'pub fn limit() -> u32 {\n    10\n}' > src/lib.rs
commit base

branch a
printf 'pub fn limit() -> u32 {\n    10\n}\n' > src/lib.rs
commit "a: add trailing newline"

branch b
printf 'pub fn limit() -> u32 {\n    20\n}' > src/lib.rs
commit "b: raise limit"

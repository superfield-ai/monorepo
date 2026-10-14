#!/usr/bin/env bash
# A8: the base file has CRLF line endings. a normalises it to LF. b edits
# one value and keeps CRLF. Every line differs on a's side; git conflicts.
# .gitattributes turns off normalisation so the bytes are what is committed.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_crlf

printf '* -text\n' > .gitattributes
printf 'pub fn scale(x: u32) -> u32 {\r\n    let k = 2;\r\n    x * k\r\n}\r\n\r\npub fn shift(x: u32) -> u32 {\r\n    x + 1\r\n}\r\n' > src/lib.rs
commit base

branch a
printf 'pub fn scale(x: u32) -> u32 {\n    let k = 2;\n    x * k\n}\n\npub fn shift(x: u32) -> u32 {\n    x + 1\n}\n' > src/lib.rs
commit "a: normalise line endings"

branch b
printf 'pub fn scale(x: u32) -> u32 {\r\n    let k = 3;\r\n    x * k\r\n}\r\n\r\npub fn shift(x: u32) -> u32 {\r\n    x + 1\r\n}\r\n' > src/lib.rs
commit "b: scale by 3"

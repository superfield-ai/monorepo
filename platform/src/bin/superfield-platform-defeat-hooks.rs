// The defeat build: the whole Platform binary, `src/main.rs`, compiled with the `defeat-hooks` feature so a test
// can arm a broken gate (`src/defeat.rs`). It is never shipped. Cargo builds it only when that feature is on, and
// the release profile refuses the feature. Tests build it through `platform/tests/common/defeat.rs`.
include!("../main.rs");

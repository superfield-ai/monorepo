# Baseline, 2026-09-29

Repo: `~/superfield/melt`, branch `main`, commit `4494cc0`, clean working tree.

| Gate | Result |
|---|---|
| `cargo check --workspace --all-targets` | pass |
| `cargo clippy --workspace --all-targets` | pass, no warnings |
| `cargo fmt --check` | pass |
| `cargo test --workspace --no-fail-fast` | pass, 673 passed, 0 failed, 0 ignored |
| `melt check` | pass, 849 pending of 1372 rules |
| `melt check --strict` | fail, on the 849 pending |
| `melt lint-tests .` | pass |
| `cargo audit --no-fetch` | one warning, `ttf-parser` unmaintained, through wham |

The full test log was not kept in the repo.

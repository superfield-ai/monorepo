//! Landlock for the unprivileged tier (`docs/design/runtime-unprivileged.md`). The policy builder moved into
//! fastenv (`fastenv::launcher::landlock`, feature `fastenv-launcher-from-melt`). This module keeps the tier's call
//! sites unchanged.

pub(crate) use fastenv::launcher::landlock::*;

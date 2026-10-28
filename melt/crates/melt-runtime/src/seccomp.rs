//! The default seccomp filter of the legacy launcher. The filter, its generated allow list and their tests moved
//! into fastenv (`fastenv::launcher::seccomp`, feature `fastenv-launcher-from-melt`). This module keeps the
//! launcher's call sites and error type unchanged: the programs are byte for byte the ones it compiled before.
//! See `docs/design/runtime.md`, section Seccomp.

use fastenv::launcher::seccomp::ProfileError;
pub(crate) use fastenv::launcher::seccomp::Programs;

use crate::error::{Error, Result};

/// Compile the default programs, with fastenv's error mapped onto the launcher's.
pub(crate) fn default_programs() -> Result<Programs> {
    fastenv::launcher::seccomp::default_programs().map_err(|e| match e {
        ProfileError::Unsupported(m) => Error::Unsupported(m),
        ProfileError::Invalid(m) => Error::Invalid(m),
    })
}

#[cfg(test)]
mod tests {
    /// The legacy launcher still gets both programs, through fastenv.
    #[test]
    fn the_launcher_still_compiles_both_programs() {
        let p = super::default_programs().unwrap();
        assert!(!p.allow.is_empty());
        assert!(!p.clone3.is_empty());
    }
}

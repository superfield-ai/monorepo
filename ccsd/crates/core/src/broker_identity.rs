//! The start-up identity checks every broker process makes, as pure functions
//! so each refusal can be tested without being root.
//!
//! The checks are the operator's guard against a wrong service account. Core's
//! own check of the socket's kernel peer UID is the security boundary.

/// Why a broker process refused to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartRefusal {
    /// The real or effective UID is root.
    Root,
    /// The real or effective UID is not the configured broker UID.
    WrongUid {
        uid: u32,
        euid: u32,
        broker_uid: u32,
    },
    /// No App JWT signer is configured: no `--app-key-path`, and this build
    /// has no fixture signer.
    NoSigner,
}

impl std::fmt::Display for StartRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root => write!(
                f,
                "refusing to run as root: run as the configured broker UID"
            ),
            Self::WrongUid {
                uid,
                euid,
                broker_uid,
            } => write!(
                f,
                "running as uid {uid} (effective {euid}), not the configured broker UID {broker_uid}"
            ),
            Self::NoSigner => write!(
                f,
                "no App JWT signer is configured: pass --app-key-path, the vault path of the \
                 App key core holds (core signs the App JWT, ADR 0002)"
            ),
        }
    }
}

/// Accepts only a process whose real and effective UID both equal
/// `broker_uid`, and never root.
pub fn start_uid_check(uid: u32, euid: u32, broker_uid: u32) -> Result<(), StartRefusal> {
    if uid == 0 || euid == 0 {
        return Err(StartRefusal::Root);
    }
    if uid != broker_uid || euid != broker_uid {
        return Err(StartRefusal::WrongUid {
            uid,
            euid,
            broker_uid,
        });
    }
    Ok(())
}

/// [`start_uid_check`] with this process's real UIDs.
pub fn check_own_identity(broker_uid: u32) -> Result<(), StartRefusal> {
    // SAFETY: getuid and geteuid have no preconditions.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    start_uid_check(uid, euid, broker_uid)
}

/// A broker with no signer refuses to start. `built_in` is whether one is
/// configured: the key path of core's signer, or the test-only fixture signer
/// (feature `test-fixture-app-signer`).
pub fn signer_check(built_in: bool) -> Result<(), StartRefusal> {
    if built_in {
        Ok(())
    } else {
        Err(StartRefusal::NoSigner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_refused_even_when_it_is_the_configured_uid() {
        assert_eq!(start_uid_check(0, 0, 0), Err(StartRefusal::Root));
        assert_eq!(start_uid_check(0, 0, 4242), Err(StartRefusal::Root));
        assert_eq!(start_uid_check(4242, 0, 4242), Err(StartRefusal::Root));
        assert_eq!(start_uid_check(0, 4242, 4242), Err(StartRefusal::Root));
    }

    #[test]
    fn a_uid_other_than_the_broker_uid_is_refused() {
        let wrong = |uid, euid| StartRefusal::WrongUid {
            uid,
            euid,
            broker_uid: 4242,
        };
        assert_eq!(start_uid_check(1000, 1000, 4242), Err(wrong(1000, 1000)));
        assert_eq!(start_uid_check(4242, 1000, 4242), Err(wrong(4242, 1000)));
        assert_eq!(start_uid_check(1000, 4242, 4242), Err(wrong(1000, 4242)));
    }

    #[test]
    fn exactly_the_broker_uid_is_accepted() {
        assert_eq!(start_uid_check(4242, 4242, 4242), Ok(()));
    }

    #[test]
    fn a_build_without_a_signer_refuses_to_start() {
        assert_eq!(signer_check(false), Err(StartRefusal::NoSigner));
        assert_eq!(signer_check(true), Ok(()));
    }
}

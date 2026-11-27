//! The one fault each caller of the seal refusal has (feature
//! `ccsd-incident-block-clear-and-remaining-owed-records`): the seal service
//! no longer authenticates while the journal cannot record the refusal. Each
//! caller's own test module holds its named test and calls in here.

use zeroize::Zeroizing;

use super::*;
use crate::seal::{Binding, Capabilities, Health, SealBackend, SealError, UnsealAuth};

/// The seal of a store whose service was replaced: it answers what core holds
/// already and authenticates no unseal.
struct Replaced(DynSeal);

impl SealBackend for Replaced {
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }

    fn config_digest(&self) -> [u8; 32] {
        self.0.config_digest()
    }

    fn epoch(&self) -> u64 {
        self.0.epoch()
    }

    fn seal(&self, _: &[u8], _: &Binding) -> Result<Vec<u8>, SealError> {
        Err(SealError::ServiceNotAuthenticated)
    }

    fn unseal(
        &self,
        _: &[u8],
        _: &Binding,
        _: &UnsealAuth,
    ) -> Result<Zeroizing<Vec<u8>>, SealError> {
        Err(SealError::ServiceNotAuthenticated)
    }

    fn health(&self) -> Health {
        self.0.health()
    }
}

/// The principals of the seal refusal records the journal holds.
fn refusals(rt: &Runtime) -> Vec<u32> {
    let path = rt.inner.lock().unwrap().cfg.journal_path();
    let mut out = Vec::new();
    crate::journal::replay_readonly(&path, |_, a| {
        if let Some(sa) = a {
            let r = AuditRecord::decode(&sa.bytes).unwrap();
            if r.action == AuditAction::SealServiceRefused as u8 {
                out.push(r.principal_uid);
            }
        }
        Ok(())
    })
    .unwrap();
    out
}

/// `call` meets the replaced service once `writes` more journal writes have
/// succeeded, which are the records it writes before it opens an entry. It is
/// `JournalFault`, the vault is poisoned, and the refusal's record, for `uid`,
/// is owed: written once the journal writes again.
pub(crate) fn owes_its_refusal(
    rt: &Runtime,
    uid: u32,
    writes: u64,
    call: impl FnOnce() -> Option<Refusal>,
) {
    {
        let mut g = rt.inner.lock().unwrap();
        let seal = g.seal.take().expect("a sealed store");
        g.seal = Some(Box::new(Replaced(seal)));
    }
    rt.journal_appends_left(writes);
    assert_eq!(call(), Some(Refusal::JournalFault));
    assert!(rt.inner.lock().unwrap().vault_poisoned);
    assert_eq!(refusals(rt), Vec::<u32>::new());
    rt.journal_appends_left(u64::MAX);
    rt.require_recorded().unwrap();
    assert_eq!(refusals(rt), [uid]);
    rt.require_recorded().unwrap();
    assert_eq!(refusals(rt), [uid], "written once");
    rt.verify_audit().unwrap();
}

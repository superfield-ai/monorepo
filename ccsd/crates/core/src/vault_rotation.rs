//! The vault half of the manual rotation job (ADR 0007, ADR 0005).
//!
//! A rotation keeps one new version of a path as a [`EntryState::Candidate`]:
//! sealed under its own key like any version, never issued and never returned
//! by `latest_active`. Activation flips the candidate to `Active` and the old
//! active version to `Retiring` in one new vault state, so the caller commits
//! one file for both. The old version keeps its key until the provider
//! confirms its retirement, then it is crypto-erased.
//!
//! Every call returns a new vault and leaves `self` unchanged. The caller
//! journals the commit and installs the file (see `rotation_vault_commit`).

use zeroize::Zeroizing;

use super::*;

impl Vault {
    /// The candidate of `path`, if one is staged.
    pub(crate) fn candidate_of(&self, path: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.path == path && e.state == EntryState::Candidate)
    }

    /// The vault with `value` sealed as the candidate `new_version` of `path`.
    /// The active version must be exactly `old_version`, and the path must have
    /// no candidate. Owner, tier and provider are those of the active version.
    #[cfg(test)]
    pub(crate) fn with_candidate(
        &self,
        seal: &dyn SealBackend,
        path: &str,
        old_version: u64,
        new_version: u64,
        value: &[u8],
        now: u64,
    ) -> Result<Vault, VaultFault> {
        self.candidate_with(seal, path, old_version, new_version, value, now, None)
    }

    /// As [`Vault::with_candidate`]. A Tier 2 path needs the quorum key: the
    /// candidate's key is sealed to it, never to `seal`, and the entry carries
    /// the approver tier of that key.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn candidate_with(
        &self,
        seal: &dyn SealBackend,
        path: &str,
        old_version: u64,
        new_version: u64,
        value: &[u8],
        now: u64,
        quorum: Option<&QuorumKey>,
    ) -> Result<Vault, VaultFault> {
        // A code-signing key is never rotated by a provider job (ADR 0040).
        if path.starts_with(SIGNING_KEY_PREFIX) {
            return Err(VaultFault::BadName);
        }
        if value.is_empty() || value.len() > MAX_SECRET_LEN {
            return Err(VaultFault::TooLarge);
        }
        let active = self
            .latest_active(path)
            .filter(|e| e.version == old_version)
            .ok_or(VaultFault::NoSuchSecret)?;
        if active.tier >= 2 && quorum.is_none() {
            return Err(VaultFault::UnsupportedTier);
        }
        if self.candidate_of(path).is_some() {
            return Err(VaultFault::AlreadyImported);
        }
        if new_version <= old_version
            || self
                .entries
                .iter()
                .any(|e| e.path == path && e.version >= new_version)
        {
            return Err(VaultFault::Corrupt);
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err(VaultFault::Full);
        }
        let mut next = self.clone();
        let mut dek = Zeroizing::new([0u8; KEY_LEN]);
        getrandom::fill(&mut dek[..]).map_err(|_| VaultFault::Seal(SealError::Unavailable))?;
        let mut entry = Entry {
            id: random16()?,
            path: path.to_string(),
            version: new_version,
            tier: active.tier,
            owner_uid: active.owner_uid,
            provider: active.provider.clone(),
            state: EntryState::Candidate,
            created: now,
            approver_tier: quorum
                .filter(|_| active.tier == 2)
                .map_or(0, |q| q.approver_tier),
            wrapped_dek: Vec::new(),
            nonce: [0; AEAD_NONCE_LEN],
            ciphertext: Vec::new(),
        };
        let (nonce, ct) = seal::aead_encrypt(&dek, &entry.data_aad(&self.store_id), value)?;
        entry.nonce = nonce;
        entry.ciphertext = ct;
        entry.wrapped_dek = match quorum.filter(|_| entry.tier == 2) {
            Some(q) => quorum::wrap(q, &dek, &entry.data_aad(&self.store_id))?,
            None => seal.seal(&dek[..], &next.binding(seal, entry.id))?,
        };
        next.entries.push(entry);
        next.counter += 1;
        Ok(next)
    }

    /// The vault after activation: the candidate `new_version` becomes
    /// `Active` and the active `old_version` becomes `Retiring`, in one state.
    pub(crate) fn with_activate(
        &self,
        path: &str,
        old_version: u64,
        new_version: u64,
    ) -> Result<Vault, VaultFault> {
        let mut next = self.clone();
        let find = |next: &Vault, v: u64, s: EntryState| {
            next.entries
                .iter()
                .position(|e| e.path == path && e.version == v && e.state == s)
        };
        let old = find(&next, old_version, EntryState::Active).ok_or(VaultFault::NoSuchSecret)?;
        let new =
            find(&next, new_version, EntryState::Candidate).ok_or(VaultFault::NoSuchSecret)?;
        next.entries[old].state = EntryState::Retiring;
        next.entries[new].state = EntryState::Active;
        next.counter += 1;
        Ok(next)
    }

    /// The vault with the entry `version` of `path`, which must be in state
    /// `from` (`Candidate` or `Retiring`), crypto-erased. A retiring version
    /// stays as a `Retired` record. A candidate never was issued, so its entry
    /// is removed and the version number is free for the next rotation (the
    /// active version must stay the newest of the entries that remain).
    pub(crate) fn with_erase(
        &self,
        path: &str,
        version: u64,
        from: EntryState,
    ) -> Result<Vault, VaultFault> {
        let mut next = self.clone();
        let at = next
            .entries
            .iter()
            .position(|e| e.path == path && e.version == version && e.state == from)
            .ok_or(VaultFault::NoSuchSecret)?;
        if from == EntryState::Candidate {
            next.entries.remove(at);
        } else {
            let e = &mut next.entries[at];
            e.state = EntryState::Retired;
            e.wrapped_dek = Vec::new();
            e.ciphertext = Vec::new();
        }
        next.counter += 1;
        Ok(next)
    }

    /// Whether `version` of `path` is in state `s`.
    pub(crate) fn has(&self, path: &str, version: u64, s: EntryState) -> bool {
        self.entries
            .iter()
            .any(|e| e.path == path && e.version == version && e.state == s)
    }
}

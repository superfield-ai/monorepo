//! The vault half of a shard migration (ADR 0019).
//!
//! A migration moves a shard's secrets to a store with a different KEK. The
//! KEK never moves. The data ciphertext of each version is authenticated under
//! its own data key (DEK) and is copied as it is. Each DEK is opened under the
//! source KEK and sealed under a one-time transport key that only the two
//! stores can derive. The target opens it, proves the data ciphertext still
//! authenticates under it, and seals it under its own KEK. No plaintext secret
//! value is produced on either side, and none is in the bundle.
//!
//! Every call returns new values and leaves `self` unchanged.

use zeroize::Zeroizing;

use super::*;

const BUNDLE_DOMAIN: &str = "ccsd-migration-dek-v1";
const BUNDLE_FORMAT: u64 = 2;
/// Most bytes of the entries array of a bundle.
const MAX_BUNDLE: usize = MAX_FILE;

/// What a migration bundle states about its source. The target compares every
/// field with what the operator carried from the source's `begin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationHeader {
    pub id: [u8; 16],
    pub store_id: [u8; 16],
    pub source_incarnation: u64,
    pub source_counter: u64,
    pub source_hash: [u8; 32],
    /// Digest of every entry's identity and data ciphertext. The same on both
    /// sides, because the ciphertext is copied unchanged.
    pub content_digest: [u8; 32],
    /// The source's one-time public key for the transport agreement.
    pub sender_public: Vec<u8>,
    /// The enrollment token's expiry, in clock seconds. The bundle MAC covers
    /// it, so a receipt holder cannot extend it (ADR 0019).
    pub expires_at: u64,
}

impl Vault {
    /// Whether the vault can migrate. A Tier 2 key is sealed to the quorum key
    /// and not to this store. A candidate or retiring version belongs to an open
    /// rotation job. Both are refused rather than half moved.
    pub(crate) fn migratable(&self) -> Result<(), VaultFault> {
        // A migration bundle does not carry sync provenance (ADR 0041).
        if !self.provenance.is_empty() {
            return Err(VaultFault::Unsupported);
        }
        for e in &self.entries {
            if e.tier >= 2 {
                return Err(VaultFault::UnsupportedTier);
            }
            if matches!(e.state, EntryState::Candidate | EntryState::Retiring) {
                return Err(VaultFault::Unsupported);
            }
        }
        Ok(())
    }

    /// Digest over every entry's id, path, version, state and ciphertext.
    pub(crate) fn content_digest(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"ccsd-migration-content-v1\0");
        h.update(self.store_id);
        for e in &self.entries {
            h.update(e.id);
            h.update((e.path.len() as u64).to_le_bytes());
            h.update(e.path.as_bytes());
            h.update(e.version.to_le_bytes());
            h.update([e.state as u8]);
            h.update((e.ciphertext.len() as u64).to_le_bytes());
            h.update(&e.ciphertext);
        }
        h.finalize().into()
    }

    /// Number of entries that hold a key.
    pub(crate) fn live_entries(&self) -> usize {
        self.entries.iter().filter(|e| e.state.holds_key()).count()
    }

    /// The bundle body: header, then every entry with its DEK sealed under the
    /// transport `key`. The caller authenticates the whole body.
    pub(crate) fn export_migration(
        &self,
        seal: &dyn SealBackend,
        key: &[u8; KEY_LEN],
        header: &MigrationHeader,
    ) -> Result<Vec<u8>, VaultFault> {
        self.migratable()?;
        let mut list = Vec::with_capacity(self.entries.len());
        for e in &self.entries {
            let mut moved = e.clone();
            if e.state.holds_key() {
                let dek = seal
                    .unseal(
                        &e.wrapped_dek,
                        &self.binding(seal, e.id),
                        &UnsealAuth::core(),
                    )
                    .map_err(|_| VaultFault::Tampered)?;
                let (nonce, ct) =
                    seal::aead_encrypt(key, &dek_aad(&header.id, &self.store_id, e), &dek)?;
                let mut w = nonce.to_vec();
                w.extend_from_slice(&ct);
                moved.wrapped_dek = w;
            }
            list.push(moved.encode());
        }
        let mut fields = vec![
            codec::uint(BUNDLE_FORMAT),
            codec::bytes(&header.id),
            codec::bytes(&self.store_id),
            codec::uint(self.incarnation),
            codec::uint(self.counter),
            codec::bytes(&header.source_hash),
            codec::bytes(&self.content_digest()),
            codec::bytes(&header.sender_public),
            codec::uint(header.expires_at),
            codec::array(list),
        ];
        if let Some(t) = &self.team {
            fields.push(codec::array(vec![
                codec::bytes(&t.roster),
                codec::bytes(t.policy.as_deref().unwrap_or(&[])),
            ]));
        }
        let out = codec::encode(&codec::array(fields));
        if out.len() > MAX_BUNDLE {
            return Err(VaultFault::TooLarge);
        }
        Ok(out)
    }

    /// Reads only the header of a bundle body, so the target can derive the
    /// transport key before it opens a single DEK.
    pub(crate) fn migration_header(body: &[u8]) -> Result<MigrationHeader, VaultFault> {
        let value = codec::decode_canonical(body, MAX_BUNDLE)?;
        let mut f = Fields::new(&value)?;
        header_of(&mut f)
    }

    /// Opens a bundle body into a vault sealed under `seal`, as incarnation
    /// `source + 1`. Proves every data ciphertext still authenticates under its
    /// DEK and that the content digest matches. Returns the vault, the header
    /// and the number of entries opened.
    pub(crate) fn import_migration(
        body: &[u8],
        key: &[u8; KEY_LEN],
        seal: &dyn SealBackend,
    ) -> Result<(Vault, MigrationHeader, usize), VaultFault> {
        let value = codec::decode_canonical(body, MAX_BUNDLE)?;
        let mut f = Fields::new(&value)?;
        let header = header_of(&mut f)?;
        let mut list = f.array(MAX_ENTRIES)?;
        let team = if f.peek().is_some() {
            let mut a = f.array(2)?;
            let roster = a.blob(MAX_ANCHOR_PART)?.to_vec();
            let policy = a.blob(MAX_ANCHOR_PART)?;
            a.finish()?;
            if roster.is_empty() {
                return Err(VaultFault::Corrupt);
            }
            Some(TeamAnchor {
                roster,
                policy: (!policy.is_empty()).then(|| policy.to_vec()),
            })
        } else {
            None
        };
        f.finish()?;
        let new_incarnation = header
            .source_incarnation
            .checked_add(1)
            .ok_or(VaultFault::Corrupt)?;
        let counter = header
            .source_counter
            .checked_add(1)
            .ok_or(VaultFault::Corrupt)?;
        let mut vault = Vault {
            store_id: header.store_id,
            incarnation: new_incarnation,
            counter,
            kek_epoch: seal.epoch(),
            entries: Vec::new(),
            team,
            provenance: Default::default(),
        };
        // The digest is over the entries as the source held them: the copied
        // ciphertext does not change, so the target computes the same value.
        let mut opened = 0usize;
        while list.remaining() > 0 {
            let v = list.next_value()?;
            let mut ef = Fields::new(v)?;
            let mut e = Entry::decode(&mut ef)?;
            ef.finish()?;
            if e.state.holds_key() {
                if e.wrapped_dek.len() < AEAD_NONCE_LEN + 16 {
                    return Err(VaultFault::Corrupt);
                }
                let (n, ct) = e.wrapped_dek.split_at(AEAD_NONCE_LEN);
                let nonce: [u8; AEAD_NONCE_LEN] = n.try_into().map_err(|_| VaultFault::Corrupt)?;
                let dek =
                    seal::aead_decrypt(key, &nonce, &dek_aad(&header.id, &header.store_id, &e), ct)
                        .map_err(|_| VaultFault::Tampered)?;
                let dk: Zeroizing<[u8; KEY_LEN]> = Zeroizing::new(
                    dek.as_slice()
                        .try_into()
                        .map_err(|_| VaultFault::Tampered)?,
                );
                // The data must authenticate under the key that moved. The
                // plaintext is dropped here and never leaves this call.
                let _proof =
                    seal::aead_decrypt(&dk, &e.nonce, &e.data_aad(&header.store_id), &e.ciphertext)
                        .map_err(|_| VaultFault::Tampered)?;
                let binding = Binding {
                    store_id: header.store_id,
                    store_incarnation: new_incarnation,
                    key_id: e.id,
                    epoch: seal.epoch(),
                    config_digest: seal.config_digest(),
                };
                e.wrapped_dek = seal.seal(&dk[..], &binding)?;
                opened += 1;
            }
            vault.entries.push(e);
        }
        vault.check_invariants()?;
        if vault.content_digest() != header.content_digest {
            return Err(VaultFault::Tampered);
        }
        Ok((vault, header, opened))
    }
}

fn header_of(f: &mut Fields<'_>) -> Result<MigrationHeader, VaultFault> {
    if f.u64()? != BUNDLE_FORMAT {
        return Err(VaultFault::Corrupt);
    }
    let id = f.fixed()?;
    let store_id = f.fixed()?;
    let source_incarnation = f.u64()?;
    let source_counter = f.u64()?;
    let source_hash = f.fixed()?;
    let content_digest = f.fixed()?;
    let sender_public = f.blob(256)?.to_vec();
    let expires_at = f.u64()?;
    Ok(MigrationHeader {
        id,
        store_id,
        source_incarnation,
        source_counter,
        source_hash,
        content_digest,
        sender_public,
        expires_at,
    })
}

/// What a sealed DEK is bound to: the migration, the store and the version.
fn dek_aad(id: &[u8; 16], store_id: &[u8; 16], e: &Entry) -> Vec<u8> {
    codec::encode(&codec::array(vec![
        codec::text(BUNDLE_DOMAIN),
        codec::bytes(id),
        codec::bytes(store_id),
        codec::bytes(&e.id),
        codec::text(&e.path),
        codec::uint(e.version),
    ]))
}

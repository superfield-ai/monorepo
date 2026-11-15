//! The vault half of a seal migration and a KEK rotation (ADR 0026, ADR 0005).
//!
//! [`Vault::resealed`] opens every wrapped data key under the old backend and
//! wraps it under the new one. The data key stays inside this function's
//! zeroizing buffers. Data ciphertext is untouched. Tier 2 keys are sealed to
//! the quorum key, not to the backend, so they are untouched too. Every
//! wrapped key and the manifest tag are bound to the backend's configuration
//! digest and epoch, so a blob wrapped for the old backend never opens under
//! the new one and the reverse.
//!
//! [`Vault::verify_opens`] is the fixture check: it opens every reference
//! under the new backend and decrypts every ciphertext, so a vault that a
//! rewrap damaged is found before activation.
//!
//! The two file readers take no seal. The journal records the manifest hash
//! of the body, so a start can tell which file is the committed one before it
//! knows which backend opens it.

use zeroize::Zeroizing;

use super::*;

impl Vault {
    /// The vault with every backend-sealed key rewrapped from `old` to `new`.
    /// The incarnation is unchanged, the KEK epoch becomes the new backend's
    /// and the counter advances.
    pub(crate) fn resealed(
        &self,
        old: &dyn SealBackend,
        new: &dyn SealBackend,
    ) -> Result<Vault, VaultFault> {
        self.resealed_for(old, new, self.incarnation)
    }

    /// As [`Vault::resealed`], and the vault moves to `incarnation`: every key
    /// is opened under the old backend at the old incarnation and wrapped
    /// under the new backend at the new one. A restore under the operator seal
    /// uses it (ADR 0029), because the old and the new store hold different
    /// service instances.
    pub(crate) fn resealed_for(
        &self,
        old: &dyn SealBackend,
        new: &dyn SealBackend,
        incarnation: u64,
    ) -> Result<Vault, VaultFault> {
        let mut next = self.clone();
        next.incarnation = incarnation;
        next.kek_epoch = new.epoch();
        next.counter += 1;
        for (src, dst) in self.entries.iter().zip(next.entries.iter_mut()) {
            if !src.state.holds_key() || src.tier >= 2 {
                continue;
            }
            let dek = old
                .unseal(
                    &src.wrapped_dek,
                    &self.binding(old, src.id),
                    &UnsealAuth::core(),
                )
                .map_err(|_| VaultFault::Tampered)?;
            let binding = Binding {
                store_id: self.store_id,
                store_incarnation: incarnation,
                key_id: src.id,
                epoch: new.epoch(),
                config_digest: new.config_digest(),
            };
            dst.wrapped_dek = new.seal(&dek[..], &binding)?;
        }
        Ok(next)
    }

    /// Opens every backend-sealed reference under `seal` and decrypts its
    /// data. Returns how many entries opened. Any failure is `Tampered`.
    pub(crate) fn verify_opens(&self, seal: &dyn SealBackend) -> Result<usize, VaultFault> {
        let mut n = 0;
        for e in &self.entries {
            if !e.state.holds_key() || e.tier >= 2 {
                continue;
            }
            let dek = seal
                .unseal(
                    &e.wrapped_dek,
                    &self.binding(seal, e.id),
                    &UnsealAuth::core(),
                )
                .map_err(|_| VaultFault::Tampered)?;
            let key: Zeroizing<[u8; KEY_LEN]> = Zeroizing::new(
                dek.as_slice()
                    .try_into()
                    .map_err(|_| VaultFault::Tampered)?,
            );
            seal::aead_decrypt(&key, &e.nonce, &e.data_aad(&self.store_id), &e.ciphertext)
                .map_err(|_| VaultFault::Tampered)?;
            n += 1;
        }
        Ok(n)
    }

    /// Whether `seal` opens any backend-sealed reference of this vault. The
    /// old material of a finished migration must open none.
    pub(crate) fn opens_with(&self, seal: &dyn SealBackend) -> bool {
        self.entries.iter().any(|e| {
            e.state.holds_key()
                && e.tier < 2
                && seal
                    .unseal(
                        &e.wrapped_dek,
                        &self.binding(seal, e.id),
                        &UnsealAuth::core(),
                    )
                    .is_ok()
        })
    }

    /// How many entries a seal migration rewraps.
    pub(crate) fn sealed_entries(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.state.holds_key() && e.tier < 2)
            .count()
    }

    /// The body of a vault file, framing checked, with no seal needed.
    fn file_body(bytes: &[u8]) -> Option<&[u8]> {
        if bytes.len() < 16 || bytes.len() > MAX_FILE || &bytes[..8] != MAGIC {
            return None;
        }
        let blen = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        let end = 12usize.checked_add(blen)?;
        bytes.get(12..end)
    }

    /// The manifest hash the journal records, computed from the file alone.
    pub(crate) fn file_hash(bytes: &[u8]) -> Option<[u8; 32]> {
        Vault::file_body(bytes).map(manifest_hash)
    }

    /// The KEK epoch the file's body names. Trust it only after
    /// [`Vault::file_hash`] matched the journal.
    pub(crate) fn file_kek_epoch(bytes: &[u8]) -> Option<u64> {
        let body = Vault::file_body(bytes)?;
        let value = codec::decode_canonical(body, MAX_FILE).ok()?;
        let mut f = Fields::new(&value).ok()?;
        f.u64().ok()?;
        f.fixed::<16>().ok()?;
        f.u64().ok()?;
        f.u64().ok()?;
        f.u64().ok()
    }
}

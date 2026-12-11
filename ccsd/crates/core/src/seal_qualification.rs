//! The seal qualification suite: the checks ADR 0005 ("Validation") asks of
//! every [`SealBackend`] before it is used, run against a live backend. The
//! software seal runs it in every `cargo test` (`seal_qualification_tests`);
//! the PKCS#11 seal runs it against a software token in the hand run
//! `tests/pkcs11_seal_qualification.rs`.
//!
//! The suite seals synthetic keys only and returns no plaintext: it reports
//! each check by name. A backend that cannot run (`Health::Unavailable`) fails
//! the first check. The fail-closed case for a backend whose key store is gone
//! is the caller's to stage (a token removed, a service stopped): this suite
//! sees one live backend and one other instance.

use crate::seal::{Binding, Health, SealBackend, SealError, UnsealAuth, MAX_PLAINTEXT};

/// One passed check per line, `PASS <name>: <detail>`.
pub type Report = Vec<String>;

fn binding(b: &dyn SealBackend, n: u8) -> Binding {
    Binding {
        store_id: [n; 16],
        store_incarnation: 1,
        key_id: [n.wrapping_add(1); 16],
        epoch: b.epoch(),
        config_digest: b.config_digest(),
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Runs every check against `backend`. `other` is a second instance of the
/// same kind with its own key: a blob of one must never open under the other.
/// The first failed check is the `Err`, by name.
pub fn qualify(backend: &dyn SealBackend, other: &dyn SealBackend) -> Result<Report, String> {
    let auth = UnsealAuth::core();
    let mut r = Report::new();
    let fail = |name: &str, why: String| Err(format!("FAIL {name}: {why}"));

    // 1. Ready, and honest about what it is.
    if backend.health() != Health::Ready {
        return fail("health", "the backend is not ready".into());
    }
    let caps = backend.capabilities();
    if caps.hardened || caps.profile.contains("hardened") {
        return fail(
            "honest-capabilities",
            format!("{caps:?} claims hardened before any qualification of hardware"),
        );
    }
    if caps.profile.contains("hardware") {
        return fail(
            "honest-capabilities",
            format!("{caps:?} names hardware it cannot prove"),
        );
    }
    r.push(format!(
        "PASS health-and-capabilities: profile {} name {} key bytes return to process {} resists host root {} hardened {}",
        caps.profile, caps.name, caps.key_bytes_return_to_process, caps.resists_host_root, caps.hardened
    ));

    // 2. Round trip, and no plaintext in the blob.
    let key: Vec<u8> = (0u8..32)
        .map(|i| i.wrapping_mul(37).wrapping_add(11))
        .collect();
    let b = binding(backend, 7);
    let blob = backend
        .seal(&key, &b)
        .map_err(|e| format!("FAIL roundtrip: seal {e:?}"))?;
    let back = backend
        .unseal(&blob, &b, &auth)
        .map_err(|e| format!("FAIL roundtrip: unseal {e:?}"))?;
    if back.as_slice() != key.as_slice() {
        return fail("roundtrip", "unseal returned other bytes".into());
    }
    if contains(&blob, &key) {
        return fail("roundtrip", "the blob holds the plaintext".into());
    }
    r.push(format!("PASS roundtrip: {} byte blob", blob.len()));

    // 3. Every binding field is authenticated.
    let mut fields = 0;
    for (name, changed) in [
        ("store_id", {
            let mut x = b;
            x.store_id[0] ^= 1;
            x
        }),
        ("store_incarnation", {
            let mut x = b;
            x.store_incarnation += 1;
            x
        }),
        ("key_id", {
            let mut x = b;
            x.key_id[15] ^= 0x80;
            x
        }),
        ("epoch", {
            let mut x = b;
            x.epoch += 1;
            x
        }),
        ("config_digest", {
            let mut x = b;
            x.config_digest[0] ^= 1;
            x
        }),
    ] {
        match backend.unseal(&blob, &changed, &auth) {
            Err(SealError::InvalidBinding) | Err(SealError::CorruptBlob) => fields += 1,
            other => {
                return fail(
                    "binding",
                    format!("a changed {name} gave {:?}", other.map(|_| "plaintext")),
                )
            }
        }
    }
    r.push(format!(
        "PASS binding: {fields} of 5 binding fields changed, each refused"
    ));

    // 4. Every bit flip, truncation and extension is refused.
    for i in 0..blob.len() {
        for bit in [0x01u8, 0x80] {
            let mut t = blob.clone();
            t[i] ^= bit;
            if backend.unseal(&t, &b, &auth).is_ok() {
                return fail(
                    "tamper",
                    format!("a flip of bit {bit:#x} at byte {i} opened"),
                );
            }
        }
    }
    for len in 0..blob.len() {
        if backend.unseal(&blob[..len], &b, &auth).is_ok() {
            return fail("tamper", format!("a truncation to {len} bytes opened"));
        }
    }
    let mut longer = blob.clone();
    longer.push(0);
    if backend.unseal(&longer, &b, &auth).is_ok() {
        return fail("tamper", "an extension by one byte opened".into());
    }
    r.push(format!(
        "PASS tamper: {} bit flips, {} truncations and 1 extension refused",
        blob.len() * 2,
        blob.len()
    ));

    // 5. Nonces never repeat.
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..64 {
        let x = backend
            .seal(&key, &b)
            .map_err(|e| format!("FAIL nonce: seal {e:?}"))?;
        if !seen.insert(x) {
            return fail("nonce", "two seals of one key gave one blob".into());
        }
    }
    r.push("PASS nonce: 64 seals of one key under one binding, 64 distinct blobs".into());

    // 6. A seal outside the backend's own binding or size is refused.
    let mut wrong = b;
    wrong.epoch += 1;
    if backend.seal(&key, &wrong) != Err(SealError::InvalidBinding) {
        return fail("seal-binding", "a seal for another epoch was made".into());
    }
    let mut wrong = b;
    wrong.config_digest[31] ^= 1;
    if backend.seal(&key, &wrong) != Err(SealError::InvalidBinding) {
        return fail(
            "seal-binding",
            "a seal for another configuration was made".into(),
        );
    }
    if backend.seal(&vec![0u8; MAX_PLAINTEXT + 1], &b).is_ok() {
        return fail(
            "seal-binding",
            "a plaintext over the bound was sealed".into(),
        );
    }
    r.push(
        "PASS seal-binding: other epoch, other configuration and oversize plaintext refused".into(),
    );

    // 7. Another instance cannot open this one's blob, under either binding.
    // Where both share a configuration digest (the software seal's digest is
    // its epoch), the blob's own binding reaches the other's key, so this
    // checks the key itself.
    let ob = Binding {
        epoch: other.epoch(),
        config_digest: other.config_digest(),
        ..b
    };
    if other.unseal(&blob, &ob, &auth).is_ok() || other.unseal(&blob, &b, &auth).is_ok() {
        return fail("other-instance", "another instance opened the blob".into());
    }
    let theirs = other
        .seal(&key, &ob)
        .map_err(|e| format!("FAIL other-instance: seal {e:?}"))?;
    if backend.unseal(&theirs, &b, &auth).is_ok() || backend.unseal(&theirs, &ob, &auth).is_ok() {
        return fail(
            "other-instance",
            "this instance opened the other's blob".into(),
        );
    }
    r.push("PASS other-instance: neither instance opens the other's blob".into());
    Ok(r)
}

/// Whether `blob` opens under `binding` to exactly `expected`: `Ok(())`, or
/// the backend's refusal (`CorruptBlob` when it opens to other bytes). It
/// returns no plaintext, so a qualification run outside this crate can show
/// that a blob made before a fault opens after it.
pub fn opens_to(
    backend: &dyn SealBackend,
    blob: &[u8],
    binding: &Binding,
    expected: &[u8],
) -> Result<(), SealError> {
    let got = backend.unseal(blob, binding, &UnsealAuth::core())?;
    if got.as_slice() == expected {
        Ok(())
    } else {
        Err(SealError::CorruptBlob)
    }
}

#[cfg(test)]
#[path = "seal_qualification_tests.rs"]
mod tests;

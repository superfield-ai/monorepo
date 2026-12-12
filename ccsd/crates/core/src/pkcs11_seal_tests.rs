//! What the PKCS#11 seal does with no token, in every `cargo test`. The
//! qualification against a real software token is the hand run
//! `tests/pkcs11_seal_qualification.rs`.

use super::*;

fn cfg(dir: &Path, module: &Path) -> Pkcs11SealConfig {
    Pkcs11SealConfig {
        module: module.to_path_buf(),
        token_label: "ccsd-seal".into(),
        pin: Zeroizing::new("1234".into()),
        key_label: "ccsd-kek-wrap".into(),
        dir: dir.to_path_buf(),
    }
}

fn private() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

#[test]
fn no_module_fails_closed_with_no_fallback() {
    let d = private();
    let missing = d.path().join("no-such-pkcs11-module.so");
    let e = Pkcs11Seal::create(cfg(&d.path().join("seal"), &missing)).unwrap_err();
    assert_eq!(e, SealError::Unavailable);
    // Nothing was left behind that a later open could take for a KEK.
    assert!(!d.path().join("seal").join(WRAPPED_KEK_FILE).exists());
    assert_eq!(
        Pkcs11Seal::open(cfg(&d.path().join("seal"), &missing)).unwrap_err(),
        SealError::Unavailable
    );
}

#[test]
fn a_wrapped_kek_with_no_module_fails_closed() {
    // A well-formed wrapped KEK on disk is useless without the token: the open
    // reads the file, then fails at the module, and never reads a key from disk.
    let d = private();
    let dir = d.path().join("seal");
    private_dir(&dir).unwrap();
    let mut raw = MAGIC.to_vec();
    raw.extend_from_slice(&1u64.to_le_bytes());
    raw.resize(FILE_LEN, 0x5a);
    std::fs::write(dir.join(WRAPPED_KEK_FILE), &raw).unwrap();
    std::fs::set_permissions(
        dir.join(WRAPPED_KEK_FILE),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    assert!(read_wrapped(&dir).is_ok());
    let e = Pkcs11Seal::open(cfg(&dir, &d.path().join("gone.so"))).unwrap_err();
    assert_eq!(e, SealError::Unavailable);
}

#[test]
fn a_wrapped_kek_file_others_can_read_or_of_the_wrong_size_is_refused() {
    let d = private();
    let dir = d.path().join("seal");
    private_dir(&dir).unwrap();
    let f = dir.join(WRAPPED_KEK_FILE);
    let mut raw = MAGIC.to_vec();
    raw.extend_from_slice(&1u64.to_le_bytes());
    raw.resize(FILE_LEN, 1);
    std::fs::write(&f, &raw).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        read_wrapped(&dir).is_err(),
        "a world-readable file was read"
    );
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(read_wrapped(&dir).is_ok());
    raw.push(0);
    std::fs::write(&f, &raw).unwrap();
    assert!(read_wrapped(&dir).is_err(), "a long file was read");
    raw.truncate(FILE_LEN);
    raw[8..16].copy_from_slice(&0u64.to_le_bytes());
    std::fs::write(&f, &raw).unwrap();
    assert!(read_wrapped(&dir).is_err(), "epoch 0 was read");
}

#[test]
fn the_capabilities_name_the_software_token_tier_and_never_hardware() {
    assert_eq!(PKCS11_SEAL_TIER, "pkcs11-software-token");
    assert!(!PKCS11_SEAL_TIER.contains("hardware"));
}

//! The PKCS#11 adapter's checks that need no token. The ceremony against a
//! real software token is `tests/pkcs11_ceremony.rs` (hand run, declared in
//! `ci/not-run-in-ci.tsv`).

use super::*;
use crate::approval::{SoftwareApprover, DOMAIN};
use p256::ecdsa::signature::hazmat::PrehashSigner;

fn good_attrs() -> Vec<Attribute> {
    vec![
        Attribute::Sign(true),
        Attribute::Sensitive(true),
        Attribute::Extractable(false),
        Attribute::AlwaysSensitive(true),
        Attribute::NeverExtractable(true),
        Attribute::Local(true),
        Attribute::EcParams(P256_EC_PARAMS.to_vec()),
        Attribute::Id(b"k".to_vec()),
    ]
}

fn with(mut attrs: Vec<Attribute>, replace: Attribute) -> Vec<Attribute> {
    let t = replace.attribute_type();
    for a in attrs.iter_mut() {
        if a.attribute_type() == t {
            *a = replace.clone();
        }
    }
    attrs
}

#[test]
fn a_missing_module_fails_by_name_and_never_falls_back() {
    let path = Path::new("/nonexistent/ccsd-test/libnothing-pkcs11.so");
    match Pkcs11Module::load(path) {
        Err(Pkcs11Fault::Load { path: p, .. }) => {
            assert_eq!(p, path);
            let shown = Pkcs11Module::load(path).unwrap_err().to_string();
            assert!(shown.contains("libnothing-pkcs11.so"), "{shown}");
        }
        other => panic!("a missing module must be a named load fault, got {other:?}"),
    }
}

#[test]
fn a_file_that_is_not_a_pkcs11_module_is_refused_by_name() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("not-a-module.so");
    std::fs::write(&path, b"not an ELF object").unwrap();
    assert!(matches!(
        Pkcs11Module::load(&path),
        Err(Pkcs11Fault::Load { .. })
    ));
}

#[test]
fn only_a_key_generated_in_the_token_and_never_extractable_is_accepted() {
    assert_eq!(check_private_attributes(&good_attrs()), Ok(()));
    for (bad, why) in [
        (Attribute::Extractable(true), "key is or was extractable"),
        (
            Attribute::NeverExtractable(false),
            "key is or was extractable",
        ),
        (Attribute::Sensitive(false), "key is or was not sensitive"),
        (
            Attribute::AlwaysSensitive(false),
            "key is or was not sensitive",
        ),
        (
            Attribute::Local(false),
            "key was not generated on the token",
        ),
        (Attribute::Sign(false), "key may not sign"),
        (
            Attribute::EcParams(vec![0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22]),
            "not a P-256 key",
        ),
    ] {
        assert_eq!(
            check_private_attributes(&with(good_attrs(), bad.clone())),
            Err(Pkcs11Fault::KeyPolicy(why)),
            "{bad:?}"
        );
    }
    // An attribute the token does not report is a refusal, never a default.
    let missing: Vec<Attribute> = good_attrs()
        .into_iter()
        .filter(|a| a.attribute_type() != AttributeType::Local)
        .collect();
    assert!(check_private_attributes(&missing).is_err());
}

#[test]
fn the_public_point_is_read_from_der_or_bare_and_must_be_on_p256() {
    let a = SoftwareApprover::generate("a").unwrap();
    let point = a.public_key();
    let mut der = vec![0x04, 0x41];
    der.extend_from_slice(&point);
    assert_eq!(ec_point_from_der(&der).unwrap(), point);
    assert_eq!(ec_point_from_der(&point).unwrap(), point);
    let mut off_curve = point;
    off_curve[64] ^= 1;
    assert!(ec_point_from_der(&off_curve).is_err());
    assert!(ec_point_from_der(&der[..40]).is_err());
    let mut wrong_len = der.clone();
    wrong_len[1] = 0x40;
    assert!(ec_point_from_der(&wrong_len).is_err());
}

#[test]
fn a_token_signature_is_checked_and_put_in_low_s_form() {
    let key = crate::keys::random_signing_key().unwrap();
    let public = crate::keys::public_key(&key);
    let digest = crate::approval::hash(&[DOMAIN, b"request"].concat());
    let sig: Signature = key.sign_prehash(&digest).unwrap();
    let low = sig.normalize_s();
    // A high-S signature, as a token may return, is normalized.
    let high = Signature::from_scalars(low.r().to_bytes(), (-*low.s()).to_bytes()).unwrap();
    for raw in [low.to_bytes(), high.to_bytes()] {
        assert_eq!(
            normalize_token_signature(&raw, &public, &digest).unwrap(),
            <[u8; 64]>::from(low.to_bytes())
        );
    }
    // A signature over another digest, or by another key, is refused.
    let other = crate::approval::hash(b"other");
    assert_eq!(
        normalize_token_signature(&low.to_bytes(), &public, &other),
        Err(ApprovalFault::BadSignature)
    );
    let stranger = crate::keys::public_key(&crate::keys::random_signing_key().unwrap());
    assert_eq!(
        normalize_token_signature(&low.to_bytes(), &stranger, &digest),
        Err(ApprovalFault::BadSignature)
    );
    assert_eq!(
        normalize_token_signature(&[0; 70], &public, &digest),
        Err(ApprovalFault::BadSignature)
    );
}

#[test]
fn the_tier_label_is_pkcs11_software_token_and_never_hardware() {
    assert_eq!(PKCS11_SOFTWARE_TOKEN_TIER, "pkcs11-software-token");
    assert!(!PKCS11_SOFTWARE_TOKEN_TIER.contains("hardware"));
    let a = SoftwareApprover::generate("a").unwrap();
    assert_eq!(a.tier_label(), "software");
}

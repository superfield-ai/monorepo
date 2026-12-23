//! The interim sealed-file credential source loads a key sealed under master keys written by
//! `melt_cred::keyfile`, and refuses a missing or group/world-readable file.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use common::{client_with, Double, BIG_CAP, SENTINEL_KEY};
use melt_cred::keyfile;
use melt_inference::{
    ApiKey, CredentialError, CredentialSource, InferenceRequest, ReferenceProvider,
    SealedFileSource,
};

/// A fresh directory under cargo's per-target scratch directory.
fn scratch(tag: &str) -> PathBuf {
    let d = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("melt-inference-cred-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn sealed(tag: &str) -> (PathBuf, SealedFileSource) {
    let d = scratch(tag);
    keyfile::generate(&d.join("master"), 1).unwrap();
    let src = SealedFileSource::new(d.join("master"), d.join("api-key")).with_context("provider-a");
    src.seal(&ApiKey::new(SENTINEL_KEY)).unwrap();
    (d, src)
}

#[test]
fn a_key_sealed_under_a_keyfile_loads() {
    let (d, src) = sealed("load");
    assert_eq!(
        fs::metadata(d.join("api-key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let key = src.load().unwrap();
    assert_eq!(key.expose(), SENTINEL_KEY);
    // The sealed file holds an envelope, not the key.
    assert!(!fs::read_to_string(d.join("api-key"))
        .unwrap()
        .contains(SENTINEL_KEY));
    // Sealing again refuses to overwrite.
    assert!(matches!(
        src.seal(&ApiKey::new("other")),
        Err(CredentialError::Exists)
    ));
    // Another context does not open it.
    let other =
        SealedFileSource::new(d.join("master"), d.join("api-key")).with_context("provider-b");
    assert!(matches!(other.load(), Err(CredentialError::Unseal)));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn a_missing_file_is_refused() {
    let (d, _) = sealed("missing");
    let no_master =
        SealedFileSource::new(d.join("nope"), d.join("api-key")).with_context("provider-a");
    assert!(matches!(
        no_master.load(),
        Err(CredentialError::MasterKeys(_))
    ));
    let no_sealed =
        SealedFileSource::new(d.join("master"), d.join("nope")).with_context("provider-a");
    assert!(matches!(no_sealed.load(), Err(CredentialError::Io(_))));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn a_group_or_world_readable_file_is_refused() {
    for mode in [0o640, 0o604, 0o644] {
        let (d, src) = sealed(&format!("loose-sealed-{mode:o}"));
        fs::set_permissions(d.join("api-key"), fs::Permissions::from_mode(mode)).unwrap();
        assert!(
            matches!(src.load(), Err(CredentialError::TooPermissive(m)) if m == mode),
            "sealed {mode:o}"
        );
        let _ = fs::remove_dir_all(&d);

        let (d, src) = sealed(&format!("loose-master-{mode:o}"));
        fs::set_permissions(d.join("master"), fs::Permissions::from_mode(mode)).unwrap();
        assert!(
            matches!(src.load(), Err(CredentialError::MasterKeys(_))),
            "master {mode:o}"
        );
        let err = src.load().unwrap_err().to_string();
        assert!(!err.contains(SENTINEL_KEY), "{err}");
        let _ = fs::remove_dir_all(&d);
    }
}

#[tokio::test]
async fn the_client_sends_the_unsealed_key_and_a_refused_source_sends_nothing() {
    let double = Double::start().await;
    let (d, src) = sealed("client");
    let (c, _) = client_with(&double, ReferenceProvider::new(), src, BIG_CAP);
    c.call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap();
    assert_eq!(
        double.requests()[0].header("authorization"),
        Some(format!("Bearer {SENTINEL_KEY}").as_str())
    );

    fs::set_permissions(d.join("api-key"), fs::Permissions::from_mode(0o644)).unwrap();
    let err = c
        .call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap_err();
    assert!(
        matches!(err, melt_inference::InferenceError::Credential(_)),
        "{err}"
    );
    assert_eq!(double.count(), 1, "nothing is sent without a key");
    assert_eq!(c.ledger().reserved_micros, 0, "the reservation is released");
    let _ = fs::remove_dir_all(&d);
    double.stop();
}

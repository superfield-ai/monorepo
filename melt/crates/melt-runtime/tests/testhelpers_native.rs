//! The native backend selection of `testpg` and `testmail` (feature `melt-runtime-testhelpers-native`).
//!
//! Advisory evidence: these cases run no container and no fastenv server. They show that an explicit native request is
//! judged field by field against the recorded observation, that a refusal is `unsupported` and never a pass, that no
//! fallback to the legacy launcher happens, and that substituting a trivial image or dropping the image-user startup
//! does not turn a refusal into a migration. The real helper acceptance (TLS, auth, seed, roles, readiness) still runs
//! only on the legacy launcher, in `testpg.rs`, `testpg_images.rs` and `testpg_shared.rs`.

use melt_runtime::testmail::TestMail;
use melt_runtime::testpg::{
    decide, native_refusals, HelperBackend, NativeObserved, StartError, TestPg, IMAGE,
    NATIVE_OBSERVED, PGVECTOR_IMAGE,
};

const TRIVIAL: &str = "registry-1.docker.io/library/busybox:1@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn fields(r: &[melt_runtime::testpg::Refusal]) -> Vec<&'static str> {
    r.iter().map(|r| r.field).collect()
}

#[test]
fn the_backend_is_explicit_and_the_default_is_the_legacy_launcher() {
    assert_eq!(HelperBackend::parse(None), Ok(HelperBackend::Legacy));
    assert_eq!(
        HelperBackend::parse(Some("legacy")),
        Ok(HelperBackend::Legacy)
    );
    assert_eq!(
        HelperBackend::parse(Some("fastenv")),
        Ok(HelperBackend::Native)
    );
    let e = HelperBackend::parse(Some("fastnev")).unwrap_err();
    assert!(
        e.contains("MELT_TEST_BACKEND") && e.contains("fastnev"),
        "{e}"
    );
    assert!(HelperBackend::parse(Some("podman")).is_err());
}

#[test]
fn postgres_on_the_native_provider_is_refused_by_every_unsupported_field() {
    let r = native_refusals(&TestPg::profile(IMAGE), &NATIVE_OBSERVED);
    let f = fields(&r);
    for want in ["user", "image", "volumes", "ingress", "health"] {
        assert!(f.contains(&want), "missing {want}: {r:?}");
    }
    let caps: Vec<_> = r.iter().map(|r| r.capability).collect();
    assert!(
        caps.contains(&"startup-user") && caps.contains(&"image-tree-mount"),
        "{caps:?}"
    );
}

#[test]
fn mail_on_the_native_provider_is_refused_and_never_started() {
    let r = native_refusals(&TestMail::profile(), &NATIVE_OBSERVED);
    let f = fields(&r);
    assert!(
        f.contains(&"image") && f.contains(&"ingress") && f.contains(&"health"),
        "{r:?}"
    );
    assert!(
        !f.contains(&"user"),
        "greenmail starts as its own user: {r:?}"
    );
    let e = TestMail::start_on(HelperBackend::Native)
        .err()
        .expect("refused");
    assert!(
        e.starts_with("unsupported:") && e.contains("No fallback"),
        "{e}"
    );
}

#[test]
fn a_native_start_returns_unsupported_before_any_pull_or_process() {
    for image in [IMAGE, PGVECTOR_IMAGE] {
        match TestPg::start_on(HelperBackend::Native, image) {
            Err(StartError::Unsupported(m)) => {
                assert!(m.contains("No fallback") && m.contains("testpg"), "{m}");
                assert!(m.contains("image-tree-mount"), "{m}");
            }
            Err(e) => panic!("expected unsupported, got {e}"),
            Ok(_) => panic!("a refused native request started a cluster"),
        }
    }
}

#[test]
fn a_reference_without_a_digest_is_refused_by_name_on_the_native_path() {
    let r = native_refusals(
        &TestPg::profile("registry-1.docker.io/library/postgres:16"),
        &NATIVE_OBSERVED,
    );
    assert!(
        r.iter()
            .any(|r| r.field == "image" && r.reason.contains("no digest")),
        "{r:?}"
    );
}

/// Defeat run: a trivial compatible image, or a helper that bypasses the image-user startup, must not turn the
/// refusal into a pass. The verdict comes from the helper's real needs, so neither substitution changes it.
#[test]
fn defeat_a_trivial_image_or_a_bypassed_startup_user_does_not_allow_a_migration() {
    let trivial = native_refusals(&TestPg::profile(TRIVIAL), &NATIVE_OBSERVED);
    assert!(
        !trivial.is_empty(),
        "a trivial image passed the native check"
    );
    assert!(decide(
        HelperBackend::Native,
        &TestPg::profile(TRIVIAL),
        &NATIVE_OBSERVED
    )
    .is_err());

    let mut no_user = TestPg::profile(IMAGE);
    no_user.startup_user = None;
    let r = native_refusals(&no_user, &NATIVE_OBSERVED);
    assert!(
        !fields(&r).contains(&"user"),
        "the user field should clear: {r:?}"
    );
    assert!(
        !r.is_empty(),
        "bypassing the startup user alone allowed a migration: {r:?}"
    );
    assert!(decide(HelperBackend::Native, &no_user, &NATIVE_OBSERVED).is_err());

    // Even a profile every field of which is claimed supported is not started: no native server start exists.
    let all = NativeObserved {
        image_tree_mounted: true,
        data_volume_mounted: true,
        startup_user_override: true,
        loopback_publication: true,
        tcp_health: true,
        login_health: true,
    };
    let e = decide(HelperBackend::Native, &TestPg::profile(IMAGE), &all).unwrap_err();
    assert!(e.contains("nothing was started"), "{e}");
}

#[test]
fn the_legacy_selection_is_unchanged() {
    assert!(decide(
        HelperBackend::Legacy,
        &TestPg::profile(IMAGE),
        &NATIVE_OBSERVED
    )
    .is_ok());
    assert!(decide(
        HelperBackend::Legacy,
        &TestMail::profile(),
        &NATIVE_OBSERVED
    )
    .is_ok());
}

//! The volume writer fence through the `Native` provider at grant tier
//! (feature `fastenv-native-service-case-bodies-network-and-volumes`).
//!
//! What runs here. A `NativeHarness` starts a throwaway version 1 server with the operator volumes
//! integration, launched with the fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built from this
//! workspace). The catalog runner runs `native-worker`, the profile the server advertises, and the case
//! `storage-volumes-and-writer-fencing` must assert against the real server: one exclusive writer at
//! `prepare`, a contending writer fenced while it is live, a second prepare and a foreign scope refused
//! without attaching, and the next writer admitted only once the first is proven terminated. The server
//! never advertises `native-service`, so that profile reports the case unsupported, never passed.
//!
//! The defeat run. The server's own volume store has its fence removed
//! (`VolumeDefeat::NoFencing`), so a second writer is admitted to a fenced volume, and the case must
//! fail. A server with no volumes integration leaves the case not covered, never passed. Where the host
//! does not allow a throwaway server, each live test prints `not run:` with the refusal's name.
//! Evidence tier: grant evidence from an unprotected developer host, advisory.

use std::path::{Path, PathBuf};

use fastenv::conformance::native::{NativeHarness, NativeOptions};
use fastenv::conformance::{run_profile, Harness, Outcome, ProviderKind, Report, Workload};
use fastenv::quota::volume::VolumeDefeat;
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::VolumesConfig;

const CASE: &str = "storage-volumes-and-writer-fencing";
const SERVED: &str = "native-worker";

fn parent() -> PathBuf {
    // A unix socket path is short, so the live root goes under FASTENV_THROWAWAY_PARENT or $HOME/tmp/ft.
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    match std::env::var_os("FASTENV_THROWAWAY_NS") {
        Some(p) => Launcher::Named(PathBuf::from(p)),
        None => Launcher::Workspace {
            workspace: Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
            target_dir: Path::new(env!("CARGO_TARGET_TMPDIR")).join("fastenv-ns-build"),
        },
    }
}

fn volumes_dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("native-volumes")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn start(volumes: Option<PathBuf>) -> Option<NativeHarness> {
    let opts = NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: Integrations {
                volumes: volumes.map(|dir| VolumesConfig { dir }),
                ..Integrations::default()
            },
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    };
    match NativeHarness::start(&opts) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: native volumes: {e}");
            None
        }
    }
}

fn outcome(r: &Report) -> &Outcome {
    &r.result(CASE).expect("required by the profile").outcome
}

fn honest(r: &Report) {
    println!("{}", r.summary());
    assert!(r.validate().is_empty(), "overclaims: {:?}", r.validate());
    assert_eq!(r.subject.kind, ProviderKind::Native);
    assert!(!r.claims.grant_proof && !r.claims.profile_supported);
}

#[test]
fn the_writer_fence_holds_through_the_native_provider_at_grant_tier() {
    let Some(h) = start(Some(volumes_dir("fence"))) else {
        return;
    };
    let caps = h.backend().capabilities().expect("capabilities");
    assert!(
        !caps.profiles.iter().any(|p| p == "native-service"),
        "the server never advertises native-service: {:?}",
        caps.profiles
    );
    let r = run_profile(&h, SERVED);
    honest(&r);
    let got = outcome(&r);
    assert!(
        matches!(got, Outcome::Asserted { assertions } if *assertions >= 10),
        "{CASE} must assert against the real server: {got:?}"
    );
    // The profile the server does not advertise reports the case unsupported, never passed.
    let r = run_profile(&h, "native-service");
    honest(&r);
    assert_eq!(
        outcome(&r),
        &Outcome::RefusedUnsupported {
            missing: "profile:native-service".into()
        }
    );
}

#[test]
fn defeat_a_second_writer_admitted_to_a_fenced_volume_fails_the_case() {
    let Some(h) = start(Some(volumes_dir("defeat"))) else {
        return;
    };
    h.server()
        .server()
        .config()
        .volumes
        .as_ref()
        .expect("the volumes integration is served")
        .set_defeat(VolumeDefeat::NoFencing);
    let r = run_profile(&h, SERVED);
    honest(&r);
    let got = outcome(&r);
    assert!(
        matches!(got, Outcome::Failed { reason } if reason.contains("second exclusive writer")),
        "with the fence removed a second writer is admitted and the case must fail: {got:?}"
    );
}

#[test]
fn defeat_a_server_with_no_volumes_integration_is_never_passed() {
    let Some(h) = start(None) else { return };
    let r = run_profile(&h, SERVED);
    honest(&r);
    let got = outcome(&r);
    assert!(
        matches!(got, Outcome::NotCovered { reason, .. } if reason.contains("no operator volume")),
        "a server with no volumes cannot pass {CASE}: {got:?}"
    );
}

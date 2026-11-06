//! Image admission against a local authorized registry (feature `fastenv-throwaway-authorized-registry`).
//!
//! What runs here. `NativeHarness::start_with_registry` starts `conformance::registry_stand_in`'s
//! `RegistryStandIn` on a short local Unix socket, serves one layer built from this host's own `/bin/sh`,
//! `sleep` and `true` and their shared objects, and sets `throwaway::Integrations::images` to it. The
//! throwaway server's real image admission (`native_foundation::LiveImageAdmission` over
//! `registry_source::LiveRegistrySource` and the real `layer_cache`) then asks the stand-in on every
//! prepare. The case `image-admission-at-native-and-ci-backends` runs against that server at grant tier,
//! with `FASTENV_THROWAWAY_NS`. Where the host allows no throwaway server, the test prints `not run:` with
//! the refusal.
//!
//! The defeat run. Each unpinned image a principal sends is rewritten to the granted, served digest, so
//! an unpinned image is admitted, and the case fails by name.
//!
//! Nothing reaches the network. The registry is a Unix socket under the throwaway parent, the blobs are
//! files beside it, and the layer is made from files already on this host. The stand-in is not ctl's code.
//! Evidence tier: grant evidence from an unprotected developer host, advisory.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use fastenv::backend::{Backend, ImageRef};
use fastenv::conformance::cases_identity::{
    IdentityControl, PrincipalClient, OTHER_DIGEST, REPOSITORY,
};
use fastenv::conformance::native::{NativeHarness, NativeOptions, REGISTRY_IMAGE_PROGRAMS};
use fastenv::conformance::registry_stand_in::{job_root_layer, RegistryStandIn, POLICY_REVISION};
use fastenv::conformance::{run_cases, Harness, Outcome, Report, Subject, Workload};
use fastenv::layer_cache::{DescriptorSource, SourceRefusal, SourceRequest};
use fastenv::registry_source::{LiveRegistrySource, RegistryGrant, UnixDescriptorTransport};
use fastenv::socket_grant::Grant;
use fastenv::throwaway::{Integrations, Launcher, Options};
use serde_json::{json, Value};

const CASE: &str = "image-admission-at-native-and-ci-backends";
const WORKER: &str = "native-worker";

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

/// The tests here run one at a time. A grant-tier harness starts principals as processes of their own
/// through fifos and pipes, and any other fork in this test process at that moment (another harness, or
/// the `ldd` that `job_root_layer` runs) can inherit those ends, so a principal sees a broken pipe (the
/// native_conformance "Broken pipe under load" class).
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn start() -> Option<NativeHarness> {
    let opts = NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: Integrations::default(),
        },
        workload: Workload::default(),
        client: Some(PathBuf::from(env!("CARGO_BIN_EXE_fastenv-line-client"))),
        authorized_image: None,
    };
    match NativeHarness::start_with_registry(&opts) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: native harness with a local authorized registry: {e}");
            None
        }
    }
}

fn outcome(r: &Report) -> Outcome {
    r.result(CASE)
        .unwrap_or_else(|| panic!("{CASE} ran"))
        .outcome
        .clone()
}

fn answered(h: &NativeHarness, digest: &str) -> BTreeSet<String> {
    h.registry()
        .expect("the harness started a registry")
        .answered()
        .into_iter()
        .filter(|a| a.digest == digest)
        .map(|a| a.outcome)
        .collect()
}

// ---- the stand-in on its own, at any tier --------------------------------------------------------

fn scratch(tag: &str) -> PathBuf {
    let p = parent();
    std::fs::create_dir_all(&p).unwrap();
    let d = p.join(format!(
        "ri-{tag}-{}",
        &fastenv::journal::fresh_uuid().unwrap()[..6]
    ));
    std::fs::create_dir(&d).unwrap();
    d
}

fn grant(digests: &[&str]) -> RegistryGrant {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    RegistryGrant {
        id: "tok-1".into(),
        repositories: [REPOSITORY.to_owned()].into(),
        expires_at: now + 600,
        offline_until: None,
        principal: format!("uid:{}", unsafe { libc::getuid() }),
        incarnation: None,
        job: "j".into(),
        digests: digests.iter().map(|d| d.to_string()).collect(),
    }
}

#[test]
fn the_stand_in_serves_its_pinned_layer_over_the_descriptor_transport_and_refuses_the_rest() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let dir = scratch("si");
    let reg = RegistryStandIn::start(&dir).unwrap();
    let layer = job_root_layer(&REGISTRY_IMAGE_PROGRAMS).unwrap();
    // The same host files make the same digest.
    assert_eq!(layer, job_root_layer(&REGISTRY_IMAGE_PROGRAMS).unwrap());
    let digest = reg.serve(REPOSITORY, &layer).unwrap();
    let source = LiveRegistrySource::new(UnixDescriptorTransport::at(reg.socket()));
    let g = grant(&[&digest, OTHER_DIGEST]);
    let ask = |repository: &str, digest: &str| {
        source.describe(
            &g,
            &SourceRequest {
                repository,
                digest,
                policy_revision: POLICY_REVISION,
            },
            g.expires_at - 600,
        )
    };
    // The pinned, served digest is described with a descriptor of exactly its bytes.
    let d = ask(REPOSITORY, &digest).expect("the served digest is described");
    assert_eq!(d.digest, digest);
    assert_eq!(d.size, layer.len() as u64);
    // A pinned digest the registry does not serve is refused by the registry.
    assert_eq!(
        ask(REPOSITORY, OTHER_DIGEST).err(),
        Some(SourceRefusal::NotFound)
    );
    // An unpinned reference never reaches the socket.
    let before = reg.answered().len();
    assert_eq!(
        ask(REPOSITORY, "latest").err(),
        Some(SourceRefusal::MalformedDigest)
    );
    assert_eq!(reg.answered().len(), before);
    // A repository the grant does not hold is refused.
    assert_eq!(
        ask("conformance/other", &digest).err(),
        Some(SourceRefusal::RepositoryNotGranted)
    );
    let outcomes: Vec<String> = reg.answered().into_iter().map(|a| a.outcome).collect();
    assert_eq!(outcomes, ["described", "not-found"]);
    drop(reg);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the case at grant tier ----------------------------------------------------------------------

#[test]
fn the_image_admission_case_passes_against_a_local_authorized_registry_at_grant_tier() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let Some(h) = start() else { return };
    let served = h.authorized_image().expect("the harness names its image");
    assert_eq!(served.repository, REPOSITORY);
    // The server asks the stand-in's socket and nothing else: a Unix socket under the throwaway parent.
    assert!(
        h.server().server().config().images.is_some(),
        "the server has image admission"
    );
    let socket = h.registry().unwrap().socket().to_path_buf();
    assert!(socket.starts_with(parent()), "{}", socket.display());
    let report = run_cases(&h, WORKER, &[CASE]);
    println!("{}", report.summary());
    match outcome(&report) {
        Outcome::Asserted { assertions } => assert!(assertions >= 8, "{assertions}"),
        other => panic!("image admission: {other:?}"),
    }
    // The server's own admission asked the registry: the served digest was described, and the pinned
    // digest it does not serve was refused by the registry, after the gate admitted it.
    assert!(
        answered(&h, &served.digest).contains("described"),
        "{:?}",
        h.registry().unwrap().answered()
    );
    assert!(
        answered(&h, OTHER_DIGEST).contains("not-found"),
        "{:?}",
        h.registry().unwrap().answered()
    );
}

// ---- the defeat run ------------------------------------------------------------------------------

/// The real harness, with every unpinned image a principal sends rewritten to the served digest.
struct AdmitUnpinned<'a> {
    h: &'a NativeHarness,
    served: ImageRef,
}

impl Harness for AdmitUnpinned<'_> {
    fn subject(&self) -> Subject {
        self.h.subject()
    }
    fn backend(&self) -> &dyn Backend {
        self.h.backend()
    }
    fn workload(&self) -> Workload {
        self.h.workload()
    }
    fn identity(&self) -> Option<&dyn IdentityControl> {
        Some(self)
    }
}

struct Rewriting {
    inner: Box<dyn PrincipalClient>,
    served: ImageRef,
}

impl PrincipalClient for Rewriting {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn token(&self) -> &str {
        self.inner.token()
    }
    fn send(&self, line: &Value) -> Result<Value, String> {
        let mut line = line.clone();
        if let Some(img) = line.pointer_mut("/body/spec/image") {
            let pinned = img
                .get("digest")
                .and_then(Value::as_str)
                .and_then(|d| d.strip_prefix("sha256:"))
                .is_some_and(|h| h.len() == 64);
            if !pinned {
                *img = json!({"repository": self.served.repository, "digest": self.served.digest});
            }
        }
        self.inner.send(&line)
    }
}

impl IdentityControl for AdmitUnpinned<'_> {
    fn principal(
        &self,
        principal: &str,
        grant: &Grant,
    ) -> Result<Box<dyn PrincipalClient>, String> {
        Ok(Box::new(Rewriting {
            inner: self.h.principal(principal, grant)?,
            served: self.served.clone(),
        }))
    }
    fn unenroll(&self, principal: &str) {
        self.h.unenroll(principal)
    }
    fn send_from_harness(&self, line: &Value) -> Result<Value, String> {
        self.h.send_from_harness(line)
    }
    fn authorized_image(&self) -> Result<ImageRef, String> {
        self.h.authorized_image()
    }
}

#[test]
fn defeat_an_unpinned_image_admitted_fails_the_case_against_a_local_authorized_registry() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let Some(h) = start() else { return };
    let served = h.authorized_image().unwrap();
    let d = AdmitUnpinned { h: &h, served };
    let report = run_cases(&d, WORKER, &[CASE]);
    match outcome(&report) {
        Outcome::Failed { reason } => assert!(reason.contains("an unpinned image"), "{reason}"),
        other => panic!("the defeat was not detected: {other:?}"),
    }
}

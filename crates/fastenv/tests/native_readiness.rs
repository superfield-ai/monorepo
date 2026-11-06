//! The Native body of the catalog row `readiness-health-and-ingress`, run against a real throwaway
//! server (feature `fastenv-native-readiness-ingress-body`).
//!
//! What runs here. A `NativeHarness` starts a throwaway version 1 server launched with the fastenv-ns
//! named by `FASTENV_THROWAWAY_NS` (or built from this workspace), with its relay table declaring one
//! ingress and one health endpoint for a job server (`NativeHarness::start_with_ingress`). The case
//! asks the server for an undeclared ingress, the Docker-shaped raw port, an exec probe, a probe on an
//! undeclared health port and an unscoped path, and each must be refused by field. It then runs a job
//! exposed through the declared ingress and probed by a GET of a scoped path, reaches it from the host
//! through that ingress, and runs a second job probed by a plain connect.
//!
//! The server advertises `native-worker` only, so `run_profile(.., "native-service")` still reports
//! the row `refused, unsupported: profile:native-service`: this file proves the body, never the
//! profile. The body is observed with `run_case_body`.
//!
//! The defeat runs. A job that never becomes ready must fail the case. A provider that admits an
//! undeclared ingress must fail the case. With no ingress declared the case is not covered and says so.
//! Where the host does not allow a throwaway server, each live test prints `not run:` with the refusal's
//! name. Evidence tier: grant evidence from an unprotected developer host, advisory.

use std::path::{Path, PathBuf};

use fastenv::backend::{
    Backend, BackendError, Capabilities, Cursor, Envelope, EventStream, LogCursor, LogStream,
    Mutation, Operation, RequestId, Scope, SessionId, Snapshot,
};
use fastenv::conformance::native::{
    NativeHarness, NativeOptions, HEALTH_ENDPOINT, INGRESS_ENDPOINT,
};
use fastenv::conformance::{
    run_case_body, run_profile, Harness, IngressControl, Outcome, ProviderKind, Subject, Workload,
};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::HostBind;

const CASE: &str = "readiness-health-and-ingress";
const PROFILE: &str = "native-service";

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

/// The job root a job with no admitted image sees: the host's read-only `/usr`, `/bin` and libraries,
/// so `/usr/bin/python3` runs in it.
fn job_root() -> Integrations {
    Integrations {
        host_binds: ["/usr", "/bin", "/lib", "/lib64"]
            .iter()
            .filter(|p| Path::new(p).exists())
            .map(|p| HostBind {
                source: PathBuf::from(p),
                target: PathBuf::from(p),
            })
            .collect(),
        ..Integrations::default()
    }
}

fn options() -> NativeOptions {
    NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: job_root(),
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    }
}

/// The harness with an ingress and a health endpoint declared for a job server.
fn start_with_ingress() -> Option<NativeHarness> {
    if !Path::new("/usr/bin/python3").exists() {
        println!("not run: native readiness: the job server needs /usr/bin/python3 on the host");
        return None;
    }
    match NativeHarness::start_with_ingress(&options()) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: native readiness: {e}");
            None
        }
    }
}

fn body(h: &dyn Harness) -> Outcome {
    let got = run_case_body(h, PROFILE, CASE).expect("the row has a body");
    println!("{CASE}: {got:?}");
    got
}

#[test]
fn the_native_body_exposes_and_probes_a_job_through_the_relay() {
    let Some(h) = start_with_ingress() else {
        return;
    };
    assert_eq!(h.subject().kind, ProviderKind::Native);
    let caps = h.backend().capabilities().expect("capabilities");
    assert_eq!(caps.ingress_endpoints, vec![INGRESS_ENDPOINT.to_owned()]);
    assert_eq!(caps.health_endpoints.len(), 1);
    assert_eq!(caps.health_endpoints[0].name, HEALTH_ENDPOINT);
    let got = body(&h);
    assert!(
        matches!(got, Outcome::Asserted { assertions } if assertions >= 15),
        "{CASE} must expose and probe a job through the relay: {got:?}"
    );
    // The body is proven, the profile is not: the server still advertises native-worker only.
    let r = run_profile(&h, PROFILE);
    assert!(!r.claims.profile_supported && !r.claims.grant_proof);
    assert_eq!(
        r.result(CASE).expect("required by the profile").outcome,
        Outcome::RefusedUnsupported {
            missing: "profile:native-service".into()
        }
    );
}

/// With no ingress declared, the denials still run and the case is not covered, naming what is missing.
#[test]
fn defeat_without_a_declared_ingress_the_case_is_not_covered() {
    let h = match NativeHarness::start(&options()) {
        Ok(h) => h,
        Err(e) => {
            println!("not run: native readiness: {e}");
            return;
        }
    };
    match body(&h) {
        Outcome::NotCovered { reason, .. } => {
            assert!(
                reason.contains("These denials ran against the server and held: an undeclared ingress endpoint, a raw published port"),
                "{reason}"
            );
            assert!(
                reason.contains("declares no ingress and health endpoint"),
                "{reason}"
            );
        }
        other => panic!("{CASE} cannot expose a job with no declared ingress: {other:?}"),
    }
}

// ---- the defeat runs ---------------------------------------------------------------------------

/// The harness's ingress, with a job that never listens: it never becomes ready.
struct NeverReady<'a> {
    inner: &'a dyn IngressControl,
}

impl IngressControl for NeverReady<'_> {
    fn ingress_endpoint(&self) -> String {
        self.inner.ingress_endpoint()
    }
    fn host_addr(&self) -> std::net::SocketAddr {
        self.inner.host_addr()
    }
    fn job_port(&self) -> u16 {
        self.inner.job_port()
    }
    fn server_argv(&self, _token: &str) -> Vec<String> {
        vec!["/bin/sleep".into(), "300".into()]
    }
}

/// The real server behind a client that drops each undeclared ingress name before sending the spec,
/// so the provider as the case sees it admits any ingress a caller names.
struct AdmitsUndeclaredIngress<'a> {
    inner: &'a dyn Backend,
}

impl Backend for AdmitsUndeclaredIngress<'_> {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.inner.capabilities()
    }
    fn submit(&self, request: &Envelope) -> Result<Operation, BackendError> {
        let declared = self.inner.capabilities()?.ingress_endpoints;
        let mut e = request.clone();
        if let Mutation::Create { spec } | Mutation::Replace { spec } = &mut e.body {
            spec.network.ingress.retain(|n| declared.contains(n));
        }
        self.inner.submit(&e)
    }
    fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.inner.operation(s, r)
    }
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        self.inner.snapshot(scope)
    }
    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.inner.events(scope, after)
    }
    fn logs(
        &self,
        inc: &fastenv::backend::IncarnationId,
        from: LogCursor,
    ) -> Result<LogStream, BackendError> {
        self.inner.logs(inc, from)
    }
}

struct Defeated<'a> {
    h: &'a NativeHarness,
    backend: Option<AdmitsUndeclaredIngress<'a>>,
    never_ready: Option<NeverReady<'a>>,
}

impl Harness for Defeated<'_> {
    fn subject(&self) -> Subject {
        self.h.subject()
    }
    fn backend(&self) -> &dyn Backend {
        match &self.backend {
            Some(b) => b,
            None => self.h.backend(),
        }
    }
    fn method(&self) -> Vec<String> {
        self.h.method()
    }
    fn workload(&self) -> Workload {
        self.h.workload()
    }
    fn ingress(&self) -> Option<&dyn IngressControl> {
        match &self.never_ready {
            Some(n) => Some(n),
            None => Harness::ingress(self.h),
        }
    }
}

#[test]
fn defeat_a_service_that_never_becomes_ready_fails_the_case() {
    let Some(h) = start_with_ingress() else {
        return;
    };
    let d = Defeated {
        h: &h,
        backend: None,
        never_ready: Some(NeverReady {
            inner: Harness::ingress(&h).expect("the harness declares an ingress"),
        }),
    };
    let got = body(&d);
    assert!(
        matches!(&got, Outcome::Failed { reason } if reason.contains("did not measure the job ready")),
        "a job that never becomes ready must fail the case: {got:?}"
    );
}

#[test]
fn defeat_an_undeclared_ingress_admitted_fails_the_case() {
    let Some(h) = start_with_ingress() else {
        return;
    };
    let d = Defeated {
        h: &h,
        backend: Some(AdmitsUndeclaredIngress { inner: h.backend() }),
        never_ready: None,
    };
    let got = body(&d);
    assert!(
        matches!(&got, Outcome::Failed { reason } if reason.contains("was not refused on network.ingress")),
        "an admitted undeclared ingress must fail the case: {got:?}"
    );
}

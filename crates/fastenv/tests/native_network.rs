//! Networking paths and denials through the `Native` provider at grant tier
//! (feature `fastenv-native-service-case-bodies-network-and-volumes`).
//!
//! What runs here. A `NativeHarness` starts a throwaway version 1 server launched with the fastenv-ns
//! named by `FASTENV_THROWAWAY_NS` (or built from this workspace), with its relay table configured
//! (`NativeHarness::start_with_relay_peer`, feature `fastenv-relay-table-in-config`): one declared
//! egress endpoint to a far end the harness runs on host loopback. The catalog runner runs
//! `native-worker`, the profile the server advertises. The case `networking-declared-paths-and-denials`
//! asks the real server for an undeclared egress endpoint, a raw peer address, an undeclared ingress
//! endpoint, a readiness probe on no declared health endpoint and an ungranted telemetry destination,
//! and each must be refused by field with no service left behind. It then runs a job granted the
//! declared endpoint that sends a token through the relay, reads the far end's reply and sends it back,
//! and the far end's own record must hold both. Then the case passes.
//!
//! The defeat runs. With the table dropped (`Integrations::default()`), the server declares no
//! endpoint, no path can be completed, and the case reports not covered again, naming the missing
//! table. A provider that admits whatever network a spec asks for (here the server behind a client that
//! drops the spec's network before sending it) lets an undeclared path through, and the case must fail.
//! Where the host does not allow a throwaway server, each live test prints `not run:` with the
//! refusal's name. Evidence tier: grant evidence from an unprotected developer host, advisory.

use std::path::{Path, PathBuf};

use fastenv::backend::{
    Backend, BackendError, Capabilities, Cursor, Envelope, EventStream, LogCursor, LogStream,
    Mutation, Operation, RequestId, Scope, SessionId, Snapshot,
};
use fastenv::conformance::native::{NativeHarness, NativeOptions, PEER_ENDPOINT};
use fastenv::conformance::{
    run_profile, Harness, NetworkControl, Outcome, ProviderKind, Report, Subject, Workload,
};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::HostBind;

const CASE: &str = "networking-declared-paths-and-denials";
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

/// The job root a job with no admitted image sees: the host's read-only `/usr`, `/bin` and libraries,
/// so `/bin/bash` runs in it.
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

fn options(integrations: Integrations) -> NativeOptions {
    NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations,
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    }
}

/// The harness with the relay table configured: one declared endpoint to the harness's far end.
fn start_with_relay() -> Option<NativeHarness> {
    match NativeHarness::start_with_relay_peer(&options(job_root())) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: native network: {e}");
            None
        }
    }
}

/// The defeat: the same server with the table dropped.
fn start() -> Option<NativeHarness> {
    let opts = options(job_root());
    match NativeHarness::start(&opts) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: native network: {e}");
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
fn a_declared_path_completes_through_the_relay_table_and_undeclared_paths_are_refused() {
    let Some(h) = start_with_relay() else { return };
    let caps = h.backend().capabilities().expect("capabilities");
    assert_eq!(caps.egress_endpoints, vec![PEER_ENDPOINT.to_owned()]);
    assert!(caps.ingress_endpoints.is_empty() && caps.health_endpoints.is_empty());
    let r = run_profile(&h, SERVED);
    honest(&r);
    let got = outcome(&r);
    assert!(
        matches!(got, Outcome::Asserted { .. }),
        "{CASE} must complete the declared path: {got:?}"
    );
    // The far end's own record: the token and the reply that crossed back, nothing else.
    let seen = NetworkControl::received(&h);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].starts_with("path-"), "{seen:?}");
    assert_eq!(seen[1], h.reply_to(&seen[0]));
}

/// The defeat run of the relay table: drop it, and the case is not covered again.
#[test]
fn defeat_without_the_relay_table_the_case_is_not_covered_and_names_the_missing_table() {
    let Some(h) = start() else { return };
    let caps = h.backend().capabilities().expect("capabilities");
    assert!(
        !caps.profiles.iter().any(|p| p == "native-service"),
        "the server never advertises native-service: {:?}",
        caps.profiles
    );
    let r = run_profile(&h, SERVED);
    honest(&r);
    match outcome(&r) {
        Outcome::NotCovered { reason, owner } => {
            assert_eq!(owner, "the provider's own conformance harness");
            // The denials ran and held; the gap names what is missing, not a pass.
            assert!(
                reason.contains("denials ran against the server and held"),
                "{reason}"
            );
            if caps.egress_endpoints.is_empty() && caps.ingress_endpoints.is_empty() {
                assert!(reason.contains("declares no relay table"), "{reason}");
            }
        }
        other => panic!("{CASE} cannot complete a path with no program in the job: {other:?}"),
    }
    let r = run_profile(&h, "native-service");
    honest(&r);
    assert_eq!(
        outcome(&r),
        &Outcome::RefusedUnsupported {
            missing: "profile:native-service".into()
        }
    );
}

// ---- the defeat run ----------------------------------------------------------------------------

/// The real server behind a client that drops each spec's network before sending it, so the provider
/// as the case sees it admits any endpoint, address, ingress or probe.
struct AdmitsAnyNetwork<'a> {
    inner: &'a dyn Backend,
}

impl Backend for AdmitsAnyNetwork<'_> {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.inner.capabilities()
    }
    fn submit(&self, request: &Envelope) -> Result<Operation, BackendError> {
        let mut e = request.clone();
        if let Mutation::Create { spec } | Mutation::Replace { spec } = &mut e.body {
            spec.network = Default::default();
            spec.readiness = None;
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
    backend: AdmitsAnyNetwork<'a>,
}

impl Harness for Defeated<'_> {
    fn subject(&self) -> Subject {
        self.h.subject()
    }
    fn backend(&self) -> &dyn Backend {
        &self.backend
    }
    fn method(&self) -> Vec<String> {
        let mut m = self.h.method();
        m.push("defeat: the client drops each spec's network before the server sees it".into());
        m
    }
    fn workload(&self) -> Workload {
        self.h.workload()
    }
    fn network(&self) -> Option<&dyn NetworkControl> {
        self.h.network()
    }
}

#[test]
fn defeat_an_undeclared_path_admitted_fails_the_case() {
    let Some(h) = start_with_relay() else { return };
    let d = Defeated {
        h: &h,
        backend: AdmitsAnyNetwork { inner: h.backend() },
    };
    let r = run_profile(&d, SERVED);
    honest(&r);
    let got = outcome(&r);
    assert!(
        matches!(got, Outcome::Failed { reason } if reason.contains("was not refused")),
        "an admitted undeclared path must fail the case: {got:?}"
    );
}

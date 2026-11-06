//! The native deployment client's health gate (`melt_runtime::native::Deployer`) against a real fastenv
//! version 1 server (feature `fastenv-snapshot-reports-health`).
//!
//! What runs here. `fastenv::conformance::native::NativeHarness::start_with_ingress` starts a throwaway rootless
//! server launched with the fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built from the workspace), with one
//! health endpoint declared for a job port. The deployer is the one `melt deploy` drives for the native provider.
//!
//! - A service that listens, with a `tcp` readiness probe, passes the gate: the server's snapshot reports it
//!   `healthy` from the probe it ran. A second deploy of the same desired state adopts it and changes nothing.
//! - A service that never listens fails the gate on `unhealthy` and the run is an error.
//!
//! The defeat run is the server's: `crates/fastenv/tests/native_health.rs` turns the probe off
//! (`wire_server::Defeat::HealthyWithoutProbe`) and the never-ready job then reads healthy.
//!
//! This is not the typical-profile real run (`melt-cli/tests/native_typical_real.rs`), which needs an operator's
//! spec, images and registry. Where the host does not allow a throwaway server, each test prints `not run:` with
//! the refusal's name. Evidence tier: grant evidence from an unprotected developer host, advisory.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use fastenv::backend::{Credentials, DeploymentId, NetworkSpec, ReadinessProbe, ServiceSpec};
use fastenv::conformance::native::{NativeHarness, NativeOptions};
use fastenv::conformance::{Harness, IngressControl, Workload};
use fastenv::throwaway::{Integrations, Launcher, Options as ServerOptions};
use fastenv::wire_serve::HostBind;
use melt_runtime::native::{
    DeployError, Deployer, Desired, DesiredService, Options, ProviderKind, RollbackClaim, State,
};
use support::TempDir;

const DEPLOYMENT: &str = "health-gate";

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
                .nth(3)
                .unwrap()
                .to_path_buf(),
            target_dir: Path::new(env!("CARGO_TARGET_TMPDIR")).join("fastenv-ns-build"),
        },
    }
}

fn start() -> Option<NativeHarness> {
    if !Path::new("/usr/bin/python3").exists() {
        println!("not run: native health gate: the job server needs /usr/bin/python3 on the host");
        return None;
    }
    let opts = NativeOptions {
        server: ServerOptions {
            launcher: launcher(),
            parent: parent(),
            integrations: Integrations {
                host_binds: ["/usr", "/bin", "/lib", "/lib64"]
                    .iter()
                    .filter(|p| Path::new(p).exists())
                    .map(|p| HostBind {
                        source: PathBuf::from(p),
                        target: PathBuf::from(p),
                    })
                    .collect(),
                ..Integrations::default()
            },
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    };
    match NativeHarness::start_with_ingress(&opts) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: native health gate: {e}");
            None
        }
    }
}

/// A spec the server admits, with a `tcp` probe of the declared health endpoint's job port.
fn spec(h: &NativeHarness, command: Vec<String>) -> ServiceSpec {
    let caps = h.backend().capabilities().expect("capabilities");
    let w = h.workload();
    ServiceSpec {
        image: w.image.clone(),
        command,
        env: Default::default(),
        network: NetworkSpec::default(),
        limits: fastenv::backend::Limits {
            disk_bytes: w.limits.disk_bytes.filter(|_| caps.disk.is_some()),
            ..w.limits.clone()
        },
        tier: "grant".into(),
        profile: caps.profiles.first().cloned().expect("a profile"),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: Some(ReadinessProbe::Tcp {
            port: IngressControl::job_port(h),
        }),
        incarnation_env: None,
    }
}

fn desired(name: &str, spec: ServiceSpec) -> Desired {
    Desired {
        release: "r1".into(),
        provider: ProviderKind::Fastenv,
        tier: "grant".into(),
        deployment: DeploymentId::parse(DEPLOYMENT).unwrap(),
        services: vec![DesiredService {
            name: name.into(),
            spec,
            rollback: RollbackClaim::Code,
        }],
        jobs: vec![],
        order: vec![],
    }
}

fn deployer<'a>(h: &'a NativeHarness, dir: &TempDir) -> Deployer<'a> {
    Deployer::new(
        h.backend(),
        State::path_for(dir.path(), &DeploymentId::parse(DEPLOYMENT).unwrap()),
        Options {
            health_deadline: Duration::from_secs(60),
            poll: Duration::from_millis(100),
            stop_grace_secs: 1,
            ..Options::default()
        },
    )
}

#[test]
fn a_service_that_answers_its_probe_passes_the_gate_and_a_repeat_changes_nothing() {
    let Some(h) = start() else {
        return;
    };
    let dir = TempDir::new("native-health-gate-ok");
    let want = desired("web", spec(&h, h.server_argv("health-gate-ok")));
    let r = deployer(&h, &dir)
        .reconcile(&want)
        .unwrap_or_else(|e| panic!("the gate must pass for a service that answers its probe: {e}"));
    println!("first deploy: {:?}", r.lines);
    assert!(r.lines.iter().any(|l| l == "web: healthy"), "{:?}", r.lines);
    let again = deployer(&h, &dir)
        .reconcile(&want)
        .expect("a repeat deploy");
    println!("second deploy: {:?}", again.lines);
    assert_eq!(again.adopted, vec!["web".to_owned()], "{again:?}");
    assert!(again.changed.is_empty(), "{again:?}");
}

#[test]
fn a_service_that_never_answers_its_probe_fails_the_gate() {
    let Some(h) = start() else {
        return;
    };
    let dir = TempDir::new("native-health-gate-broken");
    let want = desired("web", spec(&h, vec!["/bin/sleep".into(), "300".into()]));
    let got = deployer(&h, &dir).reconcile(&want);
    println!("broken deploy: {got:?}");
    match got {
        Err(DeployError::Failed { reason, .. }) => assert!(
            reason.contains("unhealthy"),
            "the gate must fail on unhealthy, not time out: {reason}"
        ),
        Err(e) => panic!("the run must fail at the gate: {e}"),
        Ok(r) => panic!(
            "a service that never listens passed the gate: {:?}",
            r.lines
        ),
    }
}

//! `melt deploy` on the native provider: `provider: fastenv`, `tier: grant`.
//!
//! Design: `docs/design/deploy.md` ("Native deployment client, as implemented"). The legacy path in `deploy.rs`
//! is untouched and stays the default. This module maps a parsed spec to version 1 service specs, refuses every
//! field it cannot map by name, connects to the operator's fastenv socket with a job token, and hands the whole
//! desired state to `melt_runtime::native::Deployer`, whose preflight runs before any mutation.

use std::fs;
use std::time::Duration;

use fastenv::backend::{
    Credentials, DeploymentId, ImageRef as WireImage, Limits, NetworkSpec, ReadinessProbe,
    ServiceSpec as WireSpec, UnixTransport, VolumeMount, WireBackend, PROTOCOL_VERSION,
};
use melt_runtime::native::{
    DeployError, Deployer, Desired, DesiredService, Options, ProviderKind, RollbackClaim,
    Selection, State,
};
use melt_runtime::Probe;

use crate::deploy::{Report, Spec, Workload};

const MIB: u64 = 1 << 20;

/// Map one workload to a version 1 spec, or name every field that has no mapping.
pub fn map_workload(w: &Workload, tier: &str) -> Result<WireSpec, Vec<String>> {
    let mut no = Vec::new();
    let mut refuse =
        |field: &str, why: &str| no.push(format!("services.{}.{field}: {why}", w.name));
    if w.layout.is_some() {
        refuse(
            "layout",
            "a local layout import has no native mapping; the provider pulls by digest",
        );
    }
    if w.user.is_some() {
        refuse("user", "the native provider chooses the job's identity");
    }
    if !w.secrets.is_empty() {
        refuse(
            "secrets",
            "host secret files have no native mapping; credentials are a mode",
        );
    }
    if !w.ports.is_empty() {
        refuse("ports", "port confinement is a legacy unprivileged-tier field; use ingress and egress endpoints");
    }
    if w.network != melt_runtime::Network::Private {
        refuse(
            "network",
            "only the private network exists natively; host and bridge are legacy",
        );
    }
    let mut command: Vec<String> = w.entrypoint.clone().unwrap_or_default();
    command.extend(w.args.clone().unwrap_or_default());
    if command.is_empty() {
        refuse(
            "entrypoint",
            "the native provider runs an explicit command; the image default is not read",
        );
    }
    let readiness = match w.health.as_ref().map(|h| &h.probe) {
        None => None,
        Some(Probe::Tcp { port }) => Some(ReadinessProbe::Tcp { port: *port }),
        Some(Probe::Http { port, path }) => Some(ReadinessProbe::Http {
            port: *port,
            path: path.clone(),
        }),
        Some(_) => {
            refuse(
                "health",
                "only tcp and http probes map to a native readiness probe",
            );
            None
        }
    };
    let image = melt_runtime::ImageRef::parse(&w.image).ok();
    let (Some(image), true) = (image, no.is_empty()) else {
        return Err(no);
    };
    let repository = match (image.registry(), image.repository()) {
        (Some(r), Some(p)) => format!("{r}/{p}"),
        (None, Some(p)) => p.to_string(),
        _ => {
            return Err(vec![format!(
                "services.{}.image: the native provider needs a named repository with the digest",
                w.name
            )])
        }
    };
    Ok(WireSpec {
        image: WireImage {
            repository,
            digest: image.digest().to_string(),
        },
        command,
        env: w.env.clone(),
        network: NetworkSpec {
            egress: w.native.egress.clone(),
            ingress: w.native.ingress.clone(),
        },
        limits: Limits {
            memory_bytes: w.memory_mb.map(|m| m.saturating_mul(MIB)),
            cpus: w.cpu_millis.map(|m| m as f64 / 1000.0),
            pids: w.pids,
            disk_bytes: None,
            wall_clock_secs: None,
        },
        tier: tier.to_owned(),
        profile: w.native.profile.clone().unwrap_or_default(),
        credentials: Credentials {
            mode: w
                .native
                .credentials
                .clone()
                .unwrap_or_else(|| "none".into()),
        },
        volumes: w
            .volumes
            .iter()
            .map(|(name, path)| VolumeMount {
                name: name.clone(),
                path: path.clone(),
                read_only: false,
            })
            .collect(),
        files: vec![],
        readiness,
    })
}

/// The whole desired state of a native spec. Every refusal is returned at once.
pub fn desired(spec: &Spec) -> Result<Desired, Vec<String>> {
    let Ok(Selection::Native { tier, .. }) =
        melt_runtime::native::select(spec.provider.as_deref(), spec.tier.as_deref())
    else {
        return Err(vec!["provider: not a native selection".into()]);
    };
    let mut refusals = Vec::new();
    if !spec.jobs.is_empty() {
        refusals.push("jobs: one-shot jobs have no native mapping".to_string());
    }
    let conn = spec
        .fastenv
        .as_ref()
        .expect("checked when the spec was parsed");
    let deployment = match DeploymentId::parse(&conn.deployment) {
        Ok(d) => Some(d),
        Err(e) => {
            refusals.push(format!("fastenv.deployment: {e}"));
            None
        }
    };
    let mut services = Vec::new();
    for w in &spec.services {
        if w.native.profile.is_none() {
            refusals.push(format!(
                "services.{}.profile: a native service names its profile",
                w.name
            ));
        }
        match map_workload(w, &tier) {
            Ok(s) => services.push(DesiredService {
                name: w.name.clone(),
                spec: s,
                rollback: if w.native.rollback.as_deref() == Some("data") {
                    RollbackClaim::Data
                } else {
                    RollbackClaim::Code
                },
            }),
            Err(mut e) => refusals.append(&mut e),
        }
    }
    match (deployment, refusals.is_empty()) {
        (Some(deployment), true) => Ok(Desired {
            release: spec.release.clone(),
            provider: ProviderKind::Fastenv,
            tier,
            deployment,
            services,
        }),
        _ => Err(refusals),
    }
}

fn connect(spec: &Spec) -> Result<WireBackend<UnixTransport>, String> {
    let c = spec
        .fastenv
        .as_ref()
        .expect("checked when the spec was parsed");
    let token = fs::read_to_string(&c.token_file)
        .map_err(|e| format!("cannot read the job token {}: {e}", c.token_file.display()))?;
    let t = UnixTransport::connect(&c.socket).map_err(|e| {
        format!(
            "cannot reach the fastenv service at {}: {e}",
            c.socket.display()
        )
    })?;
    WireBackend::connect_with_token(t, &[PROTOCOL_VERSION], token.trim())
        .map_err(|e| format!("the fastenv service refused the connection: {e}"))
}

fn options(spec: &Spec) -> Options {
    let grace = spec
        .services
        .iter()
        .map(|w| w.stop_grace_secs)
        .max()
        .unwrap_or(10);
    let deadline = spec
        .services
        .iter()
        .filter_map(|w| w.health.as_ref().map(|h| h.deadline_secs))
        .max()
        .unwrap_or(30);
    Options {
        health_deadline: Duration::from_secs(deadline),
        stop_grace_secs: grace,
        ..Options::default()
    }
}

pub fn deploy(spec: &Spec) -> Result<Report, String> {
    let want = match desired(spec) {
        Ok(d) => d,
        Err(rs) => {
            let mut lines: Vec<String> = rs.into_iter().map(|r| format!("refused: {r}")).collect();
            lines.push("nothing was changed".into());
            return Ok(Report { code: 2, lines });
        }
    };
    let backend = connect(spec)?;
    let path = State::path_for(&spec.root, &want.deployment);
    let d = Deployer::new(&backend, path, options(spec));
    Ok(match d.reconcile(&want) {
        Ok(r) => Report {
            code: 0,
            lines: r.lines,
        },
        Err(DeployError::Refused(rs)) => {
            let mut lines: Vec<String> = rs.iter().map(|r| format!("refused: {r}")).collect();
            lines.push("nothing was changed".into());
            Report { code: 2, lines }
        }
        Err(DeployError::Drift(m)) => Report {
            code: 2,
            lines: vec![format!("refused: {m}"), "nothing was changed".into()],
        },
        Err(DeployError::Failed {
            reason, mut lines, ..
        }) => {
            lines.push(format!("error: {reason}"));
            Report { code: 1, lines }
        }
        Err(e @ DeployError::Unknown(_)) => Report {
            code: 1,
            lines: vec![format!("error: {e}")],
        },
        Err(DeployError::Io(m)) => return Err(m),
    })
}

pub fn status(spec: &Spec) -> Result<Vec<String>, String> {
    let want = desired(spec).map_err(|rs| rs.join("; "))?;
    let backend = connect(spec)?;
    let path = State::path_for(&spec.root, &want.deployment);
    Deployer::new(&backend, path, options(spec))
        .status(&want)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

    fn text(top: &str, svc: &str) -> String {
        format!(
            "release: r1\n{top}runtime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/web]\n    health: {{kind: tcp, port: 8080}}\n{svc}"
        )
    }

    const NATIVE_TOP: &str = "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}\n";

    #[test]
    fn the_legacy_spec_selects_no_provider() {
        let s = Spec::parse(&text("", "")).unwrap();
        assert!(s.provider.is_none() && s.fastenv.is_none());
    }

    #[test]
    fn native_fields_without_a_provider_are_refused_not_ignored() {
        let e = Spec::parse(&text("", "    profile: native-service\n")).unwrap_err();
        assert!(e.contains("need provider: fastenv"), "{e}");
    }

    #[test]
    fn provider_selection_is_validated_when_the_spec_parses() {
        for (top, want) in [
            (
                "provider: fastenv\nfastenv: {socket: /s, token_file: /t, deployment: d}\n",
                "explicit tier",
            ),
            (
                "provider: fastenv\ntier: trusted\nfastenv: {socket: /s, token_file: /t, deployment: d}\n",
                "trusted",
            ),
            ("provider: docker\ntier: grant\n", "Docker"),
            ("provider: fastenv\ntier: grant\n", "fastenv section"),
            ("tier: grant\n", "explicit provider"),
        ] {
            let e = Spec::parse(&text(top, "    profile: native-service\n")).unwrap_err();
            assert!(e.contains(want), "{top:?}: {e}");
        }
    }

    #[test]
    fn a_native_spec_maps_and_every_unmappable_field_is_named_at_once() {
        let ok = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    egress: [queue-api]\n",
        ))
        .unwrap();
        let d = desired(&ok).unwrap();
        assert_eq!(d.tier, "grant");
        let s = &d.services[0].spec;
        assert_eq!(s.profile, "native-service");
        assert_eq!(s.credentials.mode, "none");
        assert_eq!(s.network.egress, vec!["queue-api"]);
        assert_eq!(s.readiness, Some(ReadinessProbe::Tcp { port: 8080 }));
        assert_eq!(s.image.repository, "registry.example/web");

        let bad = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    user: '1000:1000'\n    network: host\n    ports: [9000]\n    secrets: {pw: /srv/pw}\n",
        ))
        .unwrap();
        let refusals = desired(&bad).unwrap_err();
        for field in ["user", "network", "ports", "secrets"] {
            assert!(
                refusals
                    .iter()
                    .any(|r| r.starts_with(&format!("services.web.{field}"))),
                "{field}: {refusals:?}"
            );
        }
    }

    #[test]
    fn a_native_spec_with_no_profile_or_with_jobs_is_refused() {
        let s = Spec::parse(&text(NATIVE_TOP, "")).unwrap();
        assert!(desired(&s)
            .unwrap_err()
            .iter()
            .any(|r| r.contains("profile")));
        let jobs = format!(
            "{NATIVE_TOP}jobs:\n  - name: seed\n    image: registry.example/web:1@{DIGEST}\n"
        );
        let s = Spec::parse(&text(&jobs, "    profile: native-service\n")).unwrap();
        assert!(desired(&s)
            .unwrap_err()
            .iter()
            .any(|r| r.starts_with("jobs")));
    }

    #[test]
    fn a_data_rollback_claim_parses_and_reaches_the_preflight() {
        let s = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    rollback: data\n",
        ))
        .unwrap();
        assert_eq!(
            desired(&s).unwrap().services[0].rollback,
            RollbackClaim::Data
        );
        assert!(Spec::parse(&text(NATIVE_TOP, "    rollback: everything\n")).is_err());
    }
}

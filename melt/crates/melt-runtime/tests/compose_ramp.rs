//! The Compose ramp against the Docker adapter (`fastenv::docker`) over the in-memory engine.
//!
//! Advisory evidence only: no Docker daemon runs and no container starts. The fixture is the supported Compose
//! subset that `melt deploy import-compose` reads (`crates/melt-cli/src/compose.rs`, its unit tests and
//! `crates/melt-cli/tests/compose.rs` prove the conversion itself). This file compares what the fixture says about
//! limits, volumes, networking and privilege with what the Docker adapter applies, and shows that a field the
//! adapter cannot express is refused, not dropped.

mod support;

use std::collections::BTreeMap;

use fastenv::backend::*;
use fastenv::docker::fake::FakeEngine;
use fastenv::docker::{DockerBackend, DockerConfig, Engine, LABEL_OWNER};
use support::TempDir;

const SESSION: &str = "5b2f4c1e-0000-4000-8000-0000000000c1";
const FIXTURE: &str = include_str!("fixtures/compose/supported.yaml");

/// The lines of one service of the fixture, so a scalar is read from the right block.
fn service_block(name: &str) -> Vec<&'static str> {
    let mut lines = FIXTURE.lines().skip_while(|l| *l != "services:").skip(1);
    let head = format!("  {name}:");
    let mut out = Vec::new();
    let mut inside = false;
    for l in lines.by_ref() {
        if l == head {
            inside = true;
        } else if inside && (l.starts_with("  ") && !l.starts_with("   ") || !l.starts_with(' ')) {
            break;
        } else if inside {
            out.push(l);
        }
    }
    out
}

fn scalar(block: &[&str], key: &str) -> Option<String> {
    let p = format!("    {key}: ");
    block
        .iter()
        .find_map(|l| l.strip_prefix(&p))
        .map(|v| v.trim().trim_matches('"').to_string())
}

fn mem_bytes(v: &str) -> u64 {
    let n: u64 = v.trim_end_matches('m').parse().unwrap();
    n << 20
}

fn volume_target(block: &[&str]) -> Option<(String, String)> {
    let i = block.iter().position(|l| *l == "    volumes:")?;
    let (n, t) = block[i + 1].trim().strip_prefix("- ")?.split_once(':')?;
    Some((n.to_string(), t.to_string()))
}

fn spec_of(name: &str) -> ServiceSpec {
    let b = service_block(name);
    assert!(!b.is_empty(), "service {name} not found in the fixture");
    let probe = if scalar(&b, "command").is_some() {
        ReadinessProbe::Http {
            deadline_secs: None,
            port: 8080,
            path: "/health".into(),
        }
    } else {
        ReadinessProbe::Tcp {
            deadline_secs: None,
            port: 7000,
        }
    };
    ServiceSpec {
        image: ImageRef {
            repository: "acme/app".into(),
            digest: format!("sha256:{}", "d".repeat(64)),
        },
        command: vec!["/bin/sleep".into(), "3600".into()],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: scalar(&b, "mem_limit").map(|v| mem_bytes(&v)),
            cpus: scalar(&b, "cpus").map(|v| v.parse().unwrap()),
            pids: scalar(&b, "pids_limit").map(|v| v.parse().unwrap()),
            ..Limits::default()
        },
        tier: "grant".into(),
        profile: "local-app".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: volume_target(&b)
            .map(|(name, path)| {
                vec![VolumeMount {
                    name,
                    path,
                    read_only: false,
                    before_service: None,
                }]
            })
            .unwrap_or_default(),
        files: vec![],
        readiness: Some(probe),
        incarnation_env: None,
        image_user: None,
    }
}

fn envelope(
    service: &str,
    gen: Option<u64>,
    inc: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: 1,
        session: SessionId::parse(SESSION).unwrap(),
        request: RequestId::parse(&fastenv::journal::fresh_uuid().unwrap()).unwrap(),
        scope: Scope {
            deployment_id: DeploymentId::parse("compose-ramp").unwrap(),
            service_id: ServiceId::parse(service).unwrap(),
        },
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.cloned(),
        body,
    }
}

struct Rig {
    _dir: TempDir,
    engine: std::sync::Arc<FakeEngine>,
    b: DockerBackend,
}

fn rig(tag: &str) -> Rig {
    let dir = TempDir::new(tag);
    let engine = FakeEngine::new();
    let (b, _) = DockerBackend::open(
        DockerConfig::new(dir.path().join("adapter")),
        engine.clone(),
    )
    .unwrap();
    Rig {
        _dir: dir,
        engine,
        b,
    }
}

impl Rig {
    fn create_and_prepare(
        &self,
        service: &str,
        spec: ServiceSpec,
    ) -> fastenv::docker::ContainerState {
        let op = self
            .b
            .submit(&envelope(service, None, None, Mutation::Create { spec }))
            .unwrap();
        assert!(op.is_succeeded(), "{:?}", op.state);
        let op = self
            .b
            .submit(&envelope(service, Some(1), None, Mutation::Prepare))
            .unwrap();
        assert!(op.is_succeeded(), "{:?}", op.state);
        let owned = self
            .engine
            .list_by_label(LABEL_OWNER, self.b.owner())
            .unwrap();
        assert_eq!(owned.len(), 1);
        owned.into_iter().next().unwrap()
    }
}

#[test]
fn the_adapter_applies_the_fixtures_limits_volume_and_no_privilege() {
    let r = rig("compose-ramp-db");
    let c = r.create_and_prepare("db", spec_of("db"));
    assert_eq!(c.memory_bytes, 512 << 20, "mem_limit: 512m");
    assert_eq!(c.nano_cpus, 1_500_000_000, "cpus: 1.5");
    assert_eq!(c.pids_limit, 256, "pids_limit: 256");
    assert_eq!(c.binds.len(), 1, "one retained volume: {:?}", c.binds);
    assert!(c.binds[0].ends_with(":/home/data/pg:rw"), "{:?}", c.binds);
    assert!(
        !c.privileged && c.cap_add.is_empty(),
        "the adapter grants no privilege"
    );
}

#[test]
fn network_none_is_the_adapters_only_network_and_host_is_not_expressible() {
    let r = rig("compose-ramp-web");
    let c = r.create_and_prepare("web", spec_of("web"));
    assert_eq!(c.network_mode, "none", "web: network_mode none");
    assert!(
        c.binds.is_empty() && c.memory_bytes == 0,
        "web has no volume and no limit"
    );
    // db's `network_mode: host` has no spelling in the adapter's spec: the only network fields are named
    // egress and ingress, and the adapter refuses both. So host networking is a Compose-only outcome, and a
    // user who wants it gets the explicit note in the export report, not an adapter that quietly allows it.
    let mut s = spec_of("web");
    s.network.ingress = vec!["host".into()];
    let r2 = rig("compose-ramp-host");
    let sc = Scope {
        deployment_id: DeploymentId::parse("compose-ramp").unwrap(),
        service_id: ServiceId::parse("web").unwrap(),
    };
    match r2
        .b
        .submit(&envelope("web", None, None, Mutation::Create { spec: s }))
    {
        Err(BackendError::Refused(x)) => {
            assert_eq!(x.missing_capability.as_deref(), Some("ingress"))
        }
        other => panic!("{other:?} for {sc:?}"),
    }
    assert!(
        r2.engine
            .calls()
            .iter()
            .all(|c| c == "list" || c == "inspect"),
        "a refusal made engine calls: {:?}",
        r2.engine.calls()
    );
}

#[test]
fn defeat_a_converter_that_drops_a_limit_or_the_volume_is_visible_on_the_adapter() {
    // The fixture says 512m, 256 pids and one volume. A spec that silently dropped any of them gives a
    // container that differs, and the comparison used above fails. This is the adapter-side twin of the
    // round-trip defeat run in `compose.rs`.
    let full = rig("compose-ramp-full");
    let want = full.create_and_prepare("db", spec_of("db"));
    for (what, change) in [
        (
            "memory",
            (|s: &mut ServiceSpec| s.limits.memory_bytes = None) as fn(&mut ServiceSpec),
        ),
        ("pids", |s| s.limits.pids = None),
        ("volume", |s| s.volumes.clear()),
    ] {
        let r = rig(&format!("compose-ramp-defeat-{what}"));
        let mut s = spec_of("db");
        change(&mut s);
        let got = r.create_and_prepare("db", s);
        let same = (got.memory_bytes, got.pids_limit, got.binds.len())
            == (want.memory_bytes, want.pids_limit, want.binds.len());
        assert!(
            !same,
            "dropping {what} must change the container, or the comparison proves nothing"
        );
    }
}

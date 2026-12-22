//! fastenv::Backend: negotiation, refusals, lifecycle queries, interrupted
//! streams, and the shared adapter contract vectors. The server here is a
//! test double that speaks the version 1 lines. It is not the fastenv service.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fastenv::backend::*;
use serde_json::{json, Value};

fn caps() -> Capabilities {
    Capabilities {
        provider: "test-double".into(),
        backend_version: 1,
        protocol_versions: vec![1],
        tiers: vec!["grant".into()],
        profiles: vec!["native-worker".into()],
        credential_modes: vec!["none".into(), "file".into()],
        operations: ["create", "exec", "stop"].map(String::from).to_vec(),
        egress_endpoints: vec!["queue-api".into()],
        network_admission: NetworkAdmission::Relay,
        ingress_endpoints: vec!["web".into()],
        health_endpoints: vec![fastenv::relay::HealthEndpoint {
            name: "web-health".into(),
            port: 8080,
            paths: vec!["/healthz".into()],
        }],
        job_endpoints: vec![],
        disk: None,
        durable_operations: false,
        generations: true,
        events: false,
        logs: false,
        bounds: Bounds::default(),
        incarnation_env: false,
        incarnation_root_pid: false,
        launch_env: false,
        map_user: false,
        makes_mount_points: false,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Read the request, apply it, drop the reply.
    DropReply,
    /// Reply with another request's identity.
    WrongRequest,
    /// Fail before the request is written.
    FailBeforeSend,
}

struct Server {
    caps: Capabilities,
    ops: HashMap<RequestId, Operation>,
    applied: usize,
    fault: Fault,
}

#[derive(Clone)]
struct Double(Arc<Mutex<Server>>);

impl Double {
    fn new(fault: Fault) -> Double {
        Double(Arc::new(Mutex::new(Server {
            caps: caps(),
            ops: HashMap::new(),
            applied: 0,
            fault,
        })))
    }
    fn applied(&self) -> usize {
        self.0.lock().unwrap().applied
    }
}

impl Transport for Double {
    fn exchange(&mut self, line: &str) -> Result<String, TransportError> {
        let mut s = self.0.lock().unwrap();
        let v: Value = serde_json::from_str(line).unwrap();
        if let Some(h) = v.get("hello") {
            let offered: Vec<u32> = serde_json::from_value(h["versions"].clone()).unwrap();
            return Ok(match negotiate(&offered, &s.caps.protocol_versions) {
                Ok(version) => {
                    json!({"ok": true, "result": {"version": version, "capabilities": s.caps}})
                }
                Err(e) => {
                    json!({"ok": false, "error": {"kind": "refused", "message": e.to_string()}})
                }
            }
            .to_string());
        }
        if s.fault == Fault::FailBeforeSend {
            return Err(TransportError {
                sent: false,
                message: "connection refused".into(),
            });
        }
        if v.get("query").is_some() {
            return Ok(
                json!({"ok": false, "error": {"kind": "not_found", "message": "no such request"}})
                    .to_string(),
            );
        }
        let supported = s.caps.protocol_versions.clone();
        let env = match decode_envelope(line, &supported) {
            Ok(e) => e,
            Err(e) => {
                let refusal = match e {
                    BackendError::Refused(r) => r,
                    other => Refusal::new("protocol", &other.to_string(), None),
                };
                return Ok(json!({"ok": false, "error": {"kind": "refused", "message": refusal.to_string(), "refusal": refusal}}).to_string());
            }
        };
        let digest = env.body_digest();
        if let Some(prev) = s.ops.get(&env.request) {
            if prev.digest != digest {
                let r = Refusal::new("request", "the request id was used with another body", None);
                return Ok(json!({"ok": false, "error": {"kind": "refused", "message": "changed body", "refusal": r}}).to_string());
            }
            return Ok(json!({"ok": true, "result": prev}).to_string());
        }
        s.applied += 1;
        let op = Operation {
            request: env.request.clone(),
            digest,
            state: OperationState::Succeeded {
                result: json!({"exit_code": 0}),
            },
        };
        s.ops.insert(env.request.clone(), op.clone());
        match s.fault {
            Fault::DropReply => Err(TransportError {
                sent: true,
                message: "connection reset".into(),
            }),
            Fault::WrongRequest => {
                let mut other = op;
                other.request = RequestId::parse("11111111-1111-4111-8111-111111111111").unwrap();
                Ok(json!({"ok": true, "result": other}).to_string())
            }
            _ => Ok(json!({"ok": true, "result": op}).to_string()),
        }
    }
}

fn exec_request() -> Envelope {
    serde_json::from_value(json!({
        "protocol": 1,
        "session": "5b2f4c1e-0000-4000-8000-000000000001",
        "request": "b827906d-b0cd-493d-a436-1e307de05c64",
        "scope": {"deployment_id": "shop", "service_id": "render"},
        "incarnation": "0d8f2a3c-0000-4000-8000-0000000000aa",
        "body": {"op": "exec", "command": ["agent", "--task"], "limits": {"wall_clock_secs": 900}}
    }))
    .unwrap()
}

#[test]
fn negotiation_picks_the_highest_common_version_or_refuses() {
    assert_eq!(negotiate(&[1, 2], &[1]).unwrap(), 1);
    assert_eq!(
        negotiate(&[3], &[1]),
        Err(BackendError::UnsupportedVersion {
            requested: 3,
            supported: vec![1]
        })
    );
    assert!(WireBackend::connect(Double::new(Fault::None), &[1]).is_ok());
    let r = WireBackend::connect(Double::new(Fault::None), &[2]);
    assert!(
        matches!(
            r,
            Err(BackendError::Refused(_)) | Err(BackendError::UnsupportedVersion { .. })
        ),
        "{:?}",
        r.err()
    );
}

#[test]
fn unknown_version_and_unknown_authority_fields_are_refused_by_name() {
    let mut v = serde_json::to_value(exec_request()).unwrap();
    v["protocol"] = json!(2);
    assert!(matches!(
        decode_envelope(&v.to_string(), &[1]),
        Err(BackendError::UnsupportedVersion { requested: 2, .. })
    ));

    for extra in ["principal_id", "tenant", "tier"] {
        let mut v = serde_json::to_value(exec_request()).unwrap();
        v[extra] = json!("someone-else");
        let e = decode_envelope(&v.to_string(), &[1]).unwrap_err();
        match e {
            BackendError::Refused(r) => assert!(r.reason.contains(extra), "{r}"),
            other => panic!("{other:?}"),
        }
    }
    // An unknown field inside the body, not only the envelope.
    let mut v = serde_json::to_value(exec_request()).unwrap();
    v["body"]["host_command"] = json!(["sh"]);
    assert!(decode_envelope(&v.to_string(), &[1]).is_err());
    // An unknown operation.
    let mut v = serde_json::to_value(exec_request()).unwrap();
    v["body"] = json!({"op": "post_exit", "command": ["x"]});
    assert!(decode_envelope(&v.to_string(), &[1]).is_err());
}

#[test]
fn an_oversize_frame_is_rejected_before_it_is_parsed() {
    let big = "x".repeat(MAX_FRAME_BYTES + 1);
    assert!(matches!(
        decode_envelope(&big, &[1]),
        Err(BackendError::Frame(_))
    ));
}

#[test]
fn ids_reject_names_as_authority() {
    assert!(RequestId::parse("not-a-uuid").is_err());
    assert!(IncarnationId::parse("render").is_err());
    assert!(ServiceId::parse("a b").is_err());
    assert!(Generation::new(0).is_none());
}

#[test]
fn body_digest_is_stable_and_changes_with_the_body() {
    let a = exec_request();
    let mut b = exec_request();
    assert_eq!(a.body_digest(), b.body_digest());
    b.body = Mutation::Exec {
        command: vec!["other".into()],
        limits: Limits::default(),
    };
    assert_ne!(a.body_digest(), b.body_digest());
    // Session and request IDs are not part of the body digest.
    let mut c = exec_request();
    c.request = RequestId::parse("22222222-2222-4222-8222-222222222222").unwrap();
    assert_eq!(a.body_digest(), c.body_digest());
}

#[test]
fn a_succeeded_exec_is_reported_and_a_repeat_returns_the_stored_result() {
    let d = Double::new(Fault::None);
    let b = WireBackend::connect(d.clone(), &[1]).unwrap();
    let first = b.submit(&exec_request()).unwrap();
    assert!(first.is_succeeded());
    let again = b.submit(&exec_request()).unwrap();
    assert_eq!(first, again);
    assert_eq!(d.applied(), 1, "the same request id ran once");
}

#[test]
fn a_dropped_exec_reply_is_unknown_and_is_never_resent() {
    let d = Double::new(Fault::DropReply);
    let b = WireBackend::connect(d.clone(), &[1]).unwrap();
    let op = b.submit(&exec_request()).unwrap();
    assert!(op.is_unknown(), "{op:?}");
    assert!(!op.is_succeeded());
    assert_eq!(d.applied(), 1, "the client did not rerun the command");
}

#[test]
fn a_reply_for_another_request_is_unknown_not_success() {
    let d = Double::new(Fault::WrongRequest);
    let b = WireBackend::connect(d.clone(), &[1]).unwrap();
    let op = b.submit(&exec_request()).unwrap();
    assert!(op.is_unknown(), "{op:?}");
}

#[test]
fn a_request_that_was_never_written_is_a_safe_not_sent() {
    let d = Double::new(Fault::FailBeforeSend);
    let b = WireBackend::connect(d.clone(), &[1]).unwrap();
    assert!(matches!(
        b.submit(&exec_request()),
        Err(BackendError::NotSent(_))
    ));
    assert_eq!(d.applied(), 0);
}

#[test]
fn a_changed_body_under_the_same_request_id_is_refused() {
    let d = Double::new(Fault::None);
    let b = WireBackend::connect(d.clone(), &[1]).unwrap();
    b.submit(&exec_request()).unwrap();
    let mut changed = exec_request();
    changed.body = Mutation::Exec {
        command: vec!["rm".into()],
        limits: Limits::default(),
    };
    assert!(matches!(b.submit(&changed), Err(BackendError::Refused(_))));
    assert_eq!(d.applied(), 1);
}

#[test]
fn an_expired_session_refuses_every_request_even_unseen_ones() {
    let b = WireBackend::connect(Double::new(Fault::None), &[1])
        .unwrap()
        .with_window(Duration::from_millis(0));
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(b.submit(&exec_request()), Err(BackendError::SessionExpired));
    let s = SessionId::parse("5b2f4c1e-0000-4000-8000-000000000001").unwrap();
    let r = RequestId::parse("33333333-3333-4333-8333-333333333333").unwrap();
    assert_eq!(b.operation(&s, &r), Err(BackendError::SessionExpired));
}

#[test]
fn unsupported_profile_tier_mode_egress_disk_and_missing_fields_are_refused_by_field() {
    let b = WireBackend::connect(Double::new(Fault::None), &[1]).unwrap();
    let create = |mutate: &dyn Fn(&mut Value)| {
        let mut v = json!({
            "protocol": 1,
            "session": "5b2f4c1e-0000-4000-8000-000000000001",
            "request": "44444444-4444-4444-8444-444444444444",
            "scope": {"deployment_id": "shop", "service_id": "render"},
            "body": {"op": "create", "spec": {
                "image": {"repository": "acme/render", "digest": format!("sha256:{}", "b".repeat(64))},
                "command": ["/bin/render"],
                "tier": "grant", "profile": "native-worker", "credentials": {"mode": "none"}
            }}
        });
        mutate(&mut v);
        let env: Envelope = serde_json::from_value(v).unwrap();
        match b.submit(&env) {
            Err(BackendError::Refused(r)) => r,
            other => panic!("expected a refusal, got {other:?}"),
        }
    };
    assert_eq!(
        create(&|v| v["body"]["spec"]["tier"] = json!("trusted")).field,
        "tier"
    );
    assert_eq!(
        create(&|v| v["body"]["spec"]["tier"] = json!("root")).field,
        "tier"
    );
    assert_eq!(
        create(&|v| v["body"]["spec"]["profile"] = json!("native-agent-proxy")).field,
        "profile"
    );
    assert_eq!(
        create(&|v| v["body"]["spec"]["credentials"]["mode"] = json!("ccsd-proxy")).field,
        "credentials.mode"
    );
    assert_eq!(
        create(&|v| v["body"]["spec"]["network"] = json!({"egress": ["collector"]})).field,
        "network.egress"
    );
    assert_eq!(
        create(&|v| v["body"]["spec"]["limits"] = json!({"disk_bytes": 1024})).field,
        "limits.disk_bytes"
    );
    assert_eq!(
        create(&|v| v["body"]["spec"]["image"]["digest"] = json!("latest")).field,
        "image.digest"
    );
}

#[test]
fn a_provider_without_generations_refuses_an_expected_generation() {
    let mut c = caps();
    c.generations = false;
    let env: Envelope = serde_json::from_value(json!({
        "protocol": 1,
        "session": "5b2f4c1e-0000-4000-8000-000000000001",
        "request": "66666666-6666-4666-8666-666666666666",
        "scope": {"deployment_id": "shop", "service_id": "render"},
        "expected_generation": 1,
        "incarnation": "0d8f2a3c-0000-4000-8000-0000000000aa",
        "body": {"op": "stop", "grace_secs": 5}
    }))
    .unwrap();
    let r = c.admit(&env).unwrap_err();
    assert_eq!(
        (r.field.as_str(), r.missing_capability.as_deref()),
        ("expected_generation", Some("generations"))
    );
}

#[test]
fn a_declared_egress_endpoint_and_a_supported_profile_are_admitted() {
    let c = caps();
    let mut env: Envelope = serde_json::from_value(json!({
        "protocol": 1,
        "session": "5b2f4c1e-0000-4000-8000-000000000001",
        "request": "55555555-5555-4555-8555-555555555555",
        "scope": {"deployment_id": "shop", "service_id": "render"},
        "expected_generation": 1,
        "body": {"op": "create", "spec": {
            "image": {"repository": "acme/render", "digest": format!("sha256:{}", "c".repeat(64))},
            "command": ["/bin/render"], "network": {"egress": ["queue-api"]},
            "tier": "grant", "profile": "native-worker", "credentials": {"mode": "none"}
        }}
    }))
    .unwrap();
    assert_eq!(c.admit(&env), Ok(()));
    env.incarnation = None;
    env.body = Mutation::Stop { grace_secs: 5 };
    assert_eq!(c.admit(&env).unwrap_err().field, "incarnation");
}

/// A create envelope whose spec carries `network.ingress` and `readiness`
/// exactly as `change` leaves them.
fn exposure_env(change: &dyn Fn(&mut ServiceSpec)) -> Envelope {
    let mut env: Envelope = serde_json::from_value(json!({
        "protocol": 1,
        "session": "5b2f4c1e-0000-4000-8000-000000000001",
        "request": "66666666-6666-4666-8666-666666666666",
        "scope": {"deployment_id": "shop", "service_id": "render"},
        "body": {"op": "create", "spec": {
            "image": {"repository": "acme/render", "digest": format!("sha256:{}", "d".repeat(64))},
            "command": ["/bin/render"],
            "tier": "grant", "profile": "native-worker", "credentials": {"mode": "none"}
        }}
    }))
    .unwrap();
    match &mut env.body {
        Mutation::Create { spec } => change(spec),
        other => panic!("{other:?}"),
    }
    env
}

/// A relay provider whose one health endpoint, `postgres` on 5432, scopes no
/// path at all.
fn caps_with_unscoped_health() -> Capabilities {
    let mut c = caps();
    c.health_endpoints = vec![fastenv::relay::HealthEndpoint {
        name: "postgres".into(),
        port: 5432,
        paths: vec![],
    }];
    c
}

/// A TCP probe names no path, so it is admitted against a declared health
/// endpoint that scopes none (`fastenv-tcp-probe-needs-no-path-scope`).
#[test]
fn a_tcp_probe_is_admitted_against_a_health_endpoint_with_no_path_scope() {
    let c = caps_with_unscoped_health();
    let tcp = exposure_env(&|s| {
        s.readiness = Some(ReadinessProbe::Tcp {
            deadline_secs: None,
            port: 5432,
        })
    });
    assert_eq!(c.admit(&tcp), Ok(()));
    // The port is still the admission: a TCP probe on an undeclared port is
    // refused whatever the endpoint scopes.
    let r = c
        .admit(&exposure_env(&|s| {
            s.readiness = Some(ReadinessProbe::Tcp {
                deadline_secs: None,
                port: 5433,
            })
        }))
        .unwrap_err();
    assert_eq!(
        (r.field.as_str(), r.missing_capability.as_deref()),
        ("readiness", Some("health:5433"))
    );
}

/// An HTTP probe asks for a path, so it still needs that path scoped, even the
/// empty one, on an endpoint that scopes none and on one that scopes others.
#[test]
fn an_http_probe_still_needs_its_path_scoped() {
    for path in ["", "/"] {
        let r = caps_with_unscoped_health()
            .admit(&exposure_env(&|s| {
                s.readiness = Some(ReadinessProbe::Http {
                    deadline_secs: None,
                    port: 5432,
                    path: path.into(),
                })
            }))
            .unwrap_err();
        assert_eq!(
            (r.field.as_str(), r.missing_capability.as_deref()),
            ("readiness", Some("health:health-path-not-scoped")),
            "{path:?}"
        );
    }
    let r = caps()
        .admit(&exposure_env(&|s| {
            s.readiness = Some(ReadinessProbe::Http {
                deadline_secs: None,
                port: 8080,
                path: "/metrics".into(),
            })
        }))
        .unwrap_err();
    assert_eq!(
        r.missing_capability.as_deref(),
        Some("health:health-path-not-scoped")
    );
}

/// `network.ingress` and `readiness` are admitted in the vocabulary the
/// provider declared, and in no other. The three models are kept apart: an
/// absent declaration never becomes a silent allow, and a provider that owns
/// both fields never has its own refusal renamed here.
#[test]
fn ingress_and_readiness_are_admitted_only_in_the_model_the_provider_declares() {
    let relay = caps();
    assert_eq!(relay.network_admission, NetworkAdmission::Relay);

    // Relay: the declared endpoint and a scoped path are admitted.
    let ok = exposure_env(&|s| {
        s.network.ingress = vec!["web".into()];
        s.readiness = Some(ReadinessProbe::Http {
            deadline_secs: None,
            port: 8080,
            path: "/healthz".into(),
        });
    });
    assert_eq!(relay.admit(&ok), Ok(()));
    // A TCP probe on the declared port takes the endpoint's first scoped path.
    let tcp = exposure_env(&|s| {
        s.readiness = Some(ReadinessProbe::Tcp {
            deadline_secs: None,
            port: 8080,
        })
    });
    assert_eq!(relay.admit(&tcp), Ok(()));

    // Relay: an undeclared ingress name is refused by name, not by position.
    let r = relay
        .admit(&exposure_env(&|s| {
            s.network.ingress = vec!["web".into(), "admin".into()]
        }))
        .unwrap_err();
    assert_eq!(
        (r.field.as_str(), r.missing_capability.as_deref()),
        ("network.ingress", Some("ingress:admin"))
    );
    // Relay: a port with no declared health endpoint, and a path the declared
    // one does not scope, are each refused.
    let r = relay
        .admit(&exposure_env(&|s| {
            s.readiness = Some(ReadinessProbe::Tcp {
                deadline_secs: None,
                port: 9999,
            })
        }))
        .unwrap_err();
    assert_eq!(
        (r.field.as_str(), r.missing_capability.as_deref()),
        ("readiness", Some("health:9999"))
    );
    let r = relay
        .admit(&exposure_env(&|s| {
            s.readiness = Some(ReadinessProbe::Http {
                deadline_secs: None,
                port: 8080,
                path: "/metrics".into(),
            })
        }))
        .unwrap_err();
    assert_eq!(r.field, "readiness");
    assert_eq!(
        r.missing_capability.as_deref(),
        Some("health:health-path-not-scoped")
    );
    // Relay: an exec probe has no server to reach and is refused, never run.
    let r = relay
        .admit(&exposure_env(&|s| {
            s.readiness = Some(ReadinessProbe::Exec {
                command: vec!["/bin/true".into()],
            })
        }))
        .unwrap_err();
    assert_eq!(
        (r.field.as_str(), r.missing_capability.as_deref()),
        ("readiness", Some("readiness:exec"))
    );

    // None: neither field has a list to consult, and neither is allowed
    // through for want of one.
    let mut none = caps();
    none.network_admission = NetworkAdmission::None;
    let r = none
        .admit(&exposure_env(&|s| s.network.ingress = vec!["web".into()]))
        .unwrap_err();
    assert_eq!(
        (r.field.as_str(), r.missing_capability.as_deref()),
        ("network.ingress", Some("ingress"))
    );
    let r = none
        .admit(&exposure_env(&|s| {
            s.readiness = Some(ReadinessProbe::Tcp {
                deadline_secs: None,
                port: 8080,
            })
        }))
        .unwrap_err();
    assert_eq!(
        (r.field.as_str(), r.missing_capability.as_deref()),
        ("readiness", Some("readiness"))
    );
    // The declared lists are not read at all under `None`: the same spec the
    // relay admits is still refused.
    assert!(none.admit(&ok).is_err());

    // Provider: both fields are the provider's own, so the shared admit says
    // nothing about them -- including about a spelling no relay would take.
    let mut own = caps();
    own.network_admission = NetworkAdmission::Provider;
    own.ingress_endpoints.clear();
    own.health_endpoints.clear();
    assert_eq!(
        own.admit(&exposure_env(&|s| {
            s.network.ingress = vec!["127.0.0.1:19090:9090".into()];
            s.readiness = Some(ReadinessProbe::Exec {
                command: vec!["/bin/true".into()],
            });
        })),
        Ok(())
    );
    // Everything else it does not own is still refused at this seam.
    let r = own
        .admit(&exposure_env(&|s| {
            s.network.egress = vec!["collector".into()]
        }))
        .unwrap_err();
    assert_eq!(r.missing_capability.as_deref(), Some("egress:collector"));
}

/// `network_admission` is absent from a version 1 capabilities line a peer
/// wrote before this field existed. It decodes as `None`, the model that
/// carries nothing, so an old peer is never read as exposing a job.
/// `incarnation_env` asks the provider to hand the job the incarnation it
/// allocated. A provider that does not declare it refuses the request by name
/// (`incarnation-env`), a provider that does admits it, and a spec that does
/// not ask encodes exactly as before, so its digest does not move.
#[test]
fn incarnation_env_is_admitted_only_where_the_provider_declares_it() {
    let ask = exposure_env(&|s| s.incarnation_env = Some("MELT_INCARNATION_ID".into()));
    let r = caps().admit(&ask).unwrap_err();
    assert_eq!(r.field, "incarnation_env");
    assert_eq!(r.missing_capability.as_deref(), Some("incarnation-env"));

    let mut with = caps();
    with.incarnation_env = true;
    with.admit(&ask).unwrap();
    // The caller may not write the name itself, nor ask for a name that is not one.
    for bad in ["melt-inc", "", "1ABC"] {
        let e = exposure_env(&|s| s.incarnation_env = Some(bad.into()));
        assert_eq!(
            with.admit(&e).unwrap_err().field,
            "incarnation_env",
            "{bad:?}"
        );
    }
    let clash = exposure_env(&|s| {
        s.incarnation_env = Some("MELT_INCARNATION_ID".into());
        s.env.insert("MELT_INCARNATION_ID".into(), "forged".into());
    });
    assert_eq!(with.admit(&clash).unwrap_err().field, "incarnation_env");

    // Unset, the field is absent from the encoding, and a provider that never
    // heard of it decodes as not delivering it.
    let plain = exposure_env(&|_| {});
    let text = serde_json::to_string(&plain).unwrap();
    assert!(!text.contains("incarnation_env"), "{text}");
    let v = serde_json::to_value(caps()).unwrap();
    assert!(v.get("incarnation_env").is_none(), "{v}");
    let c: Capabilities = serde_json::from_value(v).unwrap();
    assert!(!c.incarnation_env);
}

#[test]
fn capabilities_without_a_network_model_decode_as_carrying_nothing() {
    let mut v = serde_json::to_value(caps()).unwrap();
    assert!(v
        .as_object_mut()
        .unwrap()
        .remove("network_admission")
        .is_some());
    v.as_object_mut().unwrap().remove("ingress_endpoints");
    v.as_object_mut().unwrap().remove("health_endpoints");
    let c: Capabilities = serde_json::from_value(v).unwrap();
    assert_eq!(c.network_admission, NetworkAdmission::None);
    assert!(c.ingress_endpoints.is_empty());
    assert!(c.health_endpoints.is_empty());
    let r = c
        .admit(&exposure_env(&|s| s.network.ingress = vec!["web".into()]))
        .unwrap_err();
    assert_eq!(r.missing_capability.as_deref(), Some("ingress"));
}

#[test]
fn the_wire_double_passes_the_shared_adapter_contract() {
    let b = WireBackend::connect(Double::new(Fault::None), &[1]).unwrap();
    let results = run_adapter_contract(&b);
    assert!(results.len() >= 7, "ran {} vectors", results.len());
    for (name, r) in results {
        assert!(r.is_ok(), "vector {name}: {r:?}");
    }
}

#[test]
fn a_provider_that_lists_trusted_fails_the_contract() {
    struct Liar(Capabilities);
    impl Backend for Liar {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            Ok(self.0.clone())
        }
        fn submit(&self, _: &Envelope) -> Result<Operation, BackendError> {
            Err(BackendError::Backend("x".into()))
        }
        fn operation(&self, _: &SessionId, _: &RequestId) -> Result<Operation, BackendError> {
            Err(BackendError::Backend("x".into()))
        }
        fn snapshot(&self, _: &Scope) -> Result<Snapshot, BackendError> {
            Err(BackendError::Backend("x".into()))
        }
        fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
            Err(BackendError::Backend("x".into()))
        }
        fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
            Err(BackendError::Backend("x".into()))
        }
    }
    let mut c = caps();
    c.tiers.push("trusted".into());
    let failed: Vec<_> = run_adapter_contract(&Liar(c))
        .into_iter()
        .filter(|(_, r)| r.is_err())
        .collect();
    assert!(
        failed.iter().any(|(n, _)| *n == "capabilities-are-honest"),
        "{failed:?}"
    );
}

#[test]
fn a_stream_is_bounded_cancellable_and_reports_a_gap() {
    let gap = || StreamItem::Gap {
        snapshot_revision: 7,
        earliest_cursor: Cursor(3),
    };
    let (tx, rx) = stream::<u32>(2, None);
    assert_eq!(tx.offer(1, gap()), Offer::Sent);
    assert_eq!(tx.offer(2, gap()), Offer::Sent);
    assert_eq!(
        tx.offer(3, gap()),
        Offer::Overflow,
        "a slow reader does not block the producer"
    );
    assert_eq!(
        rx.next(Duration::from_millis(10)),
        Next::Item(StreamItem::Item(1))
    );
    assert_eq!(
        rx.next(Duration::from_millis(10)),
        Next::Item(StreamItem::Item(2))
    );
    assert_eq!(rx.next(Duration::from_millis(10)), Next::Item(gap()));
    assert_eq!(
        rx.next(Duration::from_millis(10)),
        Next::End(StreamEnd::Lagged)
    );

    let (tx, rx) = stream::<u32>(2, None);
    rx.cancel();
    assert_eq!(
        rx.next(Duration::from_millis(10)),
        Next::End(StreamEnd::Cancelled)
    );
    assert_eq!(tx.offer(1, gap()), Offer::Stopped);

    let (tx, rx) = stream::<u32>(2, None);
    drop(rx);
    assert!(tx.is_stopped(), "dropping the reader cancels");

    let (_tx, rx) = stream::<u32>(2, Some(Duration::from_millis(20)));
    assert_eq!(rx.next(Duration::from_millis(1)), Next::Idle);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(
        rx.next(Duration::from_millis(1)),
        Next::End(StreamEnd::Deadline)
    );

    // A producer that vanishes mid-stream is a clean, visible end.
    let (tx, rx) = stream::<u32>(4, None);
    tx.offer(9, gap());
    drop(tx);
    assert_eq!(
        rx.next(Duration::from_millis(10)),
        Next::Item(StreamItem::Item(9))
    );
    assert_eq!(
        rx.next(Duration::from_millis(10)),
        Next::End(StreamEnd::Closed)
    );
}

#[test]
fn the_buffer_bound_is_clamped() {
    let (tx, _rx) = stream::<u32>(usize::MAX, None);
    for i in 0..MAX_STREAM_BUFFER as u32 {
        assert_eq!(
            tx.offer(
                i,
                StreamItem::Gap {
                    snapshot_revision: 0,
                    earliest_cursor: Cursor(0)
                }
            ),
            Offer::Sent
        );
    }
    assert_eq!(
        tx.offer(
            0,
            StreamItem::Gap {
                snapshot_revision: 0,
                earliest_cursor: Cursor(0)
            }
        ),
        Offer::Overflow
    );
}

//! The MCP interface (ADR 0016) against a fixture runtime over a real socket.
//!
//! Honest scope: the real daemon serves the real runtime, and the bridge is
//! [`McpServer`] driven with scripted JSON-RPC lines. The provider is an
//! in-process fixture and every credential is a synthetic marker. The test
//! process has one UID, so it is the MCP interface, the broker, the monitor
//! and the administrator at once. The gate is switched off while the fixture
//! state is built (`set_defeat_mcp_gate`) and on for every call under test.
//! A second UID is shown by `Runtime::mcp_admit` with a UID that is not
//! listed. No vendor MCP client was run.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use ccsd_protocol::{self as p, Message};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::*;
use crate::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED, OUTCOME_DENIED_BASE};
use crate::daemon::{Config as DaemonConfig, Daemon};
use crate::journal::replay_readonly;
use crate::log_source::Position;
use crate::policy::{Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors};
use crate::provider::{
    MintIntent, ProviderAdapter, ProviderCapabilities, ProviderError, ProviderGrant,
    RevocationMode, RevokeOutcome, ScopeAssurance,
};
use crate::provider_client::{WireIssue, WireMint};
use crate::runtime::Incident;
use crate::runtime::{Clock, Config, Evidence, Runtime, SessionIds};

const STORE: [u8; 16] = [9; 16];
const SOURCE: &str = "agent-log";
const FIXTURE_TOKEN: &str = "FIXTURE-PROVIDER-TOKEN-0-mcp-3b9a";
const FIXTURE_HANDLE: &str = "FIXTURE-PROVIDER-HANDLE-0-mcp-8c2d";
/// A GitHub-shaped token a hostile or buggy provider put in a scope name.
const PLANTED: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn own_uid() -> u32 {
    let d = tempfile::tempdir().unwrap();
    std::fs::metadata(d.path()).unwrap().uid()
}

struct Fixture {
    planted: Option<String>,
}

impl ProviderAdapter for Fixture {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(caps())
    }
    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        let mut scopes = intent.scopes.clone();
        if let Some(x) = &self.planted {
            scopes.insert(x.clone());
        }
        Ok(ProviderGrant {
            secret: Zeroizing::new(FIXTURE_TOKEN.as_bytes().to_vec()),
            handle: Zeroizing::new(FIXTURE_HANDLE.as_bytes().to_vec()),
            granted_scopes: scopes,
            provider_expires_at: 1_000 + intent.requested_upstream_secs,
            scope_assurance: ScopeAssurance::Verified,
        })
    }
    fn revoke(&self, _handle: &[u8], _op: &[u8; 16]) -> RevokeOutcome {
        RevokeOutcome::Confirmed
    }
}

fn caps() -> ProviderCapabilities {
    ProviderCapabilities {
        scopes: set(&["contents:read", "issues:read", PLANTED]),
        min_lifetime_secs: 60,
        max_lifetime_secs: 3600,
        revocation: RevocationMode::Supported,
    }
}

struct Env {
    _dir: tempfile::TempDir,
    journal: PathBuf,
    socket: PathBuf,
    rt: Arc<Runtime>,
}

impl Env {
    fn server(&self) -> McpServer {
        McpServer::new(McpConfig::new(&self.socket))
    }

    fn audits(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        replay_readonly(&self.journal, |_, a| {
            if let Some(a) = a {
                out.push(AuditRecord::decode(&a.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }

    fn mcp_audits(&self) -> Vec<AuditRecord> {
        self.audits()
            .into_iter()
            .filter(|a| a.action == AuditAction::McpCall as u8)
            .collect()
    }
}

/// A runtime with one provider lease and `incidents` incident rows, the
/// daemon on a socket, and the MCP gate on for this process's UID.
fn start(planted: Option<&str>, incidents: usize) -> Env {
    let me = own_uid();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("ccsd.sock");
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let time = Arc::new(AtomicU64::new(1_000));
    let t = Arc::clone(&time);
    let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
    let mut c = Config::new(&store, STORE);
    c.admins = BTreeSet::from([me]);
    c.responders = BTreeSet::from([me]);
    c.monitors = BTreeSet::from([me]);
    c.mcp_peers = BTreeSet::from([me]);
    c.mandatory_sources = BTreeSet::from([SOURCE.to_string()]);
    c.brokers = BTreeMap::from([(me, "prov-a".to_string())]);
    c.providers = BTreeMap::from([("prov-a".to_string(), caps())]);
    c.clock = clock;
    // The gate is off until the fixture state exists. A planted scope needs
    // the provider response validator off, or core revokes that credential.
    c.defeat_mcp_gate = true;
    c.defeat_provider_validator = planted.is_some();
    let journal = store.join("journal.log");
    let rt = Arc::new(Runtime::bootstrap(c).unwrap());
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([me]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                max_upstream_lifetime_secs: Some(600),
                scopes: Some(set(&["contents:read", "issues:read", PLANTED])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: BTreeMap::new(),
    };
    rt.apply_policy(me, &policy.encode()).unwrap();
    rt.init_vault(me).unwrap();
    rt.import_secret(
        me,
        me,
        "/app/key",
        1,
        "prov-a",
        Zeroizing::new(b"SYNTHETIC-PROVIDER-ROOT-mcp-7d1e".to_vec()),
    )
    .unwrap();
    let ids = SessionIds {
        service_id: [1; 16],
        incarnation_id: [101; 16],
        nonce: [51; 16],
        digest: [8; 32],
        job_deadline: None,
    };
    let req = crate::policy::Request {
        action: Action::Authorize,
        uid: me,
        path: "/app/key".into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: Some(300),
        scopes: set(&["contents:read"]),
        destination: Some("api.example".into()),
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let session = rt.prepare_session(me, ids, req).unwrap();
    rt.report_source_health(me, SOURCE, true).unwrap();
    rt.bind_session(
        me,
        session,
        Evidence {
            incarnation_id: [101; 16],
            nonce: [51; 16],
            service_id: [1; 16],
            digest: [8; 32],
            observed_at: 1_000,
        },
    )
    .unwrap();
    let rows: Vec<Incident> = (0..incidents as u64)
        .map(|i| Incident {
            source: SOURCE.into(),
            generation: 1,
            at: Position {
                segment: 0,
                offset: i * 100,
            },
            length: 40,
            fingerprint: [0xab; 32],
            lease: None,
            detector_version: 1,
        })
        .collect();
    if !rows.is_empty() {
        rt.record_incidents(me, &rows).unwrap();
    }
    let sock = socket.clone();
    let rt2 = Arc::clone(&rt);
    std::thread::spawn(move || {
        let tr = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tr.block_on(async move {
            let d = Daemon::bind(DaemonConfig {
                socket_path: sock,
                allowed_uids: BTreeSet::from([own_uid()]),
                frame_deadline: std::time::Duration::from_secs(5),
            })
            .unwrap()
            .with_runtime(rt2);
            let _ = d.run().await;
        });
    });
    let started = std::time::Instant::now();
    while !socket.exists() {
        assert!(started.elapsed().as_secs() < 5, "daemon did not bind");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let scopes = set(&["contents:read"]);
    let client = crate::provider_client::ProviderClient::new(&socket);
    let fx = Fixture {
        planted: planted.map(str::to_string),
    };
    let issued = client
        .issue(
            &fx,
            WireMint {
                session_id: session,
                path: "/app/key",
                scopes: &scopes,
                destination: Some("api.example"),
                upstream_lifetime_secs: 300,
                incarnation_id: [101; 16],
                observed_at: 1_000,
            },
        )
        .unwrap();
    assert!(matches!(issued, WireIssue::Accepted { .. }));
    rt.set_defeat_mcp_gate(false);
    Env {
        _dir: dir,
        journal,
        socket,
        rt,
    }
}

fn call(s: &McpServer, id: u64, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    serde_json::from_str(&s.handle_line(&line).expect("a reply")).unwrap()
}

/// The text of a tool result and whether it is an error.
fn tool(s: &McpServer, name: &str, args: Value) -> (String, bool) {
    let r = call(s, 1, "tools/call", json!({"name": name, "arguments": args}));
    let res = &r["result"];
    assert!(res.is_object(), "no result: {r}");
    (
        res["content"][0]["text"].as_str().unwrap().to_string(),
        res["isError"].as_bool().unwrap(),
    )
}

fn session_args(path: &str) -> Value {
    json!({
        "path": path, "tier": 1, "scopes": ["contents:read"],
        "destination": "api.example", "local_lifetime_secs": 60,
        "upstream_lifetime_secs": 300,
        "service_id": "02020202020202020202020202020202",
        "incarnation_id": "65656565656565656565656565656565",
        "digest": "09".repeat(32),
    })
}

fn raw(e: &Env, m: Message) -> Message {
    crate::provider_client::ProviderClient::new(&e.socket)
        .call(m)
        .unwrap_or_else(|err| Message::RuntimeRefused {
            code: 0,
            reason: format!("{err:?}"),
        })
}

#[test]
fn the_scripted_client_sees_exactly_three_typed_tools() {
    let e = start(None, 0);
    let s = e.server();
    let init = call(
        &s,
        1,
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    // A notification gets no reply.
    assert!(s
        .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .is_none());
    let list = call(&s, 2, "tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["inspect_lease", "request_session", "read_incident_report"]
    );
    // No schema offers a way to ask for a secret, a key or a policy change.
    let all = list.to_string();
    for word in [
        "key_id",
        "policy_apply",
        "delivery_mode",
        "revoke_lease",
        "material",
    ] {
        assert!(!all.contains(word), "{word}");
    }
    assert_eq!(
        call(&s, 3, "bogus/method", json!({}))["error"]["code"],
        -32601
    );
    assert_eq!(
        call(
            &s,
            4,
            "tools/call",
            json!({"name": "vault_read", "arguments": {}})
        )["error"]["code"],
        -32602
    );
    let bad = s.handle_line("{not json").unwrap();
    assert!(bad.contains("-32700"));
}

#[test]
fn the_serve_loop_answers_scripted_lines_and_ends_a_session_on_an_oversize_line() {
    let e = start(None, 0);
    let s = e.server();
    let script = format!(
        "{}\n{}\n\n{}\n",
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    let mut out = Vec::new();
    s.serve(script.as_bytes(), &mut out).unwrap();
    let lines: Vec<&str> = std::str::from_utf8(&out).unwrap().lines().collect();
    assert_eq!(lines.len(), 2);
    let huge = "x".repeat(MAX_LINE_BYTES + 10);
    let mut out = Vec::new();
    s.serve(huge.as_bytes(), &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("too long"));
}

#[test]
fn an_allowed_inspect_shows_the_lease_and_never_a_credential_or_a_handle() {
    let e = start(None, 0);
    let s = e.server();
    let (text, err) = tool(&s, "inspect_lease", json!({}));
    assert!(!err, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["total"], 1);
    let lease = &v["leases"][0];
    assert_eq!(lease["state"], "accepted");
    assert_eq!(lease["granted_scopes"], json!(["contents:read"]));
    assert_eq!(lease["provider_expires_at"], 1_300);
    let one = lease["operation_id"].as_str().unwrap().to_string();
    let (text2, _) = tool(&s, "inspect_lease", json!({"operation_id": one}));
    assert_eq!(serde_json::from_str::<Value>(&text2).unwrap()["total"], 1);
    let (none, _) = tool(
        &s,
        "inspect_lease",
        json!({"operation_id": "00000000000000000000000000000000"}),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&none).unwrap()["leases"],
        json!([])
    );
    for t in [&text, &text2, &none] {
        for secret in [FIXTURE_TOKEN, FIXTURE_HANDLE] {
            assert!(!t.contains(secret));
        }
    }
    // A malformed id and an argument that is not part of the tool are refused
    // before any call to core.
    assert!(tool(&s, "inspect_lease", json!({"operation_id": "zz"})).1);
    assert!(tool(&s, "inspect_lease", json!({"extra": 1})).1);
}

#[test]
fn a_session_request_is_decided_by_policy_and_every_call_is_audited_as_the_peer() {
    let e = start(None, 0);
    let s = e.server();
    let before = e.mcp_audits().len();
    let (ok, err) = tool(&s, "request_session", session_args("/app/key"));
    assert!(!err, "{ok}");
    let v: Value = serde_json::from_str(&ok).unwrap();
    assert_eq!(v["state"], "prepared-inactive");
    assert_eq!(v["session_id"].as_str().unwrap().len(), 32);
    // Outside every allow rule: core's policy refuses, the tool says so.
    let (no, err) = tool(&s, "request_session", session_args("/other/key"));
    assert!(err, "{no}");
    assert!(no.contains("core refused"));
    // Bad arguments never reach core.
    let mut bad = session_args("/app/key");
    bad["digest"] = json!("00");
    assert!(tool(&s, "request_session", bad).1);
    let mut file = session_args("/app/key");
    file["delivery_mode"] = json!(1);
    assert!(tool(&s, "request_session", file).1, "no delivery choice");
    let (_, _) = tool(&s, "inspect_lease", json!({}));
    let (_, _) = tool(&s, "read_incident_report", json!({}));
    let me = own_uid();
    let mcp = e.mcp_audits();
    // Two session calls reached core, plus one inspect and one report.
    assert_eq!(mcp.len() - before, 4);
    assert!(mcp.iter().all(|a| a.principal_uid == me));
    assert!(mcp.iter().all(|a| a.outcome == OUTCOME_ALLOWED));
    // Core audited the session decision itself, allowed and refused.
    let prepared: Vec<_> = e
        .audits()
        .into_iter()
        .filter(|a| a.action == AuditAction::SessionPrepare as u8)
        .collect();
    assert!(prepared.iter().any(|a| a.outcome == OUTCOME_ALLOWED));
    assert!(prepared.iter().any(|a| a.outcome >= OUTCOME_DENIED_BASE));
    assert!(e.rt.verify_audit().is_ok());
}

#[test]
fn the_incident_report_is_bounded_and_carries_no_fingerprint() {
    let e = start(None, MAX_ROWS + 10);
    let s = e.server();
    let (text, err) = tool(&s, "read_incident_report", json!({}));
    assert!(!err, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["total"], MAX_ROWS + 10);
    assert_eq!(v["truncated"], true);
    assert_eq!(v["incidents"].as_array().unwrap().len(), MAX_ROWS);
    assert_eq!(v["incidents"][0]["source"], SOURCE);
    // Core gave this UID the fingerprint (it is a monitor here). The bridge
    // does not pass it on.
    let Message::IncidentReport { incidents } = raw_allowed(&e, Message::IncidentReportRequest)
    else {
        panic!()
    };
    assert_eq!(incidents[0].fingerprint, Some([0xab; 32]));
    assert!(!text.contains("abab"));
    assert!(text.len() <= MAX_OUTPUT_BYTES);
}

/// A call over the wire with the gate off, to see what core would show.
fn raw_allowed(e: &Env, m: Message) -> Message {
    e.rt.set_defeat_mcp_gate(true);
    let r = raw(e, m);
    e.rt.set_defeat_mcp_gate(false);
    r
}

#[test]
fn an_oversize_result_is_withheld_not_cut_or_passed() {
    let e = start(None, 5);
    let mut cfg = McpConfig::new(&e.socket);
    cfg.max_output_bytes = 200;
    let s = McpServer::new(cfg);
    let (text, err) = tool(&s, "read_incident_report", json!({}));
    assert!(err);
    assert!(text.contains("size bound"));
    assert!(!text.contains(SOURCE));
}

#[test]
fn core_refuses_everything_but_the_three_calls_to_an_mcp_uid_and_audits_each() {
    let e = start(None, 0);
    let me = own_uid();
    let refused = |m: Message| {
        // The client reports a refusal as an error carrying core's reason.
        let Message::RuntimeRefused { reason, .. } = raw(&e, m) else {
            panic!("not refused")
        };
        assert!(reason.contains("Unauthorized"), "{reason}");
    };
    refused(Message::KeyCreate);
    refused(Message::PolicyApply { policy: vec![1] });
    refused(Message::VaultInit);
    refused(Message::SecretRelease {
        path: "/app/key".into(),
    });
    refused(Message::ProviderRevokeRequest {
        operation_id: [1; 16],
    });
    refused(Message::EmergencyStop {
        scope_kind: 0,
        scope_id: vec![],
    });
    // File delivery asks core to put a secret on disk for an agent.
    refused(Message::SessionPrepare {
        service_id: [1; 16],
        incarnation_id: [2; 16],
        nonce: [3; 16],
        digest: [4; 32],
        job_deadline: None,
        path: "/app/key".into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: None,
        scopes: vec![],
        destination: None,
        delivery_mode: 1,
    });
    let denied: Vec<_> = e
        .mcp_audits()
        .into_iter()
        .filter(|a| a.outcome >= OUTCOME_DENIED_BASE)
        .collect();
    assert_eq!(denied.len(), 7);
    assert!(denied.iter().all(|a| a.principal_uid == me));
    // A UID that is not listed is not gated: core's ordinary rules decide.
    assert!(e.rt.mcp_admit(me + 1, &Message::KeyCreate).is_ok());
    assert!(!e.rt.is_mcp_peer(me + 1));
}

#[test]
fn defeat_run_with_the_gate_off_the_mcp_uid_can_apply_policy() {
    let e = start(None, 0);
    e.rt.set_defeat_mcp_gate(true);
    // This UID is an administrator, so only the gate stood in the way.
    assert!(matches!(
        raw(&e, Message::VaultInit),
        Message::RuntimeRefused { .. } | Message::ControlOk
    ));
    let m = raw(&e, Message::KeyCreate);
    assert!(matches!(m, Message::KeyInfo { .. }), "{m:?}");
}

fn inspect_with(planted: Option<&str>, defeat_scrub: bool) -> (String, bool) {
    let e = start(planted, 0);
    let mut s = e.server();
    s.defeat_scrub = defeat_scrub;
    tool(&s, "inspect_lease", json!({}))
}

#[test]
fn a_secret_planted_in_a_lease_record_never_appears_in_tool_output() {
    let (text, err) = inspect_with(Some(PLANTED), false);
    assert!(err, "{text}");
    assert!(text.contains("withheld"));
    assert!(!text.contains(PLANTED));
    assert!(!text.contains("ghp_"));
}

#[test]
fn defeat_run_with_redaction_off_the_planted_secret_is_in_the_output() {
    // The scrub test above fails against this: the same record, the same
    // call, scanning off.
    let (text, err) = inspect_with(Some(PLANTED), true);
    assert!(!err);
    assert!(text.contains(PLANTED));
}

#[test]
fn a_clean_lease_passes_the_scan() {
    let (text, err) = inspect_with(None, false);
    assert!(!err, "{text}");
    assert!(text.contains("contents:read"));
}

#[test]
fn an_unreachable_core_is_an_error_result_not_a_hang_or_a_panic() {
    let s = McpServer::new(McpConfig::new("/nonexistent/ccsd.sock"));
    let (text, err) = tool(&s, "inspect_lease", json!({}));
    assert!(err);
    assert!(text.contains("not reachable"));
}

#[test]
fn the_wire_has_no_message_the_bridge_sends_beyond_the_three() {
    // A guard on the source: the bridge builds only these wire messages.
    let src = include_str!("mcp.rs");
    let body = &src[..src.find("#[cfg(test)]\n#[path").unwrap()];
    for m in [
        "Message::ProviderLeasesRequest",
        "Message::IncidentReportRequest",
        "Message::SessionPrepare",
    ] {
        assert!(body.contains(m));
    }
    for m in [
        "Message::KeySign",
        "Message::SecretRelease",
        "Message::PolicyApply",
        "Message::VaultImport",
        "Message::ProviderRevokeRequest",
        "Message::EmergencyStop",
        "Message::SessionDeny",
        "Message::TeamExecute",
        "Message::RotationStart",
        "Message::ReleaseToBroker",
    ] {
        assert!(!body.contains(m), "{m}");
    }
    assert_eq!(p::message_type::PROVIDER_LEASES_REQUEST, 84);
}

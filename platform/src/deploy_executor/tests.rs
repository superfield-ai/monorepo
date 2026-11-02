//! Unit tests of the deployment executor. Evidence class: ADVISORY. The executor runs the real `NativeJobs` over
//! `melt_runtime::native_job_fixture::FixtureProvider`, a stateful provider fixture. No container, no fastenv
//! server and no real customer image ran. The customer journey (`platform/tests/deploy_requests.rs`) runs the
//! same pieces behind the Platform binary and its public API.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use melt_auth::token::TokenKind;
use melt_runbook::auth::{ApprovalIssueRequest, OperatorAuthority};
use melt_runtime::native_job::{JobDefeat, NativeJobs};
use melt_runtime::native_job_fixture::{FixtureProvider, Receipts};
use ring::signature::{Ed25519KeyPair, KeyPair};

use super::*;
use crate::requests::{SnapshotFile, SnapshotManifest};

const SESSION: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const TENANT: &str = "aaaaaaaa-1111-4111-8111-000000000001";
const OTHER_TENANT: &str = "aaaaaaaa-1111-4111-8111-0000000000ff";
const PROJECT: &str = "dddddddd-2222-4222-8222-000000000009";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER_COMMIT: &str = "fedcba9876543210fedcba9876543210fedcba98";
const NOW: u64 = 1_000_000;
const A1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const A2: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const A3: &str = "3333333333333333333333333333333333333333333333333333333333333333";

struct H {
    root: PathBuf,
    provider: FixtureProvider,
    clock: Arc<AtomicU64>,
    exec: DeployExecutor,
    builder: Ed25519KeyPair,
    authority: OperatorAuthority,
}

fn builder() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).unwrap()
}

fn policy_json(builder: &Ed25519KeyPair, production: bool) -> String {
    json!({
        "providers": ["fastenv"],
        "profiles": ["native-service", "native-worker"],
        "artifact_repositories": ["registry.example/customer"],
        "ingress": ["app-http"],
        "egress": ["queue-api", "collector"],
        "max_memory_bytes": 1073741824u64,
        "max_pids": 512,
        "trusted_builders": [{"id": "builder-1", "public_key": hex::encode(builder.public_key().as_ref())}],
        "platform_image_digests": [format!("sha256:{}", "9".repeat(64))],
        "domain_suffix": "apps.example.test",
        "health_deadline_secs": 30,
        "production": if production { json!({"runbook": "customer-app-upgrade"}) } else { Value::Null },
    })
    .to_string()
    .replace(",\"production\":null", "")
}

fn provider() -> FixtureProvider {
    let p = FixtureProvider::new();
    p.set_egress(&["queue-api", "collector"]);
    p.set_relay(&["app-http"], &[("hc", 9100, &["/healthz"])]);
    p
}

fn exec_on(
    root: &Path,
    provider: &FixtureProvider,
    clock: &Arc<AtomicU64>,
    authority: &OperatorAuthority,
) -> DeployExecutor {
    let jobs = Arc::new(NativeJobs::new(Arc::new(provider.clone()), "apps", SESSION).unwrap());
    let c = clock.clone();
    let policy = Policy::parse(&policy_json(&builder(), true)).unwrap();
    DeployExecutor::new(jobs, root.to_path_buf(), policy, Some(authority.verifier()))
        .unwrap()
        .with_clock(Arc::new(move || c.load(Ordering::SeqCst)))
}

fn h(tag: &str) -> H {
    let root = std::env::temp_dir().join(format!(
        "deploy-exec-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    let provider = provider();
    let clock = Arc::new(AtomicU64::new(NOW));
    let authority = OperatorAuthority::from_seed("k1", &[3u8; 32]);
    let exec = exec_on(&root, &provider, &clock, &authority);
    H {
        root,
        provider,
        clock,
        exec,
        builder: builder(),
        authority,
    }
}

impl Drop for H {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A manifest with two services, a data volume and a route.
fn manifest() -> Value {
    json!({
        "name": "shop",
        "environment": "staging",
        "provider": "fastenv",
        "tier": "grant",
        "artifact": {"repository": "registry.example/customer/shop"},
        "services": [
            {"name": "api", "profile": "native-service", "command": ["/app", "serve"],
             "memory_bytes": 268435456u64, "pids": 128, "egress": ["queue-api"], "ingress": ["app-http"],
             "health": {"kind": "http", "port": 9100, "path": "/healthz"},
             "volumes": [{"name": "data", "path": "/data"}]},
            {"name": "worker", "profile": "native-worker", "command": ["/app", "work"],
             "memory_bytes": 134217728u64}
        ],
        "route": {"domain": "shop.apps.example.test", "service": "api", "endpoint": "app-http"},
        "database": {"kind": "volume", "volume": "data", "schema_version": 1, "data_move": "none"},
        "rollback": {"target": "previous"}
    })
}

/// A manifest without the volume, so a second generation can run beside the first.
fn stateless() -> Value {
    let mut m = manifest();
    m["services"][0]["volumes"] = json!([]);
    m.as_object_mut().unwrap().remove("database");
    m
}

fn digest_of_tree(files: &[(&str, &[u8])]) -> (Vec<SnapshotFile>, String, String) {
    let mut list: Vec<SnapshotFile> = files
        .iter()
        .map(|(p, b)| SnapshotFile {
            path: (*p).into(),
            size_bytes: b.len() as u64,
            sha256: hex::encode(Sha256::digest(b)),
            executable: false,
        })
        .collect();
    list.sort_by(|a, b| a.path.cmp(&b.path));
    let tree = "9".repeat(40);
    let mut hasher = Sha256::new();
    hasher.update(format!("tree:{tree}\n"));
    for f in &list {
        hasher.update(format!("{}:{}:{}\n", f.path, f.size_bytes, f.sha256));
    }
    (list, tree, hex::encode(hasher.finalize()))
}

struct Source {
    snapshot_id: String,
    manifest_digest: String,
}

/// Retain a snapshot of `commit` holding `manifest` for `tenant`.
fn snapshot(root: &Path, tenant: &str, commit: &str, manifest: &Value) -> Source {
    let text = serde_json::to_vec_pretty(manifest).unwrap();
    let files: Vec<(&str, &[u8])> = vec![(MANIFEST_PATH, &text), ("README.md", b"hello\n")];
    let (list, tree, digest) = digest_of_tree(&files);
    let id = uuid::Uuid::new_v4().to_string();
    let dir = root.join("snapshots").join(tenant).join(&id);
    fs::create_dir_all(dir.join("files")).unwrap();
    for (p, b) in &files {
        fs::write(dir.join("files").join(p), b).unwrap();
    }
    let m = SnapshotManifest {
        snapshot_id: id.clone(),
        tenant_id: tenant.into(),
        project_id: None,
        repository: "app".into(),
        commit_sha: commit.into(),
        tree_sha: tree,
        manifest_digest: digest.clone(),
        pinned_ref: "refs/heads/main".into(),
        size_bytes: 0,
        files: list,
    };
    fs::write(dir.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
    Source {
        snapshot_id: id,
        manifest_digest: digest,
    }
}

/// Write a provenance statement the trusted builder signed.
fn provenance(
    h: &H,
    artifact_hex: &str,
    tenant: &str,
    commit: &str,
    src: &Source,
    builder_id: &str,
) {
    let dir = h.root.join("deployments").join("provenance");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{artifact_hex}.json")),
        statement(h, artifact_hex, tenant, commit, src, builder_id).to_string(),
    )
    .unwrap();
}

/// A provenance statement the trusted builder signed, as the operator submits it.
fn statement(
    h: &H,
    artifact_hex: &str,
    tenant: &str,
    commit: &str,
    src: &Source,
    builder_id: &str,
) -> Value {
    let payload = json!({
        "schema": PROVENANCE_SCHEMA,
        "artifact_digest": format!("sha256:{artifact_hex}"),
        "tenant_id": tenant,
        "repository": "app",
        "commit_sha": commit,
        "manifest_digest": src.manifest_digest,
        "builder": builder_id,
        "built_at": NOW - 10,
    });
    let msg = provenance_message(&payload).unwrap();
    let sig = h.builder.sign(&msg);
    json!({"payload": payload, "signature": hex::encode(sig.as_ref())})
}

fn op(id: &str, tenant: &str, commit: &str, src: &Source, artifact_hex: &str) -> Operation {
    Operation {
        operation_id: id.into(),
        dispatch_id: "dddddddd-1111-4111-8111-000000000004".into(),
        request_id: "eeeeeeee-1111-4111-8111-000000000005".into(),
        tenant_id: tenant.into(),
        project_id: Some(PROJECT.into()),
        kind: "deployment".into(),
        repository: "app".into(),
        commit_sha: commit.into(),
        snapshot_id: src.snapshot_id.clone(),
        manifest_digest: src.manifest_digest.clone(),
        tool_version: crate::requests::Kind::Deployment.tool_version().into(),
        policy_version: crate::requests::Kind::Deployment.policy_version().into(),
        params: json!({ "artifact_digest": artifact_hex }),
    }
}

/// A valid operation: the source retained, the provenance signed by the trusted builder.
fn good(h: &H, id: &str, manifest: &Value, artifact_hex: &str) -> Operation {
    let src = snapshot(&h.root, TENANT, COMMIT, manifest);
    provenance(h, artifact_hex, TENANT, COMMIT, &src, "builder-1");
    op(id, TENANT, COMMIT, &src, artifact_hex)
}

fn refused(s: Submit) -> (u16, String) {
    match s {
        Submit::Refused { status, detail } => (status, detail),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn report(h: &H, id: &str) -> Report {
    match h.exec.query(id).unwrap() {
        Lookup::Found(r) => *r,
        Lookup::Absent => panic!("{id} is absent"),
    }
}

/// Query until the request is terminal.
fn settle(h: &H, id: &str) -> Report {
    for _ in 0..20 {
        let r = report(h, id);
        if matches!(r.status.as_str(), "succeeded" | "failed" | "canceled") {
            return r;
        }
    }
    panic!("{id} did not settle: {:?}", report(h, id));
}

fn status_doc(r: &Report) -> Value {
    let a = r
        .artifacts
        .iter()
        .find(|a| a.name == "deployment-status.json")
        .unwrap();
    serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(&a.content_base64)
            .unwrap(),
    )
    .unwrap()
}

fn clean(r: &Report) -> bool {
    r.inventory.as_ref().is_some_and(Inventory::is_clean)
}

fn live(h: &H) -> Vec<String> {
    h.provider.live()
}

/// An operator approval proof for `artifact_hex`, written where the executor looks for it.
fn approve(
    h: &H,
    artifact_hex: &str,
    kind: TokenKind,
    scopes: &[&str],
    id: &str,
    iat: u64,
    exp: u64,
) {
    let proof = proof_for(h, artifact_hex, kind, scopes, id, iat, exp);
    let dir = h.root.join("deployments").join("approvals");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{artifact_hex}.proof")), proof).unwrap();
}

/// An operator approval proof for `artifact_hex`.
fn proof_for(
    h: &H,
    artifact_hex: &str,
    kind: TokenKind,
    scopes: &[&str],
    id: &str,
    iat: u64,
    exp: u64,
) -> String {
    h.authority
        .issue_approval(&ApprovalIssueRequest {
            approval_id: id.into(),
            sub: "op-alice".into(),
            kind,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            iat,
            token_exp: exp,
            approval_exp: exp,
            target: ApprovalTarget {
                action: APPROVAL_ACTION.into(),
                runbook: "customer-app-upgrade".into(),
                digest: format!("sha256:{artifact_hex}"),
                step: APPROVAL_STEP.into(),
                env: APPROVAL_ENV.into(),
            },
            task_id: None,
            on_behalf_of: None,
            twin: None,
        })
        .unwrap()
}

fn production() -> Value {
    let mut m = stateless();
    m["environment"] = json!("production");
    m
}

// ---- the journey ----

#[test]
fn a_source_bound_artifact_deploys_passes_its_gate_and_promotes_the_route() {
    let h = h("journey");
    let o = good(&h, "op-1", &manifest(), A1);
    assert_eq!(h.exec.submit(&o), Submit::Accepted);
    // Filing starts nothing at the provider.
    assert!(h.provider.services().is_empty());
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert!(clean(&r));
    let doc = status_doc(&r);
    assert_eq!(doc["outcome"], "promoted");
    assert_eq!(doc["generation"], 1);
    assert_eq!(doc["route"]["promoted"], true);
    assert_eq!(doc["desired"]["artifact"]["digest"], format!("sha256:{A1}"));
    assert_eq!(doc["provenance"]["builder"], "builder-1");
    let route = h.exec.route("shop.apps.example.test").unwrap().unwrap();
    assert_eq!(route["generation"], 1);
    assert_eq!(route["artifact_digest"], format!("sha256:{A1}"));
    // Two services run, each under the policy's profile, with no tenant or secret in its environment.
    assert_eq!(live(&h).len(), 2);
    for s in h.provider.services() {
        let spec = h.provider.spec_json(&s).unwrap();
        assert_eq!(spec["tier"], "grant");
        assert_eq!(spec["credentials"]["mode"], "none");
        let env = spec["env"].to_string();
        assert!(!env.contains(TENANT) && !env.contains(PROJECT), "{env}");
        assert_eq!(spec["env"]["PLATFORM_COMMIT_SHA"], COMMIT);
    }
    let api = h
        .provider
        .services()
        .into_iter()
        .find(|s| s.ends_with("-api"))
        .unwrap();
    let spec = h.provider.spec_json(&api).unwrap();
    assert_eq!(spec["profile"], "native-service");
    assert_eq!(spec["network"]["ingress"], json!(["app-http"]));
    assert_eq!(spec["image"]["digest"], format!("sha256:{A1}"));
    assert_eq!(spec["volumes"][0]["read_only"], false);
    // The audit trail is the tenant's, and the report carries it.
    let audit = fs::read_to_string(
        h.root
            .join("deployments/audit")
            .join(format!("{TENANT}.jsonl")),
    )
    .unwrap();
    assert!(audit.contains("\"event\":\"promoted\""), "{audit}");
    assert!(r
        .artifacts
        .iter()
        .any(|a| a.name == "deployment-audit.json"));
    // A repeat of the lookup changes nothing.
    let before = h.provider.effects().len();
    assert_eq!(report(&h, "op-1").status, "succeeded");
    assert_eq!(h.provider.effects().len(), before);
}

#[test]
fn a_restart_of_the_executor_resumes_the_deployment_without_starting_anything_twice() {
    let mut h = h("restart");
    let mut m = stateless();
    m["services"][0]["command"] = json!(["/app", "starting"]);
    let o = good(&h, "op-r", &m, A1);
    assert_eq!(h.exec.submit(&o), Submit::Accepted);
    let r = report(&h, "op-r");
    assert_eq!(r.status, "running", "{r:?}");
    let effects = h.provider.effects();
    // A new executor on the same data directory and the same session.
    h.exec = exec_on(&h.root, &h.provider, &h.clock, &h.authority);
    assert_eq!(report(&h, "op-r").status, "running");
    assert_eq!(h.provider.effects(), effects, "nothing started twice");
    let api = h
        .provider
        .services()
        .into_iter()
        .find(|s| s.ends_with("-api"))
        .unwrap();
    h.provider.set_health(&api, AppHealth::Healthy);
    let r = settle(&h, "op-r");
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert_eq!(
        h.provider
            .effects()
            .iter()
            .filter(|e| e.starts_with("create:"))
            .count(),
        2
    );
}

#[test]
fn a_replacement_that_fails_its_gate_leaves_the_route_and_the_old_generation_alone() {
    let h = h("replace");
    let o1 = good(&h, "op-1", &stateless(), A1);
    assert_eq!(h.exec.submit(&o1), Submit::Accepted);
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    let before = live(&h);
    let mut bad = stateless();
    bad["services"][0]["command"] = json!(["/app", "unhealthy"]);
    let o2 = good(&h, "op-2", &bad, A2);
    assert_eq!(h.exec.submit(&o2), Submit::Accepted);
    let r = settle(&h, "op-2");
    assert_eq!(r.status, "failed", "{r:?}");
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .starts_with("deploy_readiness_failed"),
        "{r:?}"
    );
    assert!(clean(&r), "the failed generation's services are stopped");
    let doc = status_doc(&r);
    assert_eq!(doc["route"]["promoted"], false);
    assert_eq!(doc["route"]["serving_generation"], 1);
    assert_eq!(doc["rollback"]["performed"], true);
    assert_eq!(doc["rollback"]["serving_generation"], 1);
    // The route still names generation 1, and generation 1 still runs.
    let route = h.exec.route("shop.apps.example.test").unwrap().unwrap();
    assert_eq!(route["generation"], 1);
    assert_eq!(route["artifact_digest"], format!("sha256:{A1}"));
    assert_eq!(live(&h), before);
}

#[test]
fn a_good_replacement_promotes_then_retires_the_old_generation() {
    let h = h("upgrade");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &stateless(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    let old = live(&h);
    assert_eq!(
        h.exec.submit(&good(&h, "op-2", &stateless(), A2)),
        Submit::Accepted
    );
    let r = settle(&h, "op-2");
    assert_eq!(r.status, "succeeded", "{r:?}");
    let route = h.exec.route("shop.apps.example.test").unwrap().unwrap();
    assert_eq!(route["generation"], 2);
    let now_live = live(&h);
    assert_eq!(now_live.len(), 2);
    assert!(
        old.iter().all(|s| !now_live.contains(s)),
        "the old generation stopped"
    );
}

#[test]
fn a_second_deployment_of_the_same_app_is_refused_while_one_is_in_flight() {
    let h = h("inflight");
    let mut m = stateless();
    m["services"][0]["command"] = json!(["/app", "starting"]);
    assert_eq!(h.exec.submit(&good(&h, "op-1", &m, A1)), Submit::Accepted);
    assert_eq!(report(&h, "op-1").status, "running");
    let (status, detail) = refused(h.exec.submit(&good(&h, "op-2", &stateless(), A2)));
    assert_eq!((status, detail.as_str()), (409, "deploy_in_progress"));
}

// ---- the shared writable volume ----

#[test]
fn a_shared_writable_volume_stops_the_old_generation_first_and_records_the_outage() {
    let h = h("handoff");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &manifest(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    let vol = format!("v{}-data", &sha_hex(&[TENANT, PROJECT])[..12]);
    assert_eq!(h.provider.volume_users(&vol).len(), 1);
    h.clock.fetch_add(5, Ordering::SeqCst);
    assert_eq!(
        h.exec.submit(&good(&h, "op-2", &manifest(), A2)),
        Submit::Accepted
    );
    let r = settle(&h, "op-2");
    assert_eq!(r.status, "succeeded", "{r:?}");
    let doc = status_doc(&r);
    assert_eq!(doc["outage"]["occurred"], true);
    assert_eq!(
        h.provider.volume_users(&vol).len(),
        1,
        "one writer at a time"
    );
    let effects = h.provider.effects();
    let stop = effects
        .iter()
        .position(|e| e.starts_with("stop:") && e.contains("-g1-api"))
        .unwrap();
    let start = effects
        .iter()
        .position(|e| e.starts_with("activate:") && e.contains("-g2-api"))
        .unwrap();
    assert!(
        stop < start,
        "the old writer stopped before the new one started: {effects:?}"
    );
}

#[test]
fn a_failed_gate_after_a_handoff_restores_the_previous_generation() {
    let h = h("restore");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &manifest(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    let mut bad = manifest();
    bad["services"][0]["command"] = json!(["/app", "unhealthy"]);
    assert_eq!(h.exec.submit(&good(&h, "op-2", &bad, A2)), Submit::Accepted);
    let r = settle(&h, "op-2");
    assert_eq!(r.status, "failed", "{r:?}");
    let doc = status_doc(&r);
    assert_eq!(doc["rollback"]["performed"], true);
    assert_eq!(doc["rollback"]["serving_generation"], 1);
    assert_eq!(doc["outage"]["occurred"], true);
    // Generation 1 runs again under a restore copy, and the route follows it.
    let route = h.exec.route("shop.apps.example.test").unwrap().unwrap();
    assert_eq!(route["generation"], 1);
    assert!(
        route["service"].as_str().unwrap().contains("g1r1"),
        "{route}"
    );
    let vol = format!("v{}-data", &sha_hex(&[TENANT, PROJECT])[..12]);
    assert_eq!(h.provider.volume_users(&vol).len(), 1);
    assert!(clean(&r));
}

#[test]
fn a_handoff_needs_the_previous_generation_kept_as_the_rollback_target() {
    let h = h("norollback");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &manifest(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    let mut m = manifest();
    m["rollback"]["target"] = json!("none");
    let (_, detail) = refused(h.exec.submit(&good(&h, "op-2", &m, A2)));
    assert!(
        detail.starts_with("deploy_rollback_target_required"),
        "{detail}"
    );
    assert_eq!(live(&h).len(), 2, "generation 1 is untouched");
}

// ---- provenance ----

#[test]
fn a_caller_asserted_sha_and_digest_pair_is_refused_before_the_provider_is_called() {
    let h = h("noprov");
    let src = snapshot(&h.root, TENANT, COMMIT, &manifest());
    let o = op("op-1", TENANT, COMMIT, &src, A1);
    let (status, detail) = refused(h.exec.submit(&o));
    assert_eq!(status, 422);
    assert_eq!(detail, "deploy_provenance_refused: provenance_missing");
    assert!(h.provider.effects().is_empty());
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
}

#[test]
fn an_artifact_built_from_a_different_commit_is_refused_before_any_route_change() {
    let h = h("othercommit");
    let m = stateless();
    let src = snapshot(&h.root, TENANT, COMMIT, &m);
    // The builder signed this digest for another commit of the same repository.
    provenance(&h, A1, TENANT, OTHER_COMMIT, &src, "builder-1");
    let (_, detail) = refused(h.exec.submit(&op("op-1", TENANT, COMMIT, &src, A1)));
    assert_eq!(
        detail,
        "deploy_provenance_refused: provenance_commit_mismatch"
    );
    assert!(h.provider.effects().is_empty());
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
}

#[test]
fn provenance_for_another_tenant_another_artifact_or_another_source_is_refused() {
    let h = h("provbinds");
    let m = stateless();
    let src = snapshot(&h.root, TENANT, COMMIT, &m);
    provenance(&h, A1, OTHER_TENANT, COMMIT, &src, "builder-1");
    let (_, d) = refused(h.exec.submit(&op("op-1", TENANT, COMMIT, &src, A1)));
    assert_eq!(d, "deploy_provenance_refused: provenance_source_mismatch");
    // A statement for A1 laid at A2's name.
    provenance(&h, A1, TENANT, COMMIT, &src, "builder-1");
    fs::copy(
        h.root
            .join("deployments/provenance")
            .join(format!("{A1}.json")),
        h.root
            .join("deployments/provenance")
            .join(format!("{A2}.json")),
    )
    .unwrap();
    let (_, d) = refused(h.exec.submit(&op("op-2", TENANT, COMMIT, &src, A2)));
    assert_eq!(d, "deploy_provenance_refused: provenance_artifact_mismatch");
    // The same statement against a different retained source.
    let other = snapshot(&h.root, TENANT, COMMIT, &manifest());
    let (_, d) = refused(h.exec.submit(&op("op-3", TENANT, COMMIT, &other, A1)));
    assert_eq!(d, "deploy_provenance_refused: provenance_manifest_mismatch");
    assert!(h.provider.effects().is_empty());
}

#[test]
fn an_untrusted_builder_and_a_forged_signature_are_refused() {
    let h = h("builder");
    let m = stateless();
    let src = snapshot(&h.root, TENANT, COMMIT, &m);
    provenance(&h, A1, TENANT, COMMIT, &src, "builder-9");
    let (_, d) = refused(h.exec.submit(&op("op-1", TENANT, COMMIT, &src, A1)));
    assert_eq!(d, "deploy_provenance_refused: provenance_untrusted_builder");
    provenance(&h, A1, TENANT, COMMIT, &src, "builder-1");
    let path = h
        .root
        .join("deployments/provenance")
        .join(format!("{A1}.json"));
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["payload"]["built_at"] = json!(NOW - 11);
    fs::write(&path, doc.to_string()).unwrap();
    let (_, d) = refused(h.exec.submit(&op("op-2", TENANT, COMMIT, &src, A1)));
    assert_eq!(d, "deploy_provenance_refused: provenance_bad_signature");
    assert!(h.provider.effects().is_empty());
}

#[test]
fn platforms_own_image_is_not_a_customer_artifact() {
    let h = h("selfimage");
    let own = "9".repeat(64);
    let o = good(&h, "op-1", &stateless(), &own);
    let (_, d) = refused(h.exec.submit(&o));
    assert!(d.starts_with("deploy_self_image_refused"), "{d}");
    assert!(h.provider.effects().is_empty());
}

// ---- production ----

#[test]
fn a_production_promotion_without_a_valid_operator_approval_is_refused_before_any_route_change() {
    let h = h("approval");
    let o = good(&h, "op-1", &production(), A1);
    // No proof at all.
    let (_, d) = refused(h.exec.submit(&o));
    assert_eq!(d, "deploy_approval_refused: approval_missing");
    // A proof for another digest.
    approve(
        &h,
        A2,
        TokenKind::User,
        &["cutover"],
        "ap-2",
        NOW - 5,
        NOW + 600,
    );
    fs::copy(
        h.root
            .join("deployments/approvals")
            .join(format!("{A2}.proof")),
        h.root
            .join("deployments/approvals")
            .join(format!("{A1}.proof")),
    )
    .unwrap();
    let (_, d) = refused(h.exec.submit(&o));
    assert!(d.contains("foreign artifact approval"), "{d}");
    // An agent's proof.
    approve(
        &h,
        A1,
        TokenKind::Agent,
        &["cutover"],
        "ap-3",
        NOW - 5,
        NOW + 600,
    );
    let (_, d) = refused(h.exec.submit(&o));
    assert!(d.contains("only a human may attest"), "{d}");
    // A human without the cutover scope.
    approve(
        &h,
        A1,
        TokenKind::User,
        &["read"],
        "ap-4",
        NOW - 5,
        NOW + 600,
    );
    let (_, d) = refused(h.exec.submit(&o));
    assert!(d.contains("lacks the cutover scope"), "{d}");
    // An expired proof.
    approve(
        &h,
        A1,
        TokenKind::User,
        &["cutover"],
        "ap-5",
        NOW - 700,
        NOW - 100,
    );
    let (_, d) = refused(h.exec.submit(&o));
    assert!(d.contains("expired"), "{d}");
    assert!(h.provider.effects().is_empty());
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
}

#[test]
fn a_production_deployment_with_a_valid_approval_promotes_and_the_approval_is_spent_once() {
    let h = h("approved");
    approve(
        &h,
        A1,
        TokenKind::User,
        &["cutover"],
        "ap-1",
        NOW - 5,
        NOW + 600,
    );
    let o = good(&h, "op-1", &production(), A1);
    assert_eq!(h.exec.submit(&o), Submit::Accepted);
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "succeeded", "{r:?}");
    let doc = status_doc(&r);
    assert_eq!(doc["approval"]["approver"], "op-alice");
    assert_eq!(doc["approval"]["approval_id"], "ap-1");
    // The same proof cannot authorize a second production deployment.
    let again = good(&h, "op-2", &production(), A1);
    let (_, d) = refused(h.exec.submit(&again));
    assert_eq!(d, "deploy_approval_refused: approval_already_spent");
}

#[test]
fn an_approval_that_lapses_before_promotion_stops_the_deployment_and_leaves_the_route() {
    let h = h("lapse");
    approve(
        &h,
        A1,
        TokenKind::User,
        &["cutover"],
        "ap-1",
        NOW - 5,
        NOW + 20,
    );
    let mut m = production();
    m["services"][0]["command"] = json!(["/app", "starting"]);
    let o = good(&h, "op-1", &m, A1);
    assert_eq!(h.exec.submit(&o), Submit::Accepted);
    assert_eq!(report(&h, "op-1").status, "running");
    let api = h
        .provider
        .services()
        .into_iter()
        .find(|s| s.ends_with("-api"))
        .unwrap();
    h.provider.set_health(&api, AppHealth::Healthy);
    h.clock.fetch_add(100, Ordering::SeqCst);
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "failed", "{r:?}");
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .starts_with("deploy_approval_refused"),
        "{r:?}"
    );
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
    assert!(clean(&r));
}

#[test]
fn the_master_seed_and_data_move_policy_holds_for_production() {
    let h = h("seed");
    let mut m = production();
    m["services"][0]["volumes"] = json!([{"name": "data", "path": "/data"}]);
    m["database"] =
        json!({"kind": "volume", "volume": "data", "schema_version": 2, "data_move": "none"});
    approve(
        &h,
        A1,
        TokenKind::User,
        &["cutover"],
        "ap-1",
        NOW - 5,
        NOW + 600,
    );
    // A schema without the master seed is refused.
    let (_, d) = refused(h.exec.submit(&good(&h, "op-0", &m, A1)));
    assert!(d.starts_with("deploy_seed_missing"), "{d}");
    // An online data move is not a value the manifest can hold.
    let mut online = m.clone();
    online["database"]["data_move"] = json!("online");
    let src = snapshot(&h.root, TENANT, COMMIT, &online);
    provenance(&h, A1, TENANT, COMMIT, &src, "builder-1");
    let (_, d) = refused(h.exec.submit(&op("op-0b", TENANT, COMMIT, &src, A1)));
    assert!(d.starts_with("deploy_manifest_invalid"), "{d}");
    // With the seed the deployment runs the seed job first, then the services.
    m["database"]["seed_command"] = json!(["/app", "exit", "0"]);
    assert_eq!(h.exec.submit(&good(&h, "op-1", &m, A1)), Submit::Accepted);
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "succeeded", "{r:?}");
    let effects = h.provider.effects();
    let seed_at = effects
        .iter()
        .position(|e| e.contains("-seed") && e.starts_with("activate:"))
        .unwrap();
    let api_at = effects
        .iter()
        .position(|e| e.contains("-g1-api") && e.starts_with("activate:"))
        .unwrap();
    assert!(seed_at < api_at, "{effects:?}");
    assert_eq!(status_doc(&r)["desired"]["database"]["schema_version"], 2);
    // A lower schema version never goes back.
    approve(
        &h,
        A2,
        TokenKind::User,
        &["cutover"],
        "ap-2",
        NOW - 5,
        NOW + 600,
    );
    let mut down = m.clone();
    down["database"]["schema_version"] = json!(1);
    let (_, d) = refused(h.exec.submit(&good(&h, "op-2", &down, A2)));
    assert!(d.starts_with("deploy_schema_downgrade"), "{d}");
}

#[test]
fn a_failed_seed_stops_the_rollout_before_any_service_starts() {
    let h = h("badseed");
    let mut m = production();
    m["services"][0]["volumes"] = json!([{"name": "data", "path": "/data"}]);
    m["database"] = json!({"kind": "volume", "volume": "data", "schema_version": 1, "data_move": "none",
                           "seed_command": ["/app", "exit", "1"]});
    approve(
        &h,
        A1,
        TokenKind::User,
        &["cutover"],
        "ap-1",
        NOW - 5,
        NOW + 600,
    );
    assert_eq!(h.exec.submit(&good(&h, "op-1", &m, A1)), Submit::Accepted);
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "failed", "{r:?}");
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .starts_with("deploy_seed_failed"),
        "{r:?}"
    );
    assert!(!h.provider.effects().iter().any(|e| e.contains("-g1-api")));
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
}

// ---- tenants ----

#[test]
fn another_projects_volume_cannot_be_attached() {
    let h = h("volumes");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &manifest(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    let vol = format!("v{}-data", &sha_hex(&[TENANT, PROJECT])[..12]);
    // Another organisation names the first one's volume by its provider name.
    let mut m = manifest();
    m["name"] = json!("thief");
    m["route"]["domain"] = json!("thief.apps.example.test");
    m["services"][0]["volumes"] = json!([{"name": "data", "path": "/data", "existing": vol}]);
    let src = snapshot(&h.root, OTHER_TENANT, COMMIT, &m);
    provenance(&h, A2, OTHER_TENANT, COMMIT, &src, "builder-1");
    let (_, d) = refused(h.exec.submit(&op("op-9", OTHER_TENANT, COMMIT, &src, A2)));
    assert_eq!(d, "deploy_volume_not_owned");
    // A volume that exists nowhere is not adopted either.
    m["services"][0]["volumes"] =
        json!([{"name": "data", "path": "/data", "existing": "vzzzzzzzzzzzz-data"}]);
    let src = snapshot(&h.root, OTHER_TENANT, COMMIT, &m);
    provenance(&h, A3, OTHER_TENANT, COMMIT, &src, "builder-1");
    let (_, d) = refused(h.exec.submit(&op("op-10", OTHER_TENANT, COMMIT, &src, A3)));
    assert_eq!(d, "deploy_volume_unknown");
    assert_eq!(h.provider.volume_users(&vol).len(), 1);
}

#[test]
fn one_organisation_owns_a_domain() {
    let h = h("domains");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &stateless(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    // Another organisation asks for the same domain.
    let m = stateless();
    let src = snapshot(&h.root, OTHER_TENANT, COMMIT, &m);
    provenance(&h, A2, OTHER_TENANT, COMMIT, &src, "builder-1");
    let (_, d) = refused(h.exec.submit(&op("op-2", OTHER_TENANT, COMMIT, &src, A2)));
    assert_eq!(d, "deploy_domain_owned_by_another_org");
    // The same organisation cannot serve it from a second application.
    let mut second = stateless();
    second["name"] = json!("other");
    let o = good(&h, "op-3", &second, A3);
    let (_, d) = refused(h.exec.submit(&o));
    assert_eq!(d, "deploy_domain_in_use");
    assert_eq!(
        h.exec.route("shop.apps.example.test").unwrap().unwrap()["generation"],
        1
    );
}

// ---- policy and the provider ----

#[test]
fn a_manifest_that_asks_for_more_than_the_policy_offers_is_refused() {
    let h = h("policy");
    type Edit = Box<dyn Fn(&mut Value)>;
    let cases: Vec<(&str, Edit)> = vec![
        (
            "egress",
            Box::new(|m| m["services"][0]["egress"] = json!(["platform-db"])),
        ),
        (
            "ingress",
            Box::new(|m| m["services"][0]["ingress"] = json!(["admin-http"])),
        ),
        (
            "memory",
            Box::new(|m| m["services"][0]["memory_bytes"] = json!(1u64 << 40)),
        ),
        (
            "profile",
            Box::new(|m| m["services"][0]["profile"] = json!("local-app")),
        ),
        ("tier", Box::new(|m| m["tier"] = json!("trusted"))),
        ("provider", Box::new(|m| m["provider"] = json!("docker"))),
        (
            "registry",
            Box::new(|m| m["artifact"]["repository"] = json!("evil.example/shop")),
        ),
        (
            "tagged",
            Box::new(|m| {
                m["artifact"]["repository"] = json!("registry.example/customer/shop:latest")
            }),
        ),
        (
            "secret env",
            Box::new(|m| m["services"][0]["env"] = json!({"DB_PASSWORD": "x"})),
        ),
        (
            "platform env",
            Box::new(|m| m["services"][0]["env"] = json!({"PLATFORM_TOKEN_FILE": "/x"})),
        ),
        (
            "domain",
            Box::new(|m| m["route"]["domain"] = json!("shop.evil.example")),
        ),
        (
            "no probe on the route",
            Box::new(|m| m["services"][0]["health"] = Value::Null),
        ),
        (
            "route endpoint",
            Box::new(|m| m["route"]["endpoint"] = json!("other")),
        ),
        (
            "postgres",
            Box::new(|m| {
                m["database"] =
                    json!({"kind": "project-postgres", "schema_version": 1, "data_move": "none"})
            }),
        ),
    ];
    for (i, (what, edit)) in cases.iter().enumerate() {
        let mut m = manifest();
        edit(&mut m);
        let (status, detail) = refused(h.exec.submit(&good(&h, &format!("op-{i}"), &m, A1)));
        assert_eq!(status, 422, "{what}: {detail}");
        assert!(
            detail.starts_with("deploy_policy_refused")
                || detail.starts_with("deploy_unsupported_by_provider")
                || detail.starts_with("deploy_manifest_invalid"),
            "{what}: {detail}"
        );
    }
    assert!(
        h.provider.effects().is_empty(),
        "no refused manifest reached the provider"
    );
}

#[test]
fn a_policy_cannot_grant_a_control_plane_endpoint() {
    let mut p: Value = serde_json::from_str(&policy_json(&builder(), false)).unwrap();
    p["egress"] = json!(["queue-api", "platform-api"]);
    let e = Policy::parse(&p.to_string()).unwrap_err();
    assert!(e.contains("control plane"), "{e}");
    let mut p: Value = serde_json::from_str(&policy_json(&builder(), false)).unwrap();
    p["trusted_builders"] = json!([]);
    assert!(Policy::parse(&p.to_string()).is_err());
    let mut p: Value = serde_json::from_str(&policy_json(&builder(), false)).unwrap();
    p["unknown"] = json!(1);
    assert!(Policy::parse(&p.to_string()).is_err());
}

/// The org VM tier (`platform-org-vm-acceptance`): no policy offers it, and a manifest that names it as the tier or
/// as a service profile is refused by name before anything reaches the provider.
#[test]
fn the_org_vm_tier_is_refused_by_name_in_policy_and_manifest_and_nothing_starts() {
    let mut p: Value = serde_json::from_str(&policy_json(&builder(), false)).unwrap();
    p["profiles"] = json!(["native-service", "org-vm"]);
    let e = Policy::parse(&p.to_string()).unwrap_err();
    assert!(e.contains("\"org-vm\" cannot be offered"), "{e}");

    let h = h("orgvm");
    let mut tier = stateless();
    tier["tier"] = json!("org-vm");
    let mut profile = stateless();
    profile["services"][0]["profile"] = json!("org-vm");
    let service = profile["services"][0]["name"].as_str().unwrap().to_string();
    for (i, (m, field)) in [
        (tier, "tier".to_string()),
        (profile, format!("services.{service}.profile")),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, detail) = refused(h.exec.submit(&good(&h, &format!("op-{i}"), &m, A1)));
        assert_eq!(status, 422, "{detail}");
        assert!(
            detail.starts_with(&format!(
                "deploy_profile_unsupported: {field}: profile:org-vm"
            )),
            "{detail}"
        );
        assert!(detail.contains("(missing profile:org-vm)"), "{detail}");
    }
    assert!(
        h.provider.effects().is_empty(),
        "an org VM request reached the provider"
    );
}

#[test]
fn what_the_provider_has_not_proven_is_unsupported_and_nothing_starts() {
    let h = h("unsupported");
    // A provider that declares no ingress and serves no readiness probe.
    let bare = FixtureProvider::new();
    bare.set_egress(&["queue-api"]);
    let exec = exec_on(&h.root, &bare, &h.clock, &h.authority);
    let o = good(&h, "op-1", &stateless(), A1);
    assert_eq!(exec.submit(&o), Submit::Accepted);
    let r = match exec.query("op-1").unwrap() {
        Lookup::Found(r) => *r,
        _ => panic!(),
    };
    assert_eq!(r.status, "failed", "{r:?}");
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .starts_with("deploy_unsupported_by_provider: network.ingress"),
        "{r:?}"
    );
    assert!(bare.effects().is_empty(), "nothing started");
    // There is no fallback: no route.
    assert!(exec.route("shop.apps.example.test").unwrap().is_none());
}

#[test]
fn a_volume_the_native_server_cannot_mount_is_reported_unsupported_and_the_started_services_stop() {
    let h = h("novolume");
    h.provider.refuse_volumes(true);
    let o = good(&h, "op-1", &manifest(), A1);
    assert_eq!(h.exec.submit(&o), Submit::Accepted);
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "failed", "{r:?}");
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .contains("deploy_unsupported_by_provider"),
        "{r:?}"
    );
    assert!(live(&h).is_empty());
    assert!(clean(&r));
}

// ---- the project database and the operator API ----

fn postgres() -> Value {
    let mut m = stateless();
    m["database"] = json!({"kind": "project-postgres", "services": ["api"], "schema_version": 1,
                           "data_move": "none", "seed_command": ["/app", "exit", "0"]});
    m
}

fn activation_on(h: &H) {
    h.provider.set_credential_modes(&["none", "ccsd-proxy"]);
    h.provider.set_receipts(Receipts::Issue);
}

#[test]
fn a_project_database_gets_an_activated_credential_for_the_named_services_and_the_seed_job() {
    let h = h("pg");
    activation_on(&h);
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &postgres(), A1)),
        Submit::Accepted
    );
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "succeeded", "{r:?}");
    let effects = h.provider.effects();
    let named = |part: &str| {
        effects
            .iter()
            .find(|e| e.contains(part) && e.starts_with("activate:"))
            .unwrap_or_else(|| panic!("no {part} in {effects:?}"))
            .trim_start_matches("activate:")
            .to_string()
    };
    let mode =
        |part: &str| h.provider.spec_json(&named(part)).unwrap()["credentials"]["mode"].clone();
    assert_eq!(mode("-seed"), "ccsd-proxy");
    assert_eq!(mode("-g1-api"), "ccsd-proxy");
    assert_eq!(mode("-g1-worker"), "none");
}

#[test]
fn a_project_database_is_refused_by_name_where_no_activation_is_offered() {
    let h = h("pg-none");
    let (status, d) = refused(h.exec.submit(&good(&h, "op-1", &postgres(), A1)));
    assert_eq!(status, 422);
    assert!(
        d.starts_with("deploy_unsupported_by_provider: database.project-postgres")
            && d.contains("credentials.activation"),
        "{d}"
    );
    assert!(h.provider.effects().is_empty());
    // A service the database names must exist.
    let mut m = postgres();
    m["database"]["services"] = json!(["nope"]);
    let (_, d) = refused(h.exec.submit(&good(&h, "op-2", &m, A2)));
    assert!(
        d.contains("database.services must name declared services"),
        "{d}"
    );
}

#[test]
fn an_activation_without_a_consumed_receipt_never_runs_a_service() {
    let h = h("pg-lie");
    h.provider.set_credential_modes(&["none", "ccsd-proxy"]);
    h.provider.set_receipts(Receipts::Lie);
    let sub = h.exec.submit(&good(&h, "op-1", &postgres(), A1));
    if sub == Submit::Accepted {
        assert_eq!(settle(&h, "op-1").status, "failed");
    }
    assert!(live(&h).is_empty());
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
}

/// Defeat run: with the receipt check skipped the same deployment runs a service that holds no credential.
#[test]
fn defeat_run_skipping_the_receipt_check_deploys_a_service_without_its_credential() {
    let mut h = h("pg-defeat");
    h.provider.set_credential_modes(&["none", "ccsd-proxy"]);
    h.provider.set_receipts(Receipts::Lie);
    let jobs = Arc::new(NativeJobs::new(Arc::new(h.provider.clone()), "apps", SESSION).unwrap());
    jobs.set_defeat(JobDefeat::SkipReceiptCheck);
    let c = h.clock.clone();
    let policy = Policy::parse(&policy_json(&builder(), true)).unwrap();
    h.exec = DeployExecutor::new(jobs, h.root.clone(), policy, Some(h.authority.verifier()))
        .unwrap()
        .with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &postgres(), A1)),
        Submit::Accepted
    );
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert!(!live(&h).is_empty(), "the defeat ran without a credential");
}

fn audit_lines(h: &H) -> Vec<Value> {
    fs::read_to_string(h.root.join("deployments/audit/operator.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn the_operator_submits_provenance_it_is_audited_and_a_bad_statement_is_never_stored() {
    let h = h("op-prov");
    let m = stateless();
    let src = snapshot(&h.root, TENANT, COMMIT, &m);
    let stmt = |hex: &str, builder: &str| statement(&h, hex, TENANT, COMMIT, &src, builder);
    let stored = |hex: &str| {
        h.root
            .join(format!("deployments/provenance/{hex}.json"))
            .exists()
    };

    // Untrusted builder, forged signature, another digest and a malformed body: refused, audited, not stored.
    let (s, d) = h
        .exec
        .submit_provenance(A1, &stmt(A1, "builder-9"), "operator:alice")
        .unwrap_err();
    assert_eq!(s, 422);
    assert!(d.contains("provenance_untrusted_builder"), "{d}");
    let mut forged = stmt(A1, "builder-1");
    forged["signature"] = json!("00".repeat(64));
    let (_, d) = h
        .exec
        .submit_provenance(A1, &forged, "operator:alice")
        .unwrap_err();
    assert!(d.contains("provenance_bad_signature"), "{d}");
    let (_, d) = h
        .exec
        .submit_provenance(A2, &stmt(A1, "builder-1"), "operator:alice")
        .unwrap_err();
    assert!(d.contains("provenance_artifact_mismatch"), "{d}");
    let (_, d) = h
        .exec
        .submit_provenance(A1, &json!({"x": 1}), "operator:alice")
        .unwrap_err();
    assert!(d.contains("provenance_malformed"), "{d}");
    let (s, _) = h
        .exec
        .submit_provenance("nothex", &stmt(A1, "builder-1"), "operator:alice")
        .unwrap_err();
    assert_eq!(s, 400);
    assert!(!stored(A1) && !stored(A2));

    // A good statement is stored, audited, and the deployment then runs on it.
    let ok = h
        .exec
        .submit_provenance(A1, &stmt(A1, "builder-1"), "operator:alice")
        .unwrap();
    assert_eq!(ok["stored"], true);
    assert!(stored(A1));
    assert_eq!(
        h.exec.submit(&op("op-1", TENANT, COMMIT, &src, A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");

    // The same statement again changes nothing. Another statement for the digest never replaces it.
    let again = h
        .exec
        .submit_provenance(A1, &stmt(A1, "builder-1"), "operator:alice");
    if let Ok(v) = again {
        assert_eq!(v["stored"], false);
    }
    let mut other = stmt(A1, "builder-1");
    other["payload"]["commit_sha"] = json!(OTHER_COMMIT);
    let (s, _) = h
        .exec
        .submit_provenance(A1, &other, "operator:alice")
        .unwrap_err();
    assert!(matches!(s, 409 | 422), "{s}");

    let lines = audit_lines(&h);
    assert!(
        lines.iter().filter(|l| l["result"] == "refused").count() >= 5,
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l["result"] == "accepted"
        && l["actor"] == "operator:alice"
        && l["action"] == "deploy.provenance.submit"));
}

#[test]
fn the_operator_submits_an_approval_that_is_checked_audited_and_enough_for_production() {
    let h = h("op-appr");
    let o = good(&h, "op-1", &production(), A1);
    let proof = |hex: &str, kind, scopes: &[&str], id: &str| {
        proof_for(&h, hex, kind, scopes, id, NOW - 5, NOW + 600)
    };
    let stored = || {
        h.root
            .join(format!("deployments/approvals/{A1}.proof"))
            .exists()
    };

    for (what, p) in [
        (
            "another digest",
            proof(A2, TokenKind::User, &["cutover"], "ap-1"),
        ),
        (
            "an agent",
            proof(A1, TokenKind::Agent, &["cutover"], "ap-2"),
        ),
        (
            "no cutover scope",
            proof(A1, TokenKind::User, &["read"], "ap-3"),
        ),
        (
            "expired",
            proof_for(
                &h,
                A1,
                TokenKind::User,
                &["cutover"],
                "ap-4",
                NOW - 700,
                NOW - 100,
            ),
        ),
        ("garbage", "not-a-proof".to_string()),
        ("empty", String::new()),
    ] {
        let (s, d) = h
            .exec
            .submit_approval(A1, &p, "operator:alice")
            .unwrap_err();
        assert_eq!(s, 422, "{what}: {d}");
        assert!(!stored(), "{what}");
    }
    // Nothing submitted: production is still refused before any route change.
    let (_, d) = refused(h.exec.submit(&o));
    assert_eq!(d, "deploy_approval_refused: approval_missing");

    let ok = h
        .exec
        .submit_approval(
            A1,
            &proof(A1, TokenKind::User, &["cutover"], "ap-ok"),
            "operator:alice",
        )
        .unwrap();
    assert_eq!(ok["approver"], "op-alice");
    assert!(stored());
    assert_eq!(h.exec.submit(&o), Submit::Accepted);
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    // A spent approval is not accepted again.
    let (s, d) = h
        .exec
        .submit_approval(
            A1,
            &proof(A1, TokenKind::User, &["cutover"], "ap-ok"),
            "operator:alice",
        )
        .unwrap_err();
    assert_eq!(s, 409, "{d}");
    assert!(audit_lines(&h)
        .iter()
        .any(|l| l["action"] == "deploy.approval.submit" && l["result"] == "accepted"));
}

// ---- cancellation and readiness ----

#[test]
fn cancel_stops_the_new_generation_by_exact_incarnation_and_leaves_the_route() {
    let h = h("cancel");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &stateless(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    let mut m = stateless();
    m["services"][0]["command"] = json!(["/app", "starting"]);
    assert_eq!(h.exec.submit(&good(&h, "op-2", &m, A2)), Submit::Accepted);
    let r = report(&h, "op-2");
    assert_eq!(r.status, "running");
    assert!(
        !clean(&r),
        "the new generation's services are listed as children"
    );
    h.exec.cancel("op-2").unwrap();
    let r = settle(&h, "op-2");
    assert_eq!(r.status, "canceled", "{r:?}");
    assert!(clean(&r));
    let doc = status_doc(&r);
    assert_eq!(doc["cancel"]["requested"], true);
    assert_eq!(doc["route"]["serving_generation"], 1);
    assert_eq!(
        h.exec.route("shop.apps.example.test").unwrap().unwrap()["generation"],
        1
    );
    assert_eq!(live(&h).len(), 2, "generation 1 still runs");
    // The app can deploy again.
    assert_eq!(
        h.exec.submit(&good(&h, "op-3", &stateless(), A3)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-3").status, "succeeded");
}

#[test]
fn a_cancel_before_anything_started_ends_with_nothing_to_clean() {
    let h = h("cancelearly");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &stateless(), A1)),
        Submit::Accepted
    );
    h.exec.cancel("op-1").unwrap();
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "canceled", "{r:?}");
    assert!(clean(&r));
    assert!(h.provider.effects().is_empty());
}

#[test]
fn a_cancel_after_the_route_moved_changes_nothing() {
    let h = h("cancellate");
    assert_eq!(
        h.exec.submit(&good(&h, "op-1", &stateless(), A1)),
        Submit::Accepted
    );
    assert_eq!(settle(&h, "op-1").status, "succeeded");
    h.exec.cancel("op-1").unwrap();
    assert_eq!(report(&h, "op-1").status, "succeeded");
    assert_eq!(live(&h).len(), 2);
}

#[test]
fn a_gate_that_never_passes_fails_at_the_deadline_and_the_route_stays_unset() {
    let h = h("deadline");
    let mut m = stateless();
    m["services"][0]["command"] = json!(["/app", "starting"]);
    assert_eq!(h.exec.submit(&good(&h, "op-1", &m, A1)), Submit::Accepted);
    assert_eq!(report(&h, "op-1").status, "running");
    h.clock.fetch_add(31, Ordering::SeqCst);
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "failed", "{r:?}");
    assert_eq!(
        r.error.as_deref(),
        Some("deploy_readiness_deadline_exceeded")
    );
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
    assert!(live(&h).is_empty());
}

#[test]
fn a_lost_reply_is_never_resent_as_new_work_and_ends_at_the_deadline() {
    let mut h = h("lost");
    let o = good(&h, "op-1", &stateless(), A1);
    h.provider.lose_reply_on("create");
    assert_eq!(h.exec.submit(&o), Submit::Accepted);
    // The first step leaves the outcome unknown and holds the record. The provider holds no service.
    let r = report(&h, "op-1");
    assert_eq!(r.status, "running", "{r:?}");
    h.exec = exec_on(&h.root, &h.provider, &h.clock, &h.authority);
    assert_eq!(report(&h, "op-1").status, "running");
    h.clock.fetch_add(31, Ordering::SeqCst);
    let r = settle(&h, "op-1");
    assert_eq!(r.status, "failed", "{r:?}");
    assert_eq!(r.error.as_deref(), Some("deploy_start_outcome_unknown"));
    assert!(clean(&r));
    assert!(h.exec.route("shop.apps.example.test").unwrap().is_none());
}

#[test]
fn the_requests_the_executor_does_not_own_are_refused_or_routed_on() {
    let h = h("kinds");
    let mut o = good(&h, "op-1", &stateless(), A1);
    o.kind = "task".into();
    assert_eq!(
        refused(h.exec.submit(&o)).1,
        "deploy_executor_runs_deployment_requests_only"
    );
    let mut o = good(&h, "op-2", &stateless(), A1);
    o.params = json!({"artifact_digest": A1, "image": "evil"});
    assert_eq!(refused(h.exec.submit(&o)).1, "deploy_params_unknown");
    let mut o = good(&h, "op-3", &stateless(), A1);
    o.params = json!({"artifact_digest": "sha256:abc"});
    assert_eq!(
        refused(h.exec.submit(&o)).1,
        "deploy_artifact_digest_missing"
    );
    let mut o = good(&h, "op-4", &stateless(), A1);
    o.project_id = None;
    assert_eq!(refused(h.exec.submit(&o)).1, "deploy_needs_a_project");
    let src = snapshot(&h.root, TENANT, COMMIT, &stateless());
    fs::remove_file(
        h.root
            .join("snapshots")
            .join(TENANT)
            .join(&src.snapshot_id)
            .join("files")
            .join(MANIFEST_PATH),
    )
    .unwrap();
    let (_, d) = refused(h.exec.submit(&op("op-5", TENANT, COMMIT, &src, A1)));
    assert!(d.starts_with("retained_source_mismatch"), "{d}");
}

// ---- The edge's lookup (`live.rs`, feature `platform-deploy-live-traffic-and-health`) ----

mod edge_lookup {
    use super::*;

    struct Root(PathBuf);

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const DOMAIN: &str = "shop.apps.example.test";

    /// A promoted route, its claim and its upstream, each written as the executor and the relay write them.
    fn world(tag: &str) -> (Root, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "edge-lookup-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let base = root.join("deployments");
        for d in ["routes", "domains", "upstreams"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        std::fs::write(
            base.join("routes").join(format!("{DOMAIN}.json")),
            json!({"domain": DOMAIN, "tenant_id": TENANT, "project_id": PROJECT, "app": "shop",
                   "generation": 3, "service": "a1-g3-api", "endpoint": "app-http",
                   "artifact_digest": "sha256:x", "promoted_unix": 1})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            base.join("domains").join(format!("{DOMAIN}.json")),
            json!({"tenant_id": TENANT, "project_id": PROJECT, "app": "shop"}).to_string(),
        )
        .unwrap();
        std::fs::write(base.join("upstreams").join("a1-g3-api"), "127.0.0.1:9\n").unwrap();
        let ups = base.join("upstreams");
        (Root(root), ups)
    }

    #[test]
    fn a_claimed_route_resolves_and_its_host_is_normalised() {
        let (root, ups) = world("ok");
        let up = resolve(&root.0, &ups, "Shop.Apps.Example.Test:8443").unwrap();
        assert_eq!(up.addr.to_string(), "127.0.0.1:9");
        assert_eq!((up.tenant_id.as_str(), up.generation), (TENANT, 3));
        assert!(resolve(&root.0, &ups, "shop.apps.example.test.").is_ok());
    }

    #[test]
    fn a_missing_or_foreign_claim_a_suspension_and_a_missing_upstream_are_refused() {
        let (root, ups) = world("refused");
        let base = root.0.join("deployments");
        // Another organisation holds the claim: the route is not served.
        let claim = base.join("domains").join(format!("{DOMAIN}.json"));
        std::fs::write(
            &claim,
            json!({"tenant_id": OTHER_TENANT, "project_id": PROJECT, "app": "shop"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            resolve(&root.0, &ups, DOMAIN),
            Err((421, "domain_not_claimed"))
        );
        // A released claim is not served either.
        std::fs::remove_file(&claim).unwrap();
        assert_eq!(
            resolve(&root.0, &ups, DOMAIN),
            Err((421, "domain_not_claimed"))
        );
        std::fs::write(
            &claim,
            json!({"tenant_id": TENANT, "project_id": PROJECT, "app": "shop"}).to_string(),
        )
        .unwrap();
        assert!(resolve(&root.0, &ups, DOMAIN).is_ok());
        // A suspended route answers 503.
        let route = base.join("routes").join(format!("{DOMAIN}.json"));
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&route).unwrap()).unwrap();
        doc["suspended"] = json!("deploy_health_failed");
        std::fs::write(&route, doc.to_string()).unwrap();
        assert_eq!(
            resolve(&root.0, &ups, DOMAIN),
            Err((503, "deployment_unavailable"))
        );
        // No upstream is a 502, and an unknown host is a 404.
        doc.as_object_mut().unwrap().remove("suspended");
        std::fs::write(&route, doc.to_string()).unwrap();
        std::fs::remove_file(ups.join("a1-g3-api")).unwrap();
        assert_eq!(resolve(&root.0, &ups, DOMAIN), Err((502, "no_upstream")));
        assert_eq!(
            resolve(&root.0, &ups, "other.apps.example.test"),
            Err((404, "no_route"))
        );
    }

    #[test]
    fn a_host_that_is_not_a_domain_name_is_refused() {
        let (root, ups) = world("host");
        for host in [
            "",
            "[::1]:80",
            "a@b.test",
            "x..test",
            "UP_PER.test",
            "a/b.test",
        ] {
            assert_eq!(
                resolve(&root.0, &ups, host),
                Err((400, "bad_host")),
                "{host:?}"
            );
        }
    }
}
